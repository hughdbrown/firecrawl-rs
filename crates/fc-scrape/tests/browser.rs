//! The browser path of the scraper, driven with a scripted backend (PROMPT.md M6), and the
//! no-isolation fallback (PROMPT.md M0b).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::header;
use axum::routing::get;
use fc_browser::{FakeBackend, FakePage};
use fc_core::scrape::ScrapeRequest;
use fc_core::{ErrorCode, PrincipalId};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const ARTICLE: &str = "<!doctype html><html><head><title>Static</title></head><body><main>\
<h1>Static article</h1><p>Served over plain HTTP, no script needed at all.</p></main></body></html>";

const SPA: &str = r#"<!doctype html><html><head><title>App</title></head><body><div id="root"></div>
<noscript>You need to enable JavaScript to run this app.</noscript>
<script>var x = "a very long bundle"; function boot(){ /* ... */ } boot();</script></body></html>"#;

const RENDERED: &str = "<!DOCTYPE html><html><head><title>Rendered app</title></head><body><main>\
<h1>Rendered heading</h1><p>This paragraph only exists after JavaScript ran in the browser.</p>\
<a href=\"/next\">Next</a></main></body></html>";

async fn server() -> FixtureServer {
    FixtureServer::start(
        Router::new()
            .route(
                "/article",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], ARTICLE) }),
            )
            .route(
                "/spa",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], SPA) }),
            ),
    )
    .await
}

fn scraper(s: &FixtureServer) -> Scraper {
    let config = test_config(&[s.port()]);
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    Scraper::new(Arc::new(config), fetcher, robots, None)
}

fn request(body: Value) -> ScrapeRequest {
    fc_wire::parse_scrape_request(&body).unwrap()
}

/// PROMPT.md M0b: with the isolation mechanism unavailable, HTTP scraping keeps working and
/// every browser-backed request fails with the documented error, never an unisolated or
/// HTTP-only run.
#[tokio::test]
async fn without_isolation_http_works_and_browser_requests_fail_with_the_documented_error() {
    let s = server().await;
    let scraper = scraper(&s); // the default backend: no isolation available
    let cancel = CancellationToken::new();
    let url = s.url("/article");

    let doc = scraper
        .scrape(&request(json!({ "url": url.as_str() })), &cancel)
        .await
        .unwrap();
    assert!(doc.markdown.unwrap().contains("Static article"));
    assert_eq!(s.hits("/article"), 1);

    for body in [
        json!({ "url": url.as_str(), "actions": [{ "type": "click", "selector": "#a" }] }),
        json!({ "url": url.as_str(), "actions": [{ "type": "generatePDF" }] }),
        json!({ "url": url.as_str(), "actions": [{ "type": "executeJavascript", "script": "1" }] }),
        json!({ "url": url.as_str(), "waitFor": 500 }),
        json!({ "url": url.as_str(), "formats": ["screenshot"] }),
        json!({ "url": url.as_str(), "formats": ["branding"] }),
        json!({ "url": url.as_str(), "profile": { "name": "work" } }),
        json!({ "url": url.as_str(), "x-engine": "browser" }),
    ] {
        let err = scraper
            .scrape(&request(body.clone()), &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BrowserEgressUnavailable, "{body}");
        assert_eq!(err.code.as_str(), "BROWSER_EGRESS_UNAVAILABLE");
        let wire = fc_wire::error_body(&err);
        assert_eq!(wire["code"], "BROWSER_EGRESS_UNAVAILABLE", "{wire}");
    }
    assert_eq!(
        s.hits("/article"),
        1,
        "a browser-backed request must not fall back to HTTP"
    );
}

