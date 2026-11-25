//! `GET /v2/files/{id}`: artifact delivery, ownership and signed URLs (PROMPT.md M5, §2.15.4).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::{ArtifactSink, PrincipalId, SystemClock};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{as_client, assert_conforms_local, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

async fn app(keys: &[(&str, &str)], blobs: &std::path::Path) -> (Router, AppState) {
    app_with(keys, blobs, &[], None).await
}

async fn app_with(
    keys: &[(&str, &str)],
    blobs: &std::path::Path,
    ports: &[u16],
    browser: Option<Arc<dyn fc_browser::BrowserBackend>>,
) -> (Router, AppState) {
    let mut config: Config = test_config(ports);
    config.storage.blob_dir = blobs.to_string_lossy().into_owned();
    config.server.api_keys = keys
        .iter()
        .map(|(principal, raw)| ApiKeyConfig {
            principal: (*principal).into(),
            key_sha256: sha256_hex(raw),
        })
        .collect();
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let config = Arc::new(config);
    let mut scraper = Scraper::new(config.clone(), fetcher, robots, None);
    if let Some(browser) = browser {
        scraper = scraper.with_browser(browser);
    }
    let state = AppState::new(
        config,
        scraper,
        Store::in_memory().await.unwrap(),
        Arc::new(SystemClock),
    );
    (as_client(router(state.clone())), state)
}

async fn get(
    app: &Router,
    path_and_query: &str,
    key: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(path_and_query);
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

fn described(status: StatusCode, headers: &HeaderMap) -> Value {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    json!({
        "status": status.as_u16(),
        "contentType": h("content-type"),
        "xContentTypeOptions": h("x-content-type-options"),
        "contentSecurityPolicy": h("content-security-policy"),
        "contentDisposition": h("content-disposition"),
    })
}

/// The path and query of a URL minted by the artifact store.
fn local(url: &str) -> String {
    let parsed = url::Url::parse(url).unwrap();
    format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""))
}

#[tokio::test]
async fn owners_and_signed_urls_get_the_file_and_everyone_else_gets_the_same_404() {
    let dir = tempfile::tempdir().unwrap();
    let (app, state) = app(&[("alice", "fc-alice"), ("bob", "fc-bob")], dir.path()).await;
    let url = state
        .artifacts
        .store(
            &PrincipalId::new("alice"),
            "image/png",
            b"\x89PNG-bytes".to_vec(),
        )
        .await
        .unwrap();
    assert!(url.starts_with("http://127.0.0.1:3002/v2/files/"), "{url}");
    assert!(
        !url.contains(&*dir.path().to_string_lossy()),
        "no filesystem path in the URL"
    );
    let signed = local(&url);
    let bare = signed.split('?').next().unwrap().to_string();

    // The signed URL works with no key at all (it is what the scrape response carries).
    let (status, headers, body) = get(&app, &signed, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"\x89PNG-bytes");
    assert_conforms_local("files", &described(status, &headers));
    assert_eq!(headers["content-disposition"], "inline");

    // The owner can fetch it by ID with their key.
    let (status, _, body) = get(&app, &bare, Some("fc-alice")).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, &b"\x89PNG-bytes"[..])
    );

    // Another principal, no key, a wrong key, a tampered or expired signature and an unknown
    // ID all look identical: a foreign ID is not distinguishable from a missing one.
    let unknown = format!("/v2/files/{}", fc_core::JobId::new());
    let tampered = signed.replace("signature=", "signature=0");
    let expired = {
        let query = url::Url::parse(&url).unwrap();
        let sig = query
            .query_pairs()
            .find(|(k, _)| k == "signature")
            .unwrap()
            .1
            .to_string();
        format!("{bare}?expires=1&signature={sig}")
    };
    let mut bodies = Vec::new();
    for (path, key) in [
        (bare.as_str(), Some("fc-bob")),
        (bare.as_str(), None),
        (bare.as_str(), Some("fc-nope")),
        (tampered.as_str(), None),
        (expired.as_str(), None),
        (unknown.as_str(), Some("fc-alice")),
        ("/v2/files/not-a-uuid", Some("fc-alice")),
    ] {
        let (status, _, body) = get(&app, path, key).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} {key:?}");
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "NOT_FOUND");
        bodies.push(body);
    }
    assert!(
        bodies.windows(2).all(|w| w[0] == w[1]),
        "404 bodies must be identical: {bodies:?}"
    );
}

