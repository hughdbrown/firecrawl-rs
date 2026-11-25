//! Scraper (HTTP engine) against the local fixture server (PROMPT.md M4).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use fc_adblock::AdBlocker;
use fc_core::ErrorCode;
use fc_core::config::Config;
use fc_core::scrape::ScrapeRequest;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const ARTICLE: &str = r#"<!doctype html><html lang="en"><head>
<title>Ferrous Crawling 101</title>
<meta name="description" content="A tutorial about polite crawling.">
<meta property="og:title" content="Ferrous Crawling">
</head><body>
<nav><a href="/">Home</a> <a href="/about">About us</a></nav>
<div class="cookie-consent">We use cookies. Accept all?</div>
<main><article>
<h1>Ferrous Crawling 101</h1>
<p>Polite crawlers respect robots.txt and rate limits. Contact crawl@example.com for help.</p>
<p>Read the <a href="/guide/next">next chapter</a> for details.</p>
<pre><code class="language-rust">fn main() { println!("hi"); }</code></pre>
</article></main>
<footer>Copyright 2026 Footer Corp</footer>
</body></html>"#;

const SPA: &str = r#"<!doctype html><html><head><title>App</title></head><body><div id="root"></div>
<noscript>You need to enable JavaScript to run this app.</noscript>
<script>var x = "a very long bundle"; function boot(){ /* ... */ } boot();</script></body></html>"#;