#[tokio::test]
async fn browser_requests_render_and_report_artifacts_actions_and_branding() {
    let s = server().await;
    let mut page = FakePage::with_html(RENDERED);
    page.eval_result = json!(42);
    let log = page.log.clone();
    let backend = Arc::new(FakeBackend::new(vec![page]));
    let scraper = scraper(&s).with_browser(backend.clone());
    let body = json!({
        "url": s.url("/article").as_str(),
        "formats": ["markdown", "links", "rawHtml", { "type": "screenshot", "fullPage": true }, "branding"],
        "mobile": true,
        "headers": { "X-Token": "abc" },
        "waitFor": 10,
        "actions": [
            { "type": "wait", "selector": "main" },
            { "type": "click", "selector": "a" },
            { "type": "screenshot" },
            { "type": "scrape" },
            { "type": "executeJavascript", "script": "40 + 2" },
            { "type": "generatePDF" }
        ]
    });
    let doc = scraper
        .scrape(&request(body), &CancellationToken::new())
        .await
        .unwrap();

    assert!(
        doc.markdown
            .as_deref()
            .unwrap()
            .contains("Rendered heading")
    );
    assert_eq!(doc.raw_html.as_deref(), Some(RENDERED));
    assert_eq!(doc.metadata.title.as_deref(), Some("Rendered app"));
    assert_eq!(doc.metadata.provider.as_deref(), Some("ferrocrawl-browser"));
    assert!(
        doc.links
            .as_ref()
            .unwrap()
            .iter()
            .any(|l| l.ends_with("/next"))
    );
    // No artifact store is configured here, so artifacts come back inline.
    assert!(
        doc.screenshot
            .as_deref()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert!(doc.branding.as_ref().unwrap().get("colors").is_some());
    let actions = doc.actions.as_ref().unwrap();
    assert_eq!(actions.screenshots.len(), 1);
    assert_eq!(actions.scrapes.len(), 1);
    assert_eq!(actions.javascript_returns, vec![json!(42)]);
    assert!(actions.pdfs[0].starts_with("data:application/pdf;base64,"));
    assert_eq!(
        s.hits("/article"),
        0,
        "the browser, not the HTTP engine, fetched the page"
    );

    let spec = backend.opened.lock().unwrap()[0].clone();
    assert!(spec.mobile);
    assert_eq!(spec.headers.get("X-Token").map(String::as_str), Some("abc"));
    let log = log.lock().unwrap().clone();
    assert!(
        log.contains(&"click:a".to_string()) && log.contains(&"pdf::false".to_string()),
        "{log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("close"));

    // The wire form of a browser document still conforms to the pinned scrape response.
    assert_conforms("POST", "/scrape", 200, &fc_wire::scrape_response(&doc));
}

#[tokio::test]
async fn client_rendered_pages_escalate_to_the_browser_when_one_is_available() {
    let s = server().await;
    let backend = Arc::new(FakeBackend::new(vec![FakePage::with_html(RENDERED)]));
    let scraper = scraper(&s).with_browser(backend);
    let doc = scraper
        .scrape(
            &request(json!({ "url": s.url("/spa").as_str() })),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(s.hits("/spa"), 1, "the HTTP engine is tried first");
    assert_eq!(doc.metadata.provider.as_deref(), Some("ferrocrawl-browser"));
    assert!(
        doc.markdown
            .unwrap()
            .contains("only exists after JavaScript ran")
    );
    assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);

    // `x-engine: http` opts out of escalation.
    let backend = Arc::new(FakeBackend::new(Vec::new()));
    let scraper = self::scraper(&s).with_browser(backend.clone());
    let doc = scraper
        .scrape(
            &request(json!({ "url": s.url("/spa").as_str(), "x-engine": "http" })),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(doc.metadata.provider.as_deref(), Some("ferrocrawl-http"));
    assert!(backend.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn profiles_are_scoped_to_their_principal() {
    let s = server().await;
    let backend = Arc::new(FakeBackend::new(vec![
        FakePage::with_html(RENDERED),
        FakePage::with_html(RENDERED),
    ]));
    let scraper = scraper(&s).with_browser(backend.clone());
    let body = json!({ "url": s.url("/article").as_str(), "profile": { "name": "shop", "saveChanges": true } });
    for who in ["alice", "bob"] {
        scraper
            .scrape_as(
                &request(body.clone()),
                &PrincipalId::new(who),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let opened = backend.opened.lock().unwrap().clone();
    let (a, b) = (
        opened[0].profile.clone().unwrap(),
        opened[1].profile.clone().unwrap(),
    );
    assert_ne!(
        a.dir, b.dir,
        "the same profile name must not be shared across principals"
    );
    assert!(a.save_changes);
    assert!(
        !a.dir.to_string_lossy().contains("shop"),
        "paths never contain raw names"
    );
}

#[tokio::test]
async fn zero_data_retention_rejects_stored_artifacts_before_any_fetch() {
    let s = server().await;
    let backend = Arc::new(FakeBackend::new(Vec::new()));
    let scraper = scraper(&s).with_browser(backend.clone());
    let url = s.url("/article");
    for body in [
        json!({ "url": url.as_str(), "zeroDataRetention": true, "formats": ["screenshot"] }),
        json!({ "url": url.as_str(), "zeroDataRetention": true, "actions": [{ "type": "generatePDF" }] }),
        json!({ "url": url.as_str(), "zeroDataRetention": true, "profile": { "name": "p", "saveChanges": true } }),
    ] {
        let err = scraper
            .scrape(&request(body.clone()), &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest, "{body}");
        assert!(err.message.contains("zeroDataRetention"), "{}", err.message);
    }
    assert!(backend.opened.lock().unwrap().is_empty());
    assert_eq!(s.hits("/article"), 0);
}
