//! Source cache and change tracking against the fixture server (PROMPT.md M8).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::header;
use axum::routing::get;
use fc_core::config::Config;
use fc_core::scrape::ScrapeRequest;
use fc_core::{Clock, ErrorCode, PrincipalId};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::{Scraper, StoredSourceCache};
use fc_store::Store;
use fc_testkit::{FixtureServer, test_config};
use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

/// A page whose body changes every `n`th call, for change tracking.
async fn server() -> FixtureServer {
    let counter = Arc::new(AtomicUsize::new(0));
    let email_page = "Contact ops@example.com for details.";
    let router = Router::new()
        .route(
            "/page",
            get(move || {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                // The first fetch serves v1; every later fetch serves v2, so a repeated
                // scrape of the same version can observe `same` and a changed one `changed`.
                let body = if n == 0 {
                    format!("<html><body><main><h1>v1</h1><p>{email_page}</p></main></body></html>")
                } else {
                    "<html><body><main><h1>v2</h1><p>Changed body.</p></main></body></html>"
                        .to_string()
                };
                async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body) }
            }),
        )
        .route(
            "/stable",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    "<html><body><main><p>Always the same.</p></main></body></html>",
                )
            }),
        )
        .route("/flaky", {
            let gone_after = Arc::new(AtomicUsize::new(0));
            get(move || {
                let n = gone_after.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        axum::response::IntoResponse::into_response((
                            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                            "<html><body><main><p>Here while it lasts.</p></main></body></html>",
                        ))
                    } else {
                        axum::response::IntoResponse::into_response((
                            axum::http::StatusCode::NOT_FOUND,
                            [(header::CONTENT_TYPE, "text/html")],
                            "<html><body>gone</body></html>",
                        ))
                    }
                }
            })
        })
        .route(
            "/gone",
            get(|| async {
                (
                    axum::http::StatusCode::GONE,
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html><body>gone</body></html>",
                )
            }),
        );
    FixtureServer::start(router).await
}

/// A settable clock: cache and history expiry are driven by it, never by real time.
#[derive(Debug)]
struct TestClock(AtomicI64);
#[async_trait::async_trait]
impl Clock for TestClock {
    fn now_utc(&self) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(self.0.load(Ordering::SeqCst)).unwrap()
    }
    fn instant(&self) -> tokio::time::Instant {
        tokio::time::Instant::now()
    }
    async fn sleep(&self, _: Duration) {}
}

fn clock(at: i64) -> Arc<TestClock> {
    Arc::new(TestClock(AtomicI64::new(at)))
}

fn scraper_with(
    config: Config,
    clock: Arc<TestClock>,
    store: Store,
    max_entries: usize,
) -> Scraper {
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let cache = Arc::new(StoredSourceCache::new(store, max_entries, max_entries));
    Scraper::new(Arc::new(config), fetcher, robots, None)
        .with_clock(clock)
        .with_source_cache(cache.clone())
        .with_change_history(cache)
}

fn request(body: serde_json::Value) -> ScrapeRequest {
    fc_wire::parse_scrape_request(&body).unwrap()
}

fn config_with_ttl(port: u16, ttl_ms: u64) -> Config {
    let mut config = test_config(&[port]);
    config.storage.cache_ttl_default_ms = ttl_ms;
    config
}

const ALICE: &str = "alice";
const BOB: &str = "bob";

async fn scrape_as(
    scraper: &Scraper,
    principal: &str,
    body: serde_json::Value,
) -> fc_core::FcResult<fc_core::scrape::Document> {
    scraper
        .scrape_as(
            &request(body),
            &PrincipalId::new(principal),
            &CancellationToken::new(),
        )
        .await
}

