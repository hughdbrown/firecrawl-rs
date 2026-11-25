//! The `audio` and `video` formats through the real binary (PROMPT.md M17).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::Path;
use std::process::{Command, Output};

use fc_testkit::test_config;
use serde_json::Value;

fn run(home: &Path, config: &fc_core::config::Config, args: &[&str]) -> Output {
    let path = home.join("ferrocrawl.toml");
    std::fs::write(&path, toml::to_string(config).unwrap()).unwrap();
    Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .current_dir(home)
        .arg("--config")
        .arg(&path)
        .args(args)
        .output()
        .unwrap()
}

fn config(home: &Path) -> fc_core::config::Config {
    let mut config = test_config(&[]);
    config.storage.database_url = format!("sqlite://{}/ferrocrawl.db", home.display());
    config.storage.blob_dir = home.join("blobs").display().to_string();
    // A media-only request then needs nothing from the page's host.
    config.fetch.respect_robots_default = false;
    config
}

fn failure(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(1));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn media_requests_reach_the_isolated_extractor_or_fail_with_a_documented_code() {
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path());
    let scrape = |config: &fc_core::config::Config, url: &str| {
        let args = ["scrape", url, "--format", "audio", "--json"];
        failure(&run(home.path(), config, &args))
    };
    // The host allowlist is the extractor's: an unwired binary would not know it.
    let body = scrape(&config, "https://example.com/clip.mp4");
    assert_eq!(body["code"], "UNSUPPORTED_SITE", "{body}");
    assert!(body["error"].as_str().unwrap().contains("allowed_hosts"));
    // Without an isolation boundary nothing is downloaded.
    config.security.sandbox = "none".into();
    let body = scrape(&config, "https://www.youtube.com/watch?v=x");
    assert_eq!(body["code"], "BROWSER_EGRESS_UNAVAILABLE", "{body}");
    assert!(body["error"].as_str().unwrap().contains("sandbox"));
}

fn docker(args: &[&str]) -> Vec<u8> {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "`docker {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Gated: `FERROCRAWL_MEDIA_TESTS=1` with Docker and the images from `just images`
/// (`FERROCRAWL_TEST_EGRESS_IMAGE` / `FERROCRAWL_TEST_MEDIA_IMAGE` override their names).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn a_command_extracts_audio_and_video_into_local_files() {
    assert_eq!(
        std::env::var("FERROCRAWL_MEDIA_TESTS").as_deref(),
        Ok("1"),
        "set FERROCRAWL_MEDIA_TESTS=1 to run the real-container media suite"
    );
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path());
    if let Ok(image) = std::env::var("FERROCRAWL_TEST_EGRESS_IMAGE") {
        config.security.egress_image = image;
    }
    if let Ok(image) = std::env::var("FERROCRAWL_TEST_MEDIA_IMAGE") {
        config.media.image = image;
    }
    // One second of test picture and tone, encoded by the image's own ffmpeg.
    let clip = docker(&[
        "run",
        "--rm",
        "--network",
        "none",
        "--entrypoint",
        "ffmpeg",
        &config.media.image,
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=10:duration=1",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=1",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-shortest",
        "-movflags",
        "frag_keyframe+empty_moov",
        "-f",
        "mp4",
        "-",
    ]);
    assert!(clip.len() > 1000, "the fixture did not encode");
    // The address containers reach this machine at.
    let host = String::from_utf8(docker(&[
        "run",
        "--rm",
        "--add-host",
        "host.docker.internal:host-gateway",
        "--entrypoint",
        "getent",
        &config.security.egress_image,
        "ahostsv4",
        "host.docker.internal",
    ]))
    .unwrap();
    let host = host.split_whitespace().next().unwrap().to_owned();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/clip.mp4",
        axum::routing::get(move || {
            let clip = clip.clone();
            async move { ([("content-type", "video/mp4")], clip) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });

    config.media.allowed_hosts = vec![host.clone()];
    config.fetch.allowed_ports.push(port);
    config
        .security
        .target_allowlist_cidrs
        .push(format!("{host}/32"));
    let url = format!("http://{host}:{port}/clip.mp4");
    let home_dir = home.path().to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        let args = ["scrape", &url, "--format", "audio,video", "--json"];
        run(&home_dir, &config, &args)
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (format, extension, magic) in [("audio", "mp3", &b"ID3"[..]), ("video", "mp4", b"ftyp")] {
        let link = body["data"][format].as_str().unwrap();
        let file = url::Url::parse(link).unwrap().to_file_path().unwrap();
        assert_eq!(file.extension().unwrap(), extension, "{link}");
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            bytes.windows(magic.len()).take(16).any(|w| w == magic),
            "{format}: {:?}",
            &bytes[..16.min(bytes.len())]
        );
    }
}
