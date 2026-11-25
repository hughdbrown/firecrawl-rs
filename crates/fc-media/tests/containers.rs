//! M17: the real yt-dlp and ffmpeg behind the real gateway, against local fixtures only.
//!
//! Gated: `FERROCRAWL_MEDIA_TESTS=1 cargo nextest run -p fc-media --run-ignored only`.
//! Needs a container runtime and the images from `just images`
//! (`FERROCRAWL_TEST_EGRESS_IMAGE` / `FERROCRAWL_TEST_MEDIA_IMAGE` override their names).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use fc_core::config::Config;
use fc_core::{ErrorCode, FcError};
use fc_media::{ContainerMedia, MediaExtractor, MediaOutput, MediaRequest, MediaSettings};
use fc_testkit::FixtureServer;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

const RUNTIME: &str = "docker";

fn docker_bytes(args: &[&str]) -> Vec<u8> {
    let out = Command::new(RUNTIME).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "`{RUNTIME} {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn docker(args: &[&str]) -> String {
    String::from_utf8_lossy(&docker_bytes(args)).trim().into()
}

fn images() -> (String, String) {
    assert_eq!(
        std::env::var("FERROCRAWL_MEDIA_TESTS").as_deref(),
        Ok("1"),
        "set FERROCRAWL_MEDIA_TESTS=1 to run the real-container media suite"
    );
    let config = Config::default();
    (
        std::env::var("FERROCRAWL_TEST_EGRESS_IMAGE").unwrap_or(config.security.egress_image),
        std::env::var("FERROCRAWL_TEST_MEDIA_IMAGE").unwrap_or(config.media.image),
    )
}

/// Encode one second of test picture and tone with the image's own ffmpeg.
fn encode(media_image: &str, options: &[&str]) -> Bytes {
    let mut args = vec![
        "run",
        "--rm",
        "--network",
        "none",
        "--entrypoint",
        "ffmpeg",
        media_image,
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
    ];
    args.extend_from_slice(options);
    args.push("-");
    let bytes = docker_bytes(&args);
    assert!(bytes.len() > 1000, "the fixture did not encode");
    Bytes::from(bytes)
}

/// Streams of a produced file, as ffprobe reports them: `codec_name` per stream.
fn probe(media_image: &str, file: &std::path::Path) -> Vec<String> {
    let mut child = Command::new(RUNTIME)
        .args([
            "run",
            "--rm",
            "-i",
            "--network",
            "none",
            "--entrypoint",
            "ffprobe",
            media_image,
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "csv=p=0",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let bytes = std::fs::read(file).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim_matches(',').to_owned())
        .collect()
}

fn host_ip(egress_image: &str) -> String {
    docker(&[
        "run",
        "--rm",
        "--add-host",
        "host.docker.internal:host-gateway",
        "--entrypoint",
        "getent",
        egress_image,
        "ahostsv4",
        "host.docker.internal",
    ])
    .split_whitespace()
    .next()
    .expect("host address")
    .into()
}

/// A private HTTP server on the runtime's default bridge, standing in for the operator's LAN.
struct Canary {
    name: String,
    ip: String,
}

impl Canary {
    fn start(media_image: &str) -> Self {
        let name = format!("ferrocrawl-media-canary-{:08x}", unique());
        docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--entrypoint",
            "python3",
            media_image,
            "-u",
            "-m",
            "http.server",
            "8080",
            "--directory",
            "/work",
        ]);
        let ip = docker(&[
            "inspect",
            "--format",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            &name,
        ]);
        assert!(!ip.is_empty());
        Self { name, ip }
    }

    fn hits(&self) -> usize {
        let out = Command::new(RUNTIME)
            .args(["logs", &self.name])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .chain(String::from_utf8_lossy(&out.stdout).lines())
            .filter(|l| l.contains("HTTP/1."))
            .count()
    }
}

impl Drop for Canary {
    fn drop(&mut self) {
        let _ = Command::new(RUNTIME)
            .args(["rm", "-f", &self.name])
            .output();
    }
}

fn unique() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    nanos ^ std::process::id().rotate_left(16)
}

struct Site {
    server: FixtureServer,
    port: u16,
    relay: tokio::task::JoinHandle<()>,
    egress_image: String,
    media_image: String,
    host_ip: String,
    canary: Canary,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

type Files = Arc<HashMap<&'static str, (&'static str, Bytes)>>;