#[tokio::test]
async fn second_scrape_hits_the_cache_and_expires_on_the_clock() {
    let s = server().await;
    let store = Store::in_memory().await.unwrap();
    let clock = clock(1000);
    let scraper = scraper_with(config_with_ttl(s.port(), 10_000), clock.clone(), store, 100);
    let url = s.url("/stable").to_string();
    // The retention TTL covers the request's freshness window (§"TTL from request or config
    // default"), so this test drives both to the same 10 seconds.
    let body = json!({"url": url, "maxAge": 10_000});

    let first = scrape_as(&scraper, ALICE, body.clone()).await.unwrap();
    assert_eq!(first.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/stable"), 1);

    let second = scrape_as(&scraper, ALICE, body.clone()).await.unwrap();
    assert_eq!(second.metadata.cache_state, Some("hit"));
    assert_eq!(
        second.metadata.provider.as_deref(),
        Some("ferrocrawl-cache")
    );
    assert!(second.metadata.cached_at.is_some());
    assert_ne!(
        second.metadata.scrape_id, first.metadata.scrape_id,
        "a hit is a new scrape with its own ID"
    );
    assert_eq!(s.hits("/stable"), 1, "the second scrape must not fetch");

    // TTL expiry is decided by the injected clock, not wall time.
    clock.0.store(1000 + 11, Ordering::SeqCst);
    let third = scrape_as(&scraper, ALICE, body.clone()).await.unwrap();
    assert_eq!(third.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/stable"), 2);
}

#[tokio::test]
async fn max_age_zero_bypasses_the_read_but_still_populates_the_cache() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/stable").to_string();
    for _ in 0..2 {
        let doc = scrape_as(&scraper, ALICE, json!({"url": url, "maxAge": 0}))
            .await
            .unwrap();
        assert_eq!(doc.metadata.cache_state, Some("miss"));
    }
    assert_eq!(s.hits("/stable"), 2, "maxAge 0 must always fetch");
    // The fresh results were still stored: a default request now hits.
    let doc = scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/stable"), 2);
}

#[tokio::test]
async fn min_age_is_a_cache_only_lookup() {
    let s = server().await;
    let clock = clock(1000);
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock.clone(),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/stable").to_string();
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(s.hits("/stable"), 1);

    // Any cached data satisfies `minAge: 1` (the clock moved, so the entry is 1 second old).
    clock.0.store(1001, Ordering::SeqCst);
    let doc = scrape_as(&scraper, ALICE, json!({"url": url, "minAge": 1}))
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/stable"), 1);

    // Data at least a day old: the entry is too fresh, so no cached data, and no fetch.
    let err = scrape_as(&scraper, ALICE, json!({"url": url, "minAge": 86_400_000}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NoCachedData);
    assert_eq!(s.hits("/stable"), 1, "a minAge miss must not fetch");

    // An unknown URL is the same 404.
    let err = scrape_as(
        &scraper,
        ALICE,
        json!({"url": s.url("/never-scraped").as_str(), "minAge": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NoCachedData);
}

#[tokio::test]
async fn lockdown_serves_only_the_cache() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/stable").to_string();
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    let doc = scrape_as(&scraper, ALICE, json!({"url": url, "lockdown": true}))
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/stable"), 1, "lockdown never fetches");

    // A miss is the documented 404, and the URL is never part of the error.
    let err = scrape_as(
        &scraper,
        ALICE,
        json!({"url": s.url("/never-scraped").as_str(), "lockdown": true}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::LockdownCacheMiss);
    assert!(!err.message.contains("never-scraped"));
    assert_eq!(s.hits("/never-scraped"), 0);
}

#[tokio::test]
async fn sensitive_zdr_and_opt_out_requests_never_touch_the_cache() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/stable").to_string();

    // Caller headers make the request sensitive: never written to or served from the cache.
    scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "headers": {"Cookie": "a=b"}}),
    )
    .await
    .unwrap();
    assert_eq!(s.hits("/stable"), 1);
    let doc = scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "headers": {"Cookie": "a=b"}}),
    )
    .await
    .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/stable"), 2, "sensitive requests are not cached");

    // Explicit opt-out: not stored, and not served from the cache either.
    scrape_as(&scraper, ALICE, json!({"url": url, "storeInCache": false}))
        .await
        .unwrap();
    assert_eq!(s.hits("/stable"), 3);
    scrape_as(&scraper, ALICE, json!({"url": url, "storeInCache": false}))
        .await
        .unwrap();
    assert_eq!(
        s.hits("/stable"),
        4,
        "an opt-out is not served from the cache"
    );

    // ZDR: no storage class may hold the content.
    scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "zeroDataRetention": true}),
    )
    .await
    .unwrap();
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(
        s.hits("/stable"),
        6,
        "the ZDR request stored nothing for the later default request"
    );

    // The default request now populates, so the sensitive variant still re-fetches.
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    let hits = s.hits("/stable");
    scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "headers": {"X-Session": "s"}}),
    )
    .await
    .unwrap();
    assert_eq!(s.hits("/stable"), hits + 1);
}

