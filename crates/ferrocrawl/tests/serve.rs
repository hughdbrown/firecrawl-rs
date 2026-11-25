//! `ferrocrawl serve` end to end: the real binary serving the REST API, exercised over HTTP and
//! (gated) by the pinned official Firecrawl SDKs with only the base URL changed (PROMPT.md M5).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};

const PAGE: &str = "<html><head><title>Compat Page</title></head><body><nav>Menu</nav>\
<main><h1>Compat Page</h1><p>Served through ferrocrawl for SDK compatibility.</p>\
<a href=\"/next\">Next</a></main></body></html>";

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

async fn start(fixture_port: u16) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let (port, admin) = (free_port(), free_port());
    let mut config = test_config(&[fixture_port]);
    config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
    config.server.admin_bind = format!("127.0.0.1:{admin}").parse().unwrap();
    config.server.public_base_url = format!("http://127.0.0.1:{port}");
    config.storage.database_url = format!("sqlite://{}/db/ferrocrawl.db", dir.path().display());
    config.storage.blob_dir = dir.path().join("blobs").display().to_string();
    let path = dir.path().join("ferrocrawl.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let child = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"))
        .arg("--config")
        .arg(&path)
        .arg("serve")
        .env_remove("FERROCRAWL_CONFIG")
        .env("XDG_DATA_HOME", env!("CARGO_TARGET_TMPDIR"))
        .env("XDG_CONFIG_HOME", env!("CARGO_TARGET_TMPDIR"))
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
        if client
            .get(format!("{}/livez", server.base))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("ferrocrawl serve did not become live");
}

async fn fixture() -> FixtureServer {
    const NEXT: &str = "<html><head><title>Next Page</title></head><body><main><h1>Next</h1>\
<p>The second page.</p></main></body></html>";
    FixtureServer::start(
        Router::new()
            .route("/page", get(|| async { axum::response::Html(PAGE) }))
            .route("/next", get(|| async { axum::response::Html(NEXT) })),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_answers_scrape_and_status_over_http() {
    let site = fixture().await;
    let server = start(site.port()).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/v2/scrape", server.base))
        .json(&json!({"url": site.url("/page").as_str(), "formats": ["markdown", "links"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_conforms("POST", "/scrape", 200, &body);
    assert!(
        body["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Served through ferrocrawl")
    );
    let id = body["data"]["metadata"]["scrapeId"].as_str().unwrap();
    let again: Value = client
        .get(format!("{}/v2/scrape/{id}", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["data"]["markdown"], body["data"]["markdown"]);
    let ready: Value = client
        .get(format!("{}/readyz", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ready["checks"]["database"], "ok");
}

fn compat_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat")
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

/// The pinned official SDKs scrape, map, crawl and batch through ferrocrawl with only the base URL changed.
/// Gated: needs `uv`, `node` and the installed pinned packages (`just test-compat`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node and pinned SDKs; run with `just test-compat`"]
async fn pinned_sdks_scrape_map_crawl_and_batch_through_ferrocrawl() {
    let site = fixture().await;
    let server = start(site.port()).await;
    let target = site.url("/page").to_string();
    let base = server.base.clone();
    tokio::task::spawn_blocking(move || {
        let mut py = Command::new("uv");
        py.current_dir(compat_dir().join("python")).args([
            "run",
            "--locked",
            "python",
            "-I",
            "compat_scrape.py",
        ]);
        run_sdk(py, &base, &target);
        let mut js = Command::new("node");
        js.current_dir(compat_dir().join("node"))
            .arg("compat_scrape.mjs");
        run_sdk(js, &base, &target);
    })
    .await
    .unwrap();
}

/// The pinned official SDKs upload documents to `/v2/parse` with only the base URL changed.
/// Gated like the test above.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node and pinned SDKs; run with `just test-compat`"]
async fn pinned_sdks_parse_through_ferrocrawl() {
    let server = start(free_port()).await;
    let base = server.base.clone();
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs");
    tokio::task::spawn_blocking(move || {
        let docs = docs.to_string_lossy();
        let mut py = Command::new("uv");
        py.current_dir(compat_dir().join("python")).args([
            "run",
            "--locked",
            "python",
            "-I",
            "compat_parse.py",
        ]);
        run_sdk(py, &base, &docs);
        let mut js = Command::new("node");
        js.current_dir(compat_dir().join("node"))
            .arg("compat_parse.mjs");
        run_sdk(js, &base, &docs);
    })
    .await
    .unwrap();
}

/// Selectors times elements: a minute of extraction, with nothing for the parser's limits to stop.
fn endless_scrape(site: &FixtureServer, timeout: u64) -> Value {
    let selectors: Vec<String> = (0..20_000).map(|i| format!("div.x{i} > p.y")).collect();
    json!({"url": site.url("/long").as_str(), "formats": ["markdown"], "excludeTags": selectors,
           "timeout": timeout, "maxAge": 0})
}

async fn long_fixture() -> FixtureServer {
    let long = "<div class=x><p>some words</p></div>".repeat(80_000);
    let page = move || async { axum::response::Html(long) };
    FixtureServer::start(Router::new().route("/long", get(page))).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_takes_long_to_read_ends_at_the_timeout() {
    let site = long_fixture().await;
    let server = start(site.port()).await;
    let client = reqwest::Client::new();
    let started = std::time::Instant::now();
    let response = client
        .post(format!("{}/v2/scrape", server.base))
        .json(&endless_scrape(&site, 2000))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 408);
    assert!(started.elapsed() < Duration::from_secs(15));
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["code"], "SCRAPE_TIMEOUT", "{body}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_is_honoured_while_a_page_is_being_read() {
    let site = long_fixture().await;
    let mut server = start(site.port()).await;
    let request = reqwest::Client::new()
        .post(format!("{}/v2/scrape", server.base))
        .json(&endless_scrape(&site, 120_000))
        .send();
    let request = tokio::spawn(request);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!request.is_finished(), "the scrape is still running");
    Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    for _ in 0..100 {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the server went on reading the page after SIGTERM");
}
