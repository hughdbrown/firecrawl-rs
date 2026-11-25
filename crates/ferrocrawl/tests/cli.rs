//! `ferrocrawl scrape` end to end: the real binary against the local fixture server, with a test
//! config that allowlists loopback and the fixture port (PROMPT.md M4 acceptance).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use assert_cmd::Command;
use axum::Router;
use axum::routing::get;
use fc_testkit::{FixtureServer, assert_conforms, write_test_config};

const ARTICLE: &str = r#"<!doctype html><html lang="en"><head><title>Rivers of Rust</title></head><body>
<header><nav><a href="/">Home</a> <a href="/shop">Shop now</a></nav></header>
<main><article><h1>Rivers of Rust</h1>
<p>Iron oxide colors the river banks a deep orange every autumn.</p>
<table><tr><th>Mineral</th><th>Color</th></tr><tr><td>Hematite</td><td>Red</td></tr></table>
</article></main><footer>All rights reserved by Example Footer Ltd</footer></body></html>"#;

async fn fixture() -> FixtureServer {
    FixtureServer::start(Router::new().route(
        "/article.html",
        get(|| async { axum::response::Html(ARTICLE) }),
    ))
    .await
}

fn ferrocrawl() -> Command {
    let mut cmd = Command::cargo_bin("ferrocrawl").unwrap();
    // Keep the host environment from leaking config into the test.
    cmd.env_remove("FERROCRAWL_CONFIG")
        .env("XDG_DATA_HOME", env!("CARGO_TARGET_TMPDIR"))
        .env("XDG_CONFIG_HOME", env!("CARGO_TARGET_TMPDIR"));
    cmd
}

#[tokio::test(flavor = "multi_thread")]
async fn scrape_prints_main_content_markdown() {
    let server = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_test_config(dir.path(), &[server.port()]);
    let url = server.url("/article.html").to_string();
    let output = tokio::task::spawn_blocking(move || {
        ferrocrawl()
            .arg("--config")
            .arg(&config)
            .args(["scrape", &url])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let md = String::from_utf8(output.stdout).unwrap();
    assert!(md.contains("# Rivers of Rust"), "{md}");
    assert!(md.contains("Iron oxide colors the river banks"), "{md}");
    assert!(
        md.contains("| Mineral  | Color |") && md.contains("| Hematite | Red   |"),
        "table must be GFM: {md}"
    );
    assert!(
        !md.contains("Shop now") && !md.contains("Example Footer"),
        "boilerplate kept: {md}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scrape_json_output_conforms_to_contract() {
    let server = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_test_config(dir.path(), &[server.port()]);
    let url = server.url("/article.html").to_string();
    let output = tokio::task::spawn_blocking(move || {
        ferrocrawl()
            .arg("--config")
            .arg(&config)
            .args(["scrape", &url, "--json", "-f", "markdown", "-f", "links"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_conforms("POST", "/scrape", 200, &body);
    assert_eq!(body["data"]["metadata"]["title"], "Rivers of Rust");
}

#[tokio::test(flavor = "multi_thread")]
async fn default_config_refuses_loopback_with_documented_code() {
    let server = fixture().await;
    let url = server.url("/article.html").to_string();
    let dir = tempfile::tempdir().unwrap();
    let output = tokio::task::spawn_blocking(move || {
        // Run in an empty directory so no ./ferrocrawl.toml is picked up.
        ferrocrawl()
            .current_dir(dir.path())
            .args(["scrape", &url, "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], "URL_BLOCKED");
    assert_eq!(server.hits("/article.html"), 0);
}

#[test]
fn invalid_config_is_reported_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.toml");
    std::fs::write(&path, "[server]\nbind = \"0.0.0.0:3002\"\n").unwrap();
    let output = ferrocrawl()
        .arg("--config")
        .arg(&path)
        .args(["scrape", "https://example.com"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("security.profile"));
}

#[tokio::test(flavor = "multi_thread")]
async fn map_prints_discovered_urls_and_contract_json() {
    let server = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_test_config(dir.path(), &[server.port()]);
    let url = server.url("/article.html").to_string();
    let expected = server.url("/shop").to_string();
    tokio::task::spawn_blocking(move || {
        for json_output in [false, true] {
            let mut cmd = ferrocrawl();
            cmd.arg("--config").arg(&config).args([
                "map",
                &url,
                "--sitemap",
                "skip",
                "--search",
                "shop",
                "--limit",
                "1",
            ]);
            if json_output {
                cmd.arg("--json");
            }
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if json_output {
                let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_conforms("POST", "/map", 200, &body);
                assert_eq!(body["links"][0]["url"], expected);
            } else {
                assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
            }
        }
    })
    .await
    .unwrap();
}