#[tokio::test]
async fn cache_entries_are_isolated_per_principal_and_shared_when_configured() {
    let s = server().await;
    let store = Store::in_memory().await.unwrap();
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        store.clone(),
        100,
    );
    let url = s.url("/stable").to_string();
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    let doc = scrape_as(&scraper, BOB, json!({"url": url})).await.unwrap();
    assert_eq!(doc.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/stable"), 2);

    // `storage.shared_cache` shares credential-free entries across principals.
    let mut config = config_with_ttl(s.port(), 600_000);
    config.storage.shared_cache = true;
    let shared = scraper_with(config, clock(1000), store, 100);
    scrape_as(&shared, ALICE, json!({"url": url}))
        .await
        .unwrap();
    let doc = scrape_as(&shared, BOB, json!({"url": url})).await.unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/stable"), 3);
}

#[tokio::test]
async fn a_cache_hit_re_applies_the_requested_redaction() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/page").to_string();
    // The fixture alternates content; pin the version with the email (call 1 → v1).
    let plain = scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    assert!(
        plain
            .markdown
            .as_deref()
            .unwrap()
            .contains("ops@example.com")
    );

    // §2.15.4: the redacted variant is a cache *hit* whose output is redacted.
    let redacted = scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "redactPII": {"mode": "fast", "replaceStyle": "mask"}}),
    )
    .await
    .unwrap();
    assert_eq!(redacted.metadata.cache_state, Some("hit"));
    let md = redacted.markdown.as_deref().unwrap();
    assert!(!md.contains("ops@example.com"), "{md}");
    assert!(md.contains("*"), "{md}");
    assert_eq!(s.hits("/page"), 1, "the redacted variant must not re-fetch");
}

#[tokio::test]
async fn different_source_affecting_options_miss_the_cache() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/stable").to_string();
    scrape_as(&scraper, ALICE, json!({"url": url}))
        .await
        .unwrap();
    let doc = scrape_as(
        &scraper,
        ALICE,
        json!({"url": url, "formats": ["markdown", "rawHtml"]}),
    )
    .await
    .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/stable"), 2, "the format set changed the source");
}

#[tokio::test]
async fn the_cache_is_bounded_per_principal() {
    let s = server().await;
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock(1000),
        Store::in_memory().await.unwrap(),
        1,
    );
    scrape_as(&scraper, ALICE, json!({"url": s.url("/stable").as_str()}))
        .await
        .unwrap();
    scrape_as(&scraper, ALICE, json!({"url": s.url("/page").as_str()}))
        .await
        .unwrap();
    let doc = scrape_as(&scraper, ALICE, json!({"url": s.url("/stable").as_str()}))
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("miss"));
    assert_eq!(
        s.hits("/stable"),
        2,
        "the older entry was evicted by the bound"
    );
}

