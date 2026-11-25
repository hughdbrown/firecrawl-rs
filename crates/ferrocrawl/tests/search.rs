//! Search through the real binary: the REST API, `doctor`, and (gated) the pinned official
//! SDKs with only the base URL changed (PROMPT.md M10).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use fc_core::config::Config;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Server {
    child: Child,
    base: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn write(config: &mut Config, dir: &Path) -> std::path::PathBuf {
    config.storage.database_url = format!("sqlite://{}/db/ferrocrawl.db", dir.display());
    config.storage.blob_dir = dir.join("blobs").display().to_string();
    let file = dir.join("ferrocrawl.toml");
    std::fs::write(&file, toml::to_string(config).unwrap()).unwrap();
    file
}

fn ferrocrawl(config: &Path) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
    command
        .arg("--config")
        .arg(config)
        .env_remove("FERROCRAWL_CONFIG")
        .env("XDG_DATA_HOME", env!("CARGO_TARGET_TMPDIR"))
        .env("XDG_CONFIG_HOME", env!("CARGO_TARGET_TMPDIR"));
    command
}

async fn start(mut config: Config) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let (port, admin) = (free_port(), free_port());
    config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
    config.server.admin_bind = format!("127.0.0.1:{admin}").parse().unwrap();
    config.server.public_base_url = format!("http://127.0.0.1:{port}");
    let file = write(&mut config, dir.path());
    let child = ferrocrawl(&file)
        .arg("serve")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server {
        child,
        base: format!("http://127.0.0.1:{port}"),
        _dir: dir,
    };
    let client = reqwest::Client::new();
    for _ in 0..100 {
        let live = client.get(format!("{}/livez", server.base)).send().await;
        if live.is_ok_and(|r| r.status().is_success()) {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("ferrocrawl serve did not become live");
}

async fn site() -> FixtureServer {
    const PAGE: &str = "<html><head><title>Ferrets</title></head><body><main><h1>Ferrets</h1>\
<p>Ferrets enjoy tunnels.</p><a href=\"/next\">Next</a></main></body></html>";
    FixtureServer::start(Router::new().route("/page", get(|| async { Html(PAGE) }))).await
}

/// A mock SearXNG whose first web and news result is `target`.
async fn provider(target: &str) -> MockServer {
    let server = MockServer::start().await;
    let item = |url: &str, title: &str| {
        json!({"url": url, "title": title, "content": "Provider snippet.",
               "publishedDate": "2025-01-02T03:04:05"})
    };
    let undated = |url: &str, title: &str| json!({"url": url, "title": title, "content": "Provider snippet."});
    for (category, results) in [
        (
            "general",
            json!([
                undated(target, "First"),
                undated("http://127.0.0.1:1/closed", "Second"),
                undated("https://files.example.com/a.pdf", "Third"),
            ]),
        ),
        ("news", json!([item(target, "First")])),
        (
            "images",
            json!([{"url": target, "title": "Image", "resolution": "640 x 480",
                    "img_src": "https://img.example.com/1.png"}]),
        ),
    ] {
        Mock::given(path("/search"))
            .and(query_param("categories", category))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": results})))
            .mount(&server)
            .await;
    }
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "No query"})))
        .with_priority(10)
        .mount(&server)
        .await;
    server
}

fn config(provider: &MockServer, ports: &[u16]) -> Config {
    let mut config = test_config(ports);
    config.search.provider = "searxng".into();
    config.search.searxng_url = provider.uri();
    config.search.max_pages = 1;
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_searches_with_the_configured_provider() {
    let site = site().await;
    let target = site.url("/page").to_string();
    let sx = provider(&target).await;
    let server = start(config(&sx, &[site.port()])).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v2/search", server.base))
        .json(&json!({"query": "ferrets", "limit": 1, "scrapeOptions": {"formats": ["markdown"]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_conforms("POST", "/search", 200, &body);
    let page = &body["data"]["web"][0];
    assert_eq!(page["url"], target);
    assert!(
        page["markdown"]
            .as_str()
            .unwrap()
            .contains("Ferrets enjoy tunnels")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_search_provider_health() {
    let sx = provider("https://a.com/").await;
    let closed = format!("http://127.0.0.1:{}", free_port());
    for (provider, fallback, url, expected) in [
        ("none", "none", sx.uri(), vec!["disabled  search"]),
        (
            "searxng",
            "none",
            sx.uri(),
            vec!["ok        search", "answers with JSON"],
        ),
        (
            "searxng",
            "duckduckgo",
            closed,
            vec![
                "FAILED    search",
                "just searxng-up",
                "search (fallback)",
                "duckduckgo",
            ],
        ),
    ] {
        let mut config = config(&sx, &[]);
        // No container is started for this check.
        config.security.sandbox = "none".into();
        config.search.provider = provider.into();
        config.search.fallback = fallback.into();
        config.search.searxng_url = url;
        let dir = tempfile::tempdir().unwrap();
        let file = write(&mut config, dir.path());
        let output =
            tokio::task::spawn_blocking(move || ferrocrawl(&file).arg("doctor").output().unwrap())
                .await
                .unwrap();
        let report = String::from_utf8(output.stdout).unwrap();
        for part in expected {
            assert!(report.contains(part), "{part}\n{report}");
        }
    }
}

fn run_sdk(mut command: Command, base: &str, target: &str) {
    let output = command.arg(base).arg(target).output().unwrap();
    assert!(
        output.status.success(),
        "SDK compat script failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Gated: needs `uv`, `node` and the installed pinned packages (`just test-compat`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node and pinned SDKs; run with `just test-compat`"]
async fn pinned_sdks_search_through_ferrocrawl() {
    let site = site().await;
    let target = site.url("/page").to_string();
    let sx = provider(&target).await;
    let server = start(config(&sx, &[site.port()])).await;
    let base = server.base.clone();
    tokio::task::spawn_blocking(move || {
        let compat = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat");
        let mut py = Command::new("uv");
        py.current_dir(compat.join("python")).args([
            "run",
            "--locked",
            "python",
            "-I",
            "compat_search.py",
        ]);
        run_sdk(py, &base, &target);
        let mut js = Command::new("node");
        js.current_dir(compat.join("node")).arg("compat_search.mjs");
        run_sdk(js, &base, &target);
    })
    .await
    .unwrap();
}
