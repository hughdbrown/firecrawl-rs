//! The real listeners, against a page that had its own name resolved to this machine.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use fc_testkit::test_config;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start(dir: &Path, args: &[&str], ports: [u16; 3]) -> Child {
    let mut config = test_config(&[]);
    let [public, admin, mcp] = ports.map(|p| format!("127.0.0.1:{p}").parse().unwrap());
    config.server.bind = public;
    config.server.admin_bind = admin;
    config.mcp.bind = mcp;
    config.server.public_base_url = format!("http://{public}");
    config.storage.database_url = format!("sqlite://{}/ferrocrawl.db", dir.display());
    config.storage.blob_dir = dir.join("blobs").display().to_string();
    let path = dir.join("test.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let mut child = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"))
        .arg("--config")
        .arg(&path)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(60), async {
        while !lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("listening on")
        {}
    })
    .await
    .unwrap();
    // Keep reading, so that the child can write.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    child
}

/// The status line and body of one request.
async fn raw(port: u16, head: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{head}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    let body = answer.split_once("\r\n\r\n").unwrap().1.to_string();
    (status, body)
}

const EVIL: &str = "Host: rebind.evil.example";
const FILE: &str = "GET /v2/files/019a0000-0000-7000-8000-000000000001 HTTP/1.1";

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_pages_on_both_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let ports = [free_port(), free_port(), free_port()];
    let _server = start(dir.path(), &["serve"], ports).await;
    let [public, admin, _] = ports;
    let own = format!("Host: localhost:{public}");
    let scrape = r#"{"url":"http://169.254.169.254/"}"#;
    let post = "POST /v2/scrape HTTP/1.1";
    for head in [
        format!("{post}\r\n{EVIL}\r\nOrigin: http://evil.example\r\nContent-Type: text/plain"),
        format!("{post}\r\n{EVIL}\r\nContent-Type: application/json"),
        format!("{post}\r\n{own}\r\nOrigin: http://evil.example\r\nContent-Type: text/plain"),
        format!("GET /v2/crawl/active HTTP/1.1\r\n{EVIL}"),
        format!("{FILE}\r\n{EVIL}"),
    ] {
        assert_eq!(raw(public, &head, scrape).await.0, 403, "{head}");
    }
    let (status, _) = raw(
        public,
        &format!("{post}\r\n{own}\r\nContent-Type: text/plain"),
        scrape,
    )
    .await;
    assert_eq!(status, 415);
    // A program: refused only for the address that it asks for.
    let (_, body) = raw(
        public,
        &format!("{post}\r\n{own}\r\nContent-Type: application/json"),
        scrape,
    )
    .await;
    assert!(body.contains("URL_BLOCKED"), "{body}");
    let metrics = "GET /metrics HTTP/1.1";
    assert_eq!(raw(admin, &format!("{metrics}\r\n{EVIL}"), "").await.0, 403);
    let (status, _) = raw(admin, &format!("{metrics}\r\nHost: 127.0.0.1:{admin}"), "").await;
    assert_eq!(status, 200);
    // What the service and the menu bar app probe with.
    let probe = fc_service::get(
        format!("127.0.0.1:{public}").parse().unwrap(),
        "/readyz",
        Duration::from_secs(5),
    );
    let ready: Value = serde_json::from_str(&probe.unwrap().body).unwrap();
    assert_eq!(ready["status"], "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_links_of_the_mcp_listener_are_guarded_like_its_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let ports = [free_port(), free_port(), free_port()];
    let _server = start(dir.path(), &["mcp", "--transport", "http"], ports).await;
    let mcp = ports[2];
    assert_eq!(raw(mcp, &format!("{FILE}\r\n{EVIL}"), "").await.0, 403);
    let own = format!("{FILE}\r\nHost: localhost:{mcp}");
    assert_eq!(raw(mcp, &own, "").await.0, 404);
    let page = format!("{own}\r\nOrigin: http://evil.example");
    assert_eq!(raw(mcp, &page, "").await.0, 403);
    let own_page = format!("{own}\r\nOrigin: http://localhost:{mcp}");
    assert_eq!(raw(mcp, &own_page, "").await.0, 404);
    // The endpoint itself serves no pages.
    let post = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost:{mcp}\r\nOrigin: http://localhost:{mcp}\r\nContent-Type: application/json"
    );
    assert_eq!(raw(mcp, &post, "{}").await.0, 403);
}