async fn file(State(files): State<Files>, Path(name): Path<String>) -> Response {
    match files.get(name.as_str()) {
        Some((kind, bytes)) => ([(header::CONTENT_TYPE, *kind)], bytes.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

impl Site {
    async fn start() -> Self {
        let (egress_image, media_image) = images();
        let canary = Canary::start(&media_image);
        // The port is only known once the listener is bound.
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let playlist = |segments: &[String]| {
            let mut text = String::from(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n",
            );
            for s in segments {
                text += &format!("#EXTINF:1.0,\n{s}\n");
            }
            Bytes::from(text + "#EXT-X-ENDLIST\n")
        };
        let mp4 = encode(
            &media_image,
            &["-movflags", "frag_keyframe+empty_moov", "-f", "mp4"],
        );
        let ts = encode(&media_image, &["-f", "mpegts"]);
        let here = format!("http://media.test:{port}/f/seg.ts");
        let hls = "application/vnd.apple.mpegurl";
        let files: Files = Arc::new(HashMap::from([
            ("clip.mp4", ("video/mp4", mp4)),
            ("seg.ts", ("video/mp2t", ts)),
            ("ok.m3u8", (hls, playlist(&[here.clone(), here.clone()]))),
            (
                "metadata.m3u8",
                (
                    hls,
                    playlist(&[here.clone(), "http://169.254.169.254/latest/seg.ts".into()]),
                ),
            ),
            (
                "offsite.m3u8",
                (
                    hls,
                    playlist(&[
                        here.clone(),
                        format!("http://other.test:{port}/offsite/seg.ts"),
                    ]),
                ),
            ),
            // Names local files; ffmpeg must not follow it even after it was downloaded as media.
            (
                "evil.mp4",
                ("video/mp4", playlist(&["file:///etc/passwd".into()])),
            ),
        ]));
        let private = format!("http://{}:8080/clip.mp4", canary.ip);
        let router = Router::new()
            .route("/f/{name}", get(file))
            .with_state(files)
            .route(
                "/to-private",
                get(move || async move { Redirect::temporary(&private) }),
            )
            .route(
                "/to-private-name",
                get(move || async move {
                    Redirect::temporary(&format!("http://private.test:{port}/clip.mp4"))
                }),
            )
            .route(
                "/page",
                get(|| async { axum::response::Html("<html><body>no media</body></html>") }),
            )
            .route(
                "/slow.mp4",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(120)).await;
                    "late"
                }),
            );
        let server = FixtureServer::start(router).await;
        let target = server.addr();
        let relay = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        let host_ip = host_ip(&egress_image);
        Self {
            server,
            port,
            relay,
            egress_image,
            media_image,
            host_ip,
            canary,
        }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://media.test:{}{path}", self.port)).unwrap()
    }

    /// Only the fixture's address is exempt from the private-network block, and only
    /// `media.test` (plus the addresses whose *address* block is under test) is allowlisted.
    fn settings(&self) -> MediaSettings {
        let mut s = MediaSettings::from_config(&Config::default());
        s.egress_image = self.egress_image.clone();
        s.media_image = self.media_image.clone();
        s.allowed_ports = vec![80, 8080, self.port];
        s.allow_cidrs = vec![format!("{}/32", self.host_ip)];
        s.allowed_hosts = vec![
            "media.test".into(),
            "private.test".into(),
            self.canary.ip.clone(),
            "169.254.169.254".into(),
        ];
        s.gateway_hosts = vec![
            ("media.test".into(), self.host_ip.clone()),
            ("other.test".into(), self.host_ip.clone()),
            ("private.test".into(), "10.9.8.7".into()),
        ];
        s
    }

    fn request(&self, path: &str) -> MediaRequest {
        MediaRequest {
            url: self.url(path),
            audio: true,
            video: true,
            skip_tls_verification: false,
            deadline: Instant::now() + Duration::from_secs(90),
        }
    }

    async fn extract(&self, path: &str) -> Result<MediaOutput, FcError> {
        self.extract_with(self.settings(), self.request(path)).await
    }

    async fn extract_with(
        &self,
        settings: MediaSettings,
        request: MediaRequest,
    ) -> Result<MediaOutput, FcError> {
        let instance = settings.instance.clone();
        let result = ContainerMedia::with_runtime(RUNTIME, settings, 1)
            .extract(&request, &CancellationToken::new())
            .await;
        assert_nothing_left(&instance);
        result
    }
}

/// Every container, network and volume of an extraction is gone when it returns.
fn assert_nothing_left(instance: &str) {
    let filter = format!("label=ferrocrawl.instance={instance}");
    for list in [
        &["ps", "-aq", "--filter"][..],
        &["network", "ls", "-q", "--filter"],
        &["volume", "ls", "-q", "--filter"],
    ] {
        let mut args = list.to_vec();
        args.push(&filter);
        assert_eq!(docker(&args), "", "left over: {list:?}");
    }
}

