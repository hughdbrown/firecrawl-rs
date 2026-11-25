//! What a finished scrape leaves for interact (`PROMPT.md` §2.7): one case per scrape kind.
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::header;
use axum::response::Redirect;
use axum::routing::get;
use fc_browser::{FakeBackend, FakePage, Page, RetentionSink, ScrapeTrace};
use fc_core::PrincipalId;
use fc_core::scrape::ScrapeRequest;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::{ScrapeContext, Scraper, StoredSourceCache};
use fc_store::Store;
use fc_testkit::{FixtureServer, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const ARTICLE: &str = "<!doctype html><html><head><title>Static</title></head><body><main>\
<h1>Static article</h1><p>Served over plain HTTP, no script needed at all.</p></main></body></html>";

type Retained = (ScrapeTrace, Option<Box<dyn Page>>);

/// Keeps what it is given. The page of a browser scrape stays open here.
#[derive(Debug, Default)]
struct Kept(Mutex<Vec<Retained>>);

#[async_trait::async_trait]
impl RetentionSink for Kept {
    async fn retain(&self, trace: ScrapeTrace, page: Option<Box<dyn Page>>) {
        self.0.lock().unwrap().push((trace, page));
    }
}

impl Kept {
    fn traces(&self) -> Vec<(ScrapeTrace, bool)> {
        let kept = self.0.lock().unwrap();
        kept.iter()
            .map(|(trace, page)| (trace.clone(), page.is_some()))
            .collect()
    }
}

async fn server() -> FixtureServer {
    let article = || async {
        (
            [
                (header::CONTENT_TYPE, "text/html"),
                (header::SET_COOKIE, "sid=42; Path=/; HttpOnly"),
            ],
            ARTICLE,
        )
    };
    FixtureServer::start(
        Router::new()
            .route("/article", get(article))
            .route("/moved", get(|| async { Redirect::temporary("/article") })),
    )
    .await
}

async fn scraper(s: &FixtureServer, pages: Vec<FakePage>) -> (Scraper, Arc<Kept>) {
    let config = test_config(&[s.port()]);
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let kept = Arc::new(Kept::default());
    let cache = Arc::new(StoredSourceCache::new(
        Store::in_memory().await.unwrap(),
        16,
        16,
    ));
    let scraper = Scraper::new(Arc::new(config), fetcher, robots, None)
        .with_browser(Arc::new(FakeBackend::new(pages)))
        .with_source_cache(cache)
        .with_retention(kept.clone());
    (scraper, kept)
}

fn request(body: Value) -> ScrapeRequest {
    fc_wire::parse_scrape_request(&body).unwrap()
}

async fn scrape(scraper: &Scraper, retain: bool, body: Value) -> fc_core::scrape::Document {
    let context = ScrapeContext {
        retain,
        check_robots: false,
        ..ScrapeContext::direct(&test_config(&[]))
    };
    scraper
        .scrape_in(
            &request(body),
            &PrincipalId::new("alice"),
            &context,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_browser_scrape_leaves_its_open_page_and_how_it_was_opened() {
    let s = server().await;
    let page = FakePage::with_html(ARTICLE);
    let log = page.log.clone();
    let (scraper, kept) = scraper(&s, vec![page]).await;
    let doc = scrape(
        &scraper,
        true,
        json!({
            "url": s.url("/article").as_str(), "mobile": true, "headers": {"X-Token": "abc"},
            "location": {"country": "DE"}, "actions": [{"type": "click", "selector": "a"}]
        }),
    )
    .await;
    let traces = kept.traces();
    let (trace, has_page) = &traces[0];
    assert!(has_page, "the page is handed over open");
    assert!(!log.lock().unwrap().contains(&"close".to_string()));
    assert_eq!(Some(trace.scrape_id.to_string()), doc.metadata.scrape_id);
    assert_eq!(trace.principal.as_str(), "alice");
    assert_eq!(trace.url, doc.metadata.url);
    assert!(trace.spec.mobile && trace.spec.block_ads);
    assert_eq!(trace.spec.headers["X-Token"], "abc");
    assert_eq!(trace.spec.location.as_ref().unwrap().country, "DE");
    assert!(
        trace
            .spec
            .user_agent
            .as_deref()
            .unwrap()
            .ends_with(" Mobile")
    );
    assert!(trace.set_cookies.is_empty());
}

#[tokio::test]
async fn an_http_scrape_leaves_its_final_url_cookies_and_options() {
    let s = server().await;
    let (scraper, kept) = scraper(&s, Vec::new()).await;
    scrape(
        &scraper,
        true,
        json!({"url": s.url("/moved").as_str(), "headers": {"X-Token": "abc"}, "maxAge": 0}),
    )
    .await;
    let traces = kept.traces();
    let (trace, has_page) = &traces[0];
    assert!(!has_page);
    assert_eq!(trace.url, s.url("/article").as_str(), "the redirect target");
    assert_eq!(trace.set_cookies, ["sid=42; Path=/; HttpOnly"]);
    assert_eq!(trace.spec.headers["X-Token"], "abc");
}

#[tokio::test]
async fn a_cache_hit_leaves_only_the_entry_s_url_and_the_request_s_options() {
    let s = server().await;
    let (scraper, kept) = scraper(&s, Vec::new()).await;
    let body = json!({"url": s.url("/article").as_str(), "mobile": true});
    scrape(&scraper, false, body.clone()).await;
    assert!(kept.traces().is_empty(), "nothing is kept unless asked for");
    let doc = scrape(&scraper, true, body).await;
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    assert_eq!(s.hits("/article"), 1);
    let traces = kept.traces();
    let (trace, has_page) = &traces[0];
    assert!(!has_page);
    assert_eq!(trace.url, s.url("/article").as_str());
    assert!(
        trace.set_cookies.is_empty(),
        "a cached entry has no cookies"
    );
    assert!(trace.spec.mobile);
}

#[tokio::test]
async fn a_zdr_scrape_leaves_nothing_and_its_page_is_closed() {
    let s = server().await;
    let page = FakePage::with_html(ARTICLE);
    let log = page.log.clone();
    let (scraper, kept) = scraper(&s, vec![page]).await;
    for extra in [json!({}), json!({"waitFor": 10})] {
        let mut body = json!({"url": s.url("/article").as_str(), "zeroDataRetention": true});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        scrape(&scraper, true, body).await;
    }
    assert!(kept.traces().is_empty());
    assert_eq!(
        log.lock().unwrap().last().map(String::as_str),
        Some("close")
    );
}

#[tokio::test]
async fn a_page_nobody_takes_is_closed() {
    let s = server().await;
    let page = FakePage::with_html(ARTICLE);
    let log = page.log.clone();
    let (scraper, kept) = scraper(&s, vec![page]).await;
    scrape(
        &scraper,
        false,
        json!({"url": s.url("/article").as_str(), "waitFor": 10}),
    )
    .await;
    assert!(kept.traces().is_empty());
    assert_eq!(
        log.lock().unwrap().last().map(String::as_str),
        Some("close")
    );
}

/// A model can be slow or fail; the page does not wait for it.
#[tokio::test]
async fn a_page_is_handed_over_before_a_model_is_asked() {
    let s = server().await;
    let (scraper, kept) = scraper(&s, vec![FakePage::with_html(ARTICLE)]).await;
    let config = test_config(&[]);
    let llm = fc_llm::testing::ScriptedLlm::new().fail(fc_llm::LlmError::Config("broken".into()));
    let scraper = scraper.with_llm(fc_llm::LlmRuntime::with_client(
        &config,
        fc_llm::ZdrApprovals::default(),
        Arc::new(llm),
    ));
    let context = ScrapeContext {
        retain: true,
        check_robots: false,
        ..ScrapeContext::direct(&config)
    };
    let failed = scraper
        .scrape_in(
            &request(json!({"url": s.url("/article").as_str(), "waitFor": 10,
                            "formats": ["summary"]})),
            &PrincipalId::new("alice"),
            &context,
            &CancellationToken::new(),
        )
        .await;
    assert!(failed.is_err());
    assert!(kept.traces()[0].1);
}