async fn server() -> FixtureServer {
    let router = Router::new()
        .route(
            "/article",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    ARTICLE,
                )
            }),
        )
        .route(
            "/spa",
            get(|| async { ([(header::CONTENT_TYPE, "text/html")], SPA) }),
        )
        .route(
            "/missing",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "text/html")],
                    "<h1>Not here</h1>",
                )
            }),
        )
        .route(
            "/data.json",
            get(|| async { ([(header::CONTENT_TYPE, "application/json")], r#"{"a": 1}"#) }),
        )
        .route(
            "/doc.pdf",
            get(|| async {
                ([(header::CONTENT_TYPE, "application/pdf")], "%PDF-1.7 fake").into_response()
            }),
        )
        .route(
            "/huge",
            get(|| async {
                // Every paragraph reopens the formatting element with all its attributes.
                let attrs: String = (0..250).map(|i| format!(" a{i}")).collect();
                let page = format!(
                    "<a href=/first>first</a><p><b{attrs}>{}</p></b><a href=/last>last</a>",
                    "<p>x".repeat(9_000)
                );
                axum::response::Html(page)
            }),
        )
        .route("/private/secret", get(|| async { "secret" }))
        .route(
            "/robots.txt",
            get(|| async { "User-agent: *\nDisallow: /private\n" }),
        );
    FixtureServer::start(router).await
}

fn scraper_with(config: Config, adblock: Option<Arc<AdBlocker>>) -> Scraper {
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    Scraper::new(Arc::new(config), fetcher, robots, adblock)
}

fn request(body: serde_json::Value) -> ScrapeRequest {
    fc_wire::parse_scrape_request(&body).unwrap()
}

#[tokio::test]
async fn scrapes_main_content_to_markdown_with_metadata() {
    let s = server().await;
    let scraper = scraper_with(test_config(&[s.port()]), None);
    let req = request(
        json!({"url": s.url("/article").as_str(), "formats": ["markdown", "links", "rawHtml", "html"]}),
    );
    let doc = scraper
        .scrape(&req, &CancellationToken::new())
        .await
        .unwrap();
    let md = doc.markdown.clone().unwrap();
    assert!(md.contains("Polite crawlers respect robots.txt"), "{md}");
    assert!(md.contains("```rust"), "{md}");
    assert!(
        !md.contains("Footer Corp") && !md.contains("About us"),
        "boilerplate kept: {md}"
    );
    assert!(
        md.contains(&format!("({})", s.url("/guide/next"))),
        "links must be absolute: {md}"
    );
    assert_eq!(doc.metadata.title.as_deref(), Some("Ferrous Crawling 101"));
    assert_eq!(
        doc.metadata.description.as_deref(),
        Some("A tutorial about polite crawling.")
    );
    assert_eq!(doc.metadata.status_code, 200);
    assert_eq!(doc.metadata.source_url, s.url("/article").to_string());
    assert!(doc.links.unwrap().contains(&s.url("/about").to_string()));
    assert!(doc.raw_html.unwrap().contains("<nav>"));
    assert!(!doc.html.unwrap().contains("<footer"));
    let wire = fc_wire::scrape_response(
        &scraper
            .scrape(&req, &CancellationToken::new())
            .await
            .unwrap(),
    );
    assert_conforms("POST", "/scrape", 200, &wire);
    assert_eq!(wire["data"]["metadata"]["og:title"], "Ferrous Crawling");
}

#[tokio::test]
async fn default_config_blocks_loopback_targets() {
    let s = server().await;
    let mut cfg = Config::default();
    cfg.fetch.allowed_ports.push(s.port());
    let err = scraper_with(cfg, None)
        .scrape(
            &request(json!({"url": s.url("/article").as_str()})),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);
    assert_eq!(s.hits("/article"), 0);
}

#[tokio::test]
async fn robots_disallow_is_enforced_and_can_be_disabled_by_the_operator() {
    let s = server().await;
    let req = request(json!({"url": s.url("/private/secret").as_str()}));
    let err = scraper_with(test_config(&[s.port()]), None)
        .scrape(&req, &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RobotsBlocked);
    assert_eq!(s.hits("/private/secret"), 0);
    let mut cfg = test_config(&[s.port()]);
    cfg.fetch.respect_robots_default = false;
    assert!(
        scraper_with(cfg, None)
            .scrape(&req, &CancellationToken::new())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn http_errors_are_documents_with_status_and_error() {
    let s = server().await;
    let doc = scraper_with(test_config(&[s.port()]), None)
        .scrape(
            &request(json!({"url": s.url("/missing").as_str()})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(doc.metadata.status_code, 404);
    assert_eq!(doc.metadata.error.as_deref(), Some("Not Found"));
}

#[tokio::test]
async fn text_pdf_and_raw_base64_dispatch() {
    let s = server().await;
    let scraper = scraper_with(test_config(&[s.port()]), None);
    let json_doc = scraper
        .scrape(
            &request(
                json!({"url": s.url("/data.json").as_str(), "formats": ["markdown", "rawBase64"]}),
            ),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(json_doc.markdown.as_deref(), Some(r#"{"a": 1}"#));
    assert_eq!(json_doc.raw_base64.as_deref(), Some("eyJhIjogMX0="));
    let err = scraper
        .scrape(
            &request(json!({"url": s.url("/doc.pdf").as_str()})),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    // Not really a PDF (`tests/documents.rs` covers real ones).
    assert_eq!(err.code, ErrorCode::BadRequest);
    assert!(err.message.contains("pdf"), "{}", err.message);
}

#[tokio::test]
async fn fast_redaction_and_unbuilt_options() {
    let s = server().await;
    let scraper = scraper_with(test_config(&[s.port()]), None);
    let doc = scraper
        .scrape(
            &request(json!({"url": s.url("/article").as_str(), "redactPII": {"mode": "fast"}})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let md = doc.markdown.unwrap();
    assert!(
        md.contains("<EMAIL>") && !md.contains("crawl@example.com"),
        "{md}"
    );
    for body in [
        json!({"url": s.url("/article").as_str(), "redactPII": true}),
        json!({"url": s.url("/article").as_str(), "formats": ["summary"]}),
    ] {
        let err = scraper
            .scrape(&request(body.clone()), &CancellationToken::new())
            .await
            .unwrap_err();
        // No model is configured: the feature is named and nothing is fetched half-way.
        assert_eq!(err.code, ErrorCode::ServiceUnavailable, "{body}");
        assert!(err.message.contains("llm.enabled"), "{}", err.message);
    }
    // lockdown is cache-only (M8): with no cache configured it is always a miss, never a fetch.
    let err = scraper
        .scrape(
            &request(json!({"url": s.url("/article").as_str(), "lockdown": true})),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LockdownCacheMiss, "{err:?}");
    assert!(
        !err.message.contains("article"),
        "a lockdown miss never logs the URL"
    );
    assert_eq!(s.hits("/article"), 1, "rejected requests must not fetch");
}

#[tokio::test]
async fn client_rendered_pages_carry_a_warning() {
    let s = server().await;
    let doc = scraper_with(test_config(&[s.port()]), None)
        .scrape(
            &request(json!({"url": s.url("/spa").as_str()})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    // No browser in this scraper: the HTTP result is returned, and the warning says why it
    // may be incomplete instead of degrading silently.
    assert!(
        doc.warnings
            .iter()
            .any(|w| w.contains("JavaScript") && w.contains("BROWSER_EGRESS_UNAVAILABLE")),
        "{:?}",
        doc.warnings
    );
}

#[tokio::test]
async fn block_ads_applies_cosmetic_filters() {
    let s = server().await;
    let adblock = Arc::new(AdBlocker::from_lists(&["##.cookie-consent\n"]));
    let full = json!({"url": s.url("/article").as_str(), "onlyMainContent": false});
    let scraper = scraper_with(test_config(&[s.port()]), Some(adblock));
    let md = scraper
        .scrape(&request(full.clone()), &CancellationToken::new())
        .await
        .unwrap()
        .markdown
        .unwrap();
    assert!(!md.contains("We use cookies"), "{md}");
    let mut no_block = full;
    no_block["blockAds"] = json!(false);
    let md = scraper
        .scrape(&request(no_block), &CancellationToken::new())
        .await
        .unwrap()
        .markdown
        .unwrap();
    assert!(md.contains("We use cookies"), "{md}");
}

#[tokio::test]
async fn shared_profile_rejects_skip_tls() {
    let s = server().await;
    let mut cfg = test_config(&[s.port()]);
    cfg.security.profile = fc_core::config::SecurityProfile::Shared;
    let err = scraper_with(cfg, None)
        .scrape(
            &request(json!({"url": s.url("/article").as_str(), "skipTlsVerification": true})),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ProfileForbidden);
}

#[tokio::test]
async fn a_page_past_the_parsers_limits_is_read_up_to_them_with_a_warning() {
    let s = server().await;
    let scraper = scraper_with(test_config(&[s.port()]), None);
    let body = json!({"url": s.url("/huge").as_str(), "formats": ["links"], "timeout": 60000});
    let doc = scraper
        .scrape(&request(body), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(doc.links.unwrap(), [s.url("/first").to_string()]);
    assert!(
        doc.warnings.iter().any(|w| w.contains("parser's limits")),
        "{:?}",
        doc.warnings
    );
}