#[tokio::test]
async fn change_tracking_reports_new_changed_same_and_removed() {
    let s = server().await;
    let clock = clock(1000);
    let scraper = scraper_with(
        config_with_ttl(s.port(), 600_000),
        clock.clone(),
        Store::in_memory().await.unwrap(),
        100,
    );
    let url = s.url("/page").to_string();
    let tracking = json!({
        "url": url,
        "formats": ["markdown", {"type": "changeTracking", "modes": ["git-diff"]}]
    });

    let first = scrape_as(&scraper, ALICE, tracking.clone()).await.unwrap();
    let ct = first.change_tracking.as_ref().unwrap();
    assert_eq!(ct.change_status, "new");
    assert_eq!(ct.previous_scrape_at, None);
    assert_eq!(ct.visibility, "visible");
    assert!(ct.diff.is_none());

    // The fixture alternates bodies, so the second scrape sees changed content, with a diff.
    clock.0.store(2000, Ordering::SeqCst);
    let second = scrape_as(&scraper, ALICE, tracking.clone()).await.unwrap();
    let ct = second.change_tracking.as_ref().unwrap();
    assert_eq!(ct.change_status, "changed");
    assert!(ct.previous_scrape_at.is_some());
    let diff = ct.diff.as_ref().unwrap().as_str().unwrap();
    assert!(diff.contains("-# v1") && diff.contains("+# v2"), "{diff}");

    // Third scrape: same content again → `same`, and no diff is produced.
    clock.0.store(3000, Ordering::SeqCst);
    let third = scrape_as(&scraper, ALICE, tracking.clone()).await.unwrap();
    let ct = third.change_tracking.as_ref().unwrap();
    assert_eq!(ct.change_status, "same");
    assert!(ct.diff.is_none());
    assert!(ct.previous_scrape_at.is_some());

    // History is per principal and per tag; the cache is bypassed for tracking requests.
    let bob = scrape_as(&scraper, BOB, tracking.clone()).await.unwrap();
    assert_eq!(bob.change_tracking.as_ref().unwrap().change_status, "new");
    let tagged = scrape_as(
        &scraper,
        ALICE,
        json!({
            "url": url,
            "formats": ["markdown",
                        {"type": "changeTracking", "modes": ["git-diff"], "tag": "pricing"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        tagged.change_tracking.as_ref().unwrap().change_status,
        "new"
    );
    assert_eq!(
        s.hits("/page"),
        5,
        "changeTracking requests bypass the cache"
    );

    // `removed` only on positive evidence: a URL that scraped successfully and now 404s.
    let flaky = s.url("/flaky").to_string();
    let flaky_tracking = json!({
        "url": flaky,
        "formats": ["markdown", "changeTracking"]
    });
    let ok = scrape_as(&scraper, ALICE, flaky_tracking.clone())
        .await
        .unwrap();
    assert_eq!(ok.change_tracking.as_ref().unwrap().change_status, "new");
    let gone = scrape_as(&scraper, ALICE, flaky_tracking.clone())
        .await
        .unwrap();
    assert_eq!(
        gone.change_tracking.as_ref().unwrap().change_status,
        "removed"
    );
}

#[tokio::test]
async fn change_tracking_needs_the_history_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let s = server().await;
    let config = config_with_ttl(s.port(), 600_000);
    {
        let scraper = scraper_with(
            config.clone(),
            clock(1000),
            Store::open_path(&path).await.unwrap(),
            100,
        );
        scrape_as(
            &scraper,
            ALICE,
            json!({"url": s.url("/stable").as_str(), "maxAge": 0}),
        )
        .await
        .unwrap();
    }
    // After a restart the cached source is still there and the history still compares.
    let scraper = scraper_with(
        config,
        clock(1000),
        Store::open_path(&path).await.unwrap(),
        100,
    );
    let doc = scrape_as(&scraper, ALICE, json!({"url": s.url("/stable").as_str()}))
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/stable"), 1);
}