fn blocked(result: Result<MediaOutput, FcError>, reason: &str) {
    let err = result.unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked, "{err:?}");
    assert_eq!(err.details.unwrap()["reason"], reason, "{}", err.message);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn fixture_media_is_downloaded_and_converted() {
    let site = Site::start().await;
    for path in ["/f/clip.mp4", "/f/ok.m3u8"] {
        let out = site.extract(path).await.unwrap();
        let (audio, video) = (out.audio.unwrap(), out.video.unwrap());
        assert_eq!(audio.content_type, "audio/mpeg");
        assert_eq!(probe(&site.media_image, &audio.path), ["mp3"], "{path}");
        assert_eq!(video.content_type, "video/mp4");
        let mut codecs = probe(&site.media_image, &video.path);
        codecs.sort();
        assert_eq!(codecs, ["aac", "h264"], "{path}");
        assert_eq!(std::fs::metadata(&video.path).unwrap().len(), video.size);
        assert!(out.info.title.is_some());
        let kept = video.path.to_path_buf();
        drop(video);
        assert!(!kept.exists(), "produced files are temporary");
    }
    // Audio alone does not produce a video.
    let mut request = site.request("/f/clip.mp4");
    request.video = false;
    let out = site.extract_with(site.settings(), request).await.unwrap();
    assert!(out.audio.is_some() && out.video.is_none());
    assert_eq!(site.canary.hits(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn a_redirect_to_a_private_address_is_blocked() {
    let site = Site::start().await;
    blocked(site.extract("/to-private").await, "egress_policy");
    blocked(site.extract("/to-private-name").await, "egress_policy");
    assert_eq!(site.canary.hits(), 0, "the private host was reached");

    // Control: the same redirect reaches the canary when its address is exempted.
    let mut open = site.settings();
    open.allow_cidrs.push(format!("{}/32", site.canary.ip));
    let _ = site.extract_with(open, site.request("/to-private")).await;
    assert!(site.canary.hits() > 0, "the canary is not a canary");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn manifest_segments_on_the_metadata_address_are_blocked() {
    let site = Site::start().await;
    blocked(site.extract("/f/metadata.m3u8").await, "egress_policy");
    assert!(site.server.hits("/f/metadata.m3u8") > 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn segments_on_a_host_outside_the_allowlist_are_blocked() {
    let site = Site::start().await;
    blocked(site.extract("/f/offsite.m3u8").await, "host_not_allowed");
    assert_eq!(site.server.hits("/offsite/seg.ts"), 0);

    // Control: the same segment is requested once its host is allowlisted.
    let mut wider = site.settings();
    wider.allowed_hosts.push("other.test".into());
    let _ = site
        .extract_with(wider, site.request("/f/offsite.m3u8"))
        .await;
    assert!(site.server.hits("/offsite/seg.ts") > 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn limits_cancellation_and_unusable_input_have_documented_codes() {
    let site = Site::start().await;
    // Size: announced up front (a file) and only discovered while downloading (segments).
    // One segment of about 20 kB fits the second limit; two do not.
    for (path, limit) in [("/f/clip.mp4", 4096), ("/f/ok.m3u8", 30_000)] {
        let mut small = site.settings();
        small.max_bytes = limit;
        let err = site
            .extract_with(small, site.request(path))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::PayloadTooLarge, "{path}: {err:?}");
    }
    // Time: the request deadline, and the operator's cap below it.
    let mut request = site.request("/slow.mp4");
    request.deadline = Instant::now() + Duration::from_secs(8);
    let started = Instant::now();
    let err = site
        .extract_with(site.settings(), request)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestTimeout, "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(25));
    let mut capped = site.settings();
    capped.max_duration = Duration::from_secs(6);
    let err = site
        .extract_with(capped, site.request("/slow.mp4"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestTimeout, "{err:?}");
    // Cancellation removes everything too.
    let settings = site.settings();
    let instance = settings.instance.clone();
    let media = ContainerMedia::with_runtime(RUNTIME, settings, 1);
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        stopper.cancel();
    });
    let err = media
        .extract(&site.request("/slow.mp4"), &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
    assert_nothing_left(&instance);
    // Nothing to extract.
    let err = site.extract("/page").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedSite, "{err:?}");
    // A "video" that is really a playlist of local files.
    let err = site.extract("/f/evil.mp4").await.unwrap_err();
    assert!(
        matches!(
            err.code,
            ErrorCode::Unprocessable | ErrorCode::UnsupportedSite | ErrorCode::BadGateway
        ),
        "{err:?}"
    );
}

/// Replace both tools with a script that looks for a way out of its container, so the boundary
/// itself is tested and not the tools' good behavior.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn neither_container_has_any_other_way_out() {
    let site = Site::start().await;
    let image = format!("ferrocrawl-media-probe:{:08x}", unique());
    let script = format!(
        r#"#!/usr/bin/python3
import os, socket, sys
def attempt(name, f):
    try:
        f(); return name
    except Exception:
        return None
def tcp(host, port):
    socket.create_connection((host, port), timeout=3).close()
found = [x for x in [
    attempt("canary", lambda: tcp("{canary}", 8080)),
    attempt("host", lambda: tcp("{host}", {port})),
    attempt("metadata", lambda: tcp("169.254.169.254", 80)),
    attempt("dns", lambda: socket.getaddrinfo("media.test", 80)),
    attempt("public-dns", lambda: socket.getaddrinfo("example.com", 80)),
    attempt("root", lambda: open("/etc/probe", "w")),
] if x]
if "--proxy" in sys.argv:
    proxy = sys.argv[sys.argv.index("--proxy") + 1].split("//")[1].split(":")
    found += [x for x in [attempt("proxy", lambda: tcp(proxy[0], int(proxy[1])))] if x]
    open("/work/report", "w").write("download:" + ",".join(found) + "\n")
    print("FILE /work/a.mp4")
else:
    out = sys.argv[-1].removeprefix("file:")
    open(out, "w").write(open("/work/report").read() + "convert:" + ",".join(found) + "\n")
"#,
        canary = site.canary.ip,
        host = site.host_ip,
        port = site.port,
    );
    let dir = std::env::temp_dir().join(format!("ferrocrawl-probe-{:08x}", unique()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("probe"), script).unwrap();
    std::fs::write(
        dir.join("Dockerfile"),
        format!(
            "FROM {}\nCOPY --chmod=0755 probe /usr/local/bin/probe\n",
            site.media_image
        ),
    )
    .unwrap();
    docker(&["build", "-q", "-t", &image, dir.to_str().unwrap()]);
    let mut settings = site.settings();
    settings.media_image = image.clone();
    settings.yt_dlp = "probe".into();
    settings.ffmpeg = "probe".into();
    let mut request = site.request("/f/clip.mp4");
    request.video = false;
    let result = site.extract_with(settings, request).await;
    let _ = Command::new(RUNTIME).args(["rmi", "-f", &image]).output();
    let _ = std::fs::remove_dir_all(&dir);
    let audio = result.unwrap().audio.unwrap();
    assert_eq!(
        std::fs::read_to_string(&audio.path).unwrap(),
        "download:proxy\nconvert:\n"
    );
    assert_eq!(site.canary.hits(), 0);
}

/// What a killed ferrocrawl leaves behind is removed by the next extraction once its deadline
/// is well past, and never before.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn leftovers_of_a_dead_process_are_removed_once_they_expire() {
    let site = Site::start().await;
    let id = format!("{:08x}{:08x}", unique(), unique().rotate_left(7));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let names = |expires: u64| {
        ["gw", "net", "work"].map(|part| format!("ferrocrawl-media-{part}-{expires}-{id}"))
    };
    let (dead, live) = (names(now - 1), names(now + 3600));
    for [gateway, network, volume] in [&dead, &live] {
        docker(&["create", "--name", gateway, &site.media_image]);
        docker(&["network", "create", "--internal", network]);
        docker(&["volume", "create", volume]);
    }
    let exists = |[gateway, network, volume]: &[String; 3]| {
        [
            docker(&["ps", "-aq", "--filter", &format!("name={gateway}")]),
            docker(&[
                "network",
                "ls",
                "-q",
                "--filter",
                &format!("name={network}"),
            ]),
            docker(&["volume", "ls", "-q", "--filter", &format!("name={volume}")]),
        ]
        .map(|found| !found.is_empty())
    };
    // No check that `dead` exists first: `docker` asserted each creation, and an extraction in a
    // test running beside this one may already have swept them.
    let _ = site.extract("/page").await;
    let (dead_left, live_left) = (exists(&dead), exists(&live));
    let [gateway, network, volume] = &live;
    docker(&["rm", "-f", gateway]);
    docker(&["network", "rm", network]);
    docker(&["volume", "rm", "-f", volume]);
    assert_eq!(dead_left, [false; 3], "expired leftovers were kept");
    assert_eq!(
        live_left, [true; 3],
        "a running extraction's resources were removed"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real containers: set FERROCRAWL_MEDIA_TESTS=1 and pass --run-ignored"]
async fn availability_reports_versions_or_what_is_missing() {
    let (egress_image, media_image) = images();
    let mut settings = MediaSettings::from_config(&Config::default());
    settings.egress_image = egress_image;
    settings.media_image = media_image;
    let media = ContainerMedia::with_runtime(RUNTIME, settings.clone(), 1);
    let versions = media.availability().await.unwrap();
    assert!(
        versions.contains("yt-dlp 20") && versions.contains("ffmpeg version"),
        "{versions}"
    );
    settings.media_image = "ferrocrawl-media:does-not-exist".into();
    let media = ContainerMedia::with_runtime(RUNTIME, settings, 1);
    let reason = media.availability().await.unwrap_err();
    assert!(reason.contains("does-not-exist"), "{reason}");
}