#[tokio::test]
async fn non_image_types_download_as_attachments_and_unknown_types_are_opaque() {
    let dir = tempfile::tempdir().unwrap();
    let (app, state) = app(&[], dir.path()).await;
    for (stored, served, disposition) in [
        ("application/pdf", "application/pdf", "attachment"),
        // Scraped HTML is never served as active content on the API origin.
        ("text/html", "application/octet-stream", "attachment"),
        ("image/svg+xml", "application/octet-stream", "attachment"),
    ] {
        let url = state
            .artifacts
            .store(
                &PrincipalId::local(),
                stored,
                b"<script>alert(1)</script>".to_vec(),
            )
            .await
            .unwrap();
        let (status, headers, _) = get(&app, &local(&url), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], served, "{stored}");
        assert_eq!(headers["content-disposition"], disposition, "{stored}");
        assert_conforms_local("files", &described(status, &headers));
    }
    // With auth off, everything belongs to the local principal, so the bare ID works too.
    let url = state
        .artifacts
        .store(&PrincipalId::local(), "image/png", b"x".to_vec())
        .await
        .unwrap();
    let bare = local(&url).split('?').next().unwrap().to_string();
    assert_eq!(get(&app, &bare, None).await.0, StatusCode::OK);
}

/// A browser scrape through the API stores its screenshot and PDF as artifacts: the response
/// carries signed `/v2/files` URLs that download the bytes, owned by the caller.
#[tokio::test]
async fn scrape_screenshots_and_pdfs_are_delivered_as_signed_file_urls() {
    use fc_browser::{FakeBackend, FakePage};
    let site = fc_testkit::FixtureServer::start(Router::new()).await;
    let dir = tempfile::tempdir().unwrap();
    let page = FakePage::with_html(
        "<html><head><title>T</title></head><body><main><h1>T</h1><p>Rendered body text.</p></main></body></html>",
    );
    let backend = Arc::new(FakeBackend::new(vec![page]));
    let (app, _) = app_with(
        &[("alice", "fc-alice"), ("bob", "fc-bob")],
        dir.path(),
        &[site.port()],
        Some(backend),
    )
    .await;

    let body = json!({
        "url": site.url("/page").as_str(),
        "formats": ["markdown", "screenshot"],
        "actions": [{ "type": "generatePDF" }]
    });
    let request = Request::builder()
        .method("POST")
        .uri("/v2/scrape")
        .header("authorization", "Bearer fc-alice")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    fc_testkit::assert_conforms("POST", "/scrape", 200, &body);

    let screenshot = body["data"]["screenshot"].as_str().unwrap();
    let pdf = body["data"]["actions"]["pdfs"][0].as_str().unwrap();
    assert!(
        screenshot.contains("/v2/files/") && screenshot.contains("signature="),
        "{screenshot}"
    );

    let (status, headers, bytes) = get(&app, &local(screenshot), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/png");
    assert!(bytes.starts_with(b"\x89PNG"));
    let (status, headers, bytes) = get(&app, &local(pdf), None).await;
    assert_eq!(
        (status, &headers["content-disposition"]),
        (StatusCode::OK, &"attachment".parse().unwrap())
    );
    assert!(bytes.starts_with(b"%PDF"));

    // By bare ID the file belongs to alice, not bob.
    let bare = local(screenshot).split('?').next().unwrap().to_string();
    assert_eq!(get(&app, &bare, Some("fc-alice")).await.0, StatusCode::OK);
    assert_eq!(
        get(&app, &bare, Some("fc-bob")).await.0,
        StatusCode::NOT_FOUND
    );
}
