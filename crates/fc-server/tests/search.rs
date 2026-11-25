//! `/v2/search`, search feedback and map supplementation over the router (PROMPT.md M10). The
//! search provider is a mock SearXNG; result pages are a local fixture site.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Html;
use axum::routing::get;
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::search::{SearchHit, SpecializedIndex, SpecializedSearch};
use fc_core::{FcResult, JobId, PrincipalId, SystemClock};
use fc_net::{RobotsCache, StaticLookup, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_search::SearchEngine;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn page(title: &str, text: &str) -> Html<String> {
    Html(format!(
        "<html><head><title>{title}</title></head><body><nav>Menu</nav><main><h1>{title}</h1>\
         <p>Introduction to the subject.</p><p>{text}</p></main></body></html>"
    ))
}

async fn site() -> FixtureServer {
    FixtureServer::start(
        Router::new()
            .route(
                "/robots.txt",
                get(|| async { "User-agent: *\nDisallow: /private\n" }),
            )
            .route(
                "/a",
                get(|| async { page("Page A", "Ferrets enjoy tunnels made of cardboard.") }),
            )
            .route("/b", get(|| async { page("Page B", "Nothing relevant.") }))
            .route("/private", get(|| async { page("Private", "Hidden.") })),
    )
    .await
}

struct App {
    router: Router,
    state: AppState,
}

impl App {
    async fn build(config: Config, keys: &[(&str, &str)], store: Store) -> Self {
        Self::resolved(config, keys, store, Arc::new(SystemLookup)).await
    }

    async fn resolved(
        mut config: Config,
        keys: &[(&str, &str)],
        store: Store,
        lookup: Arc<dyn fc_net::DnsLookup>,
    ) -> Self {
        config.server.api_keys = keys
            .iter()
            .map(|(principal, raw)| ApiKeyConfig {
                principal: (*principal).into(),
                key_sha256: sha256_hex(raw),
            })
            .collect();
        let fetcher = TargetFetcher::new(&config, lookup).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let config = Arc::new(config);
        let engine = SearchEngine::from_config(&config, &fetcher, Arc::new(SystemClock)).unwrap();
        let scraper = Scraper::new(config.clone(), fetcher, robots, None);
        let state =
            AppState::new(config, scraper, store, Arc::new(SystemClock)).with_search(engine);
        Self {
            router: router(state.clone()),
            state,
        }
    }

    async fn new(config: Config) -> Self {
        Self::build(config, &[], Store::in_memory().await.unwrap()).await
    }

    async fn send(
        &self,
        verb: &str,
        path: &str,
        key: Option<&str>,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(verb).uri(path);
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn search(&self, body: Value) -> (StatusCode, Value) {
        self.send("POST", "/v2/search", None, Some(&body)).await
    }

    /// A search that must succeed and conform.
    async fn found(&self, body: Value) -> Value {
        let (status, response) = self.search(body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_conforms("POST", "/search", 200, &response);
        response
    }

    async fn feedback(&self, id: &str, key: Option<&str>, body: &Value) -> (StatusCode, Value) {
        let path = format!("/v2/search/{id}/feedback");
        let (status, response) = self.send("POST", &path, key, Some(body)).await;
        assert_conforms(
            "POST",
            "/search/{jobId}/feedback",
            status.as_u16(),
            &response,
        );
        (status, response)
    }
}

fn result(url: &str) -> Value {
    json!({"url": url, "title": format!("Title of {url}"), "content": "Provider snippet."})
}

fn results(urls: &[&str]) -> Value {
    json!({"results": urls.iter().map(|u| result(u)).collect::<Vec<_>>()})
}

async fn provider(body: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    server
}

fn config(provider: &MockServer, ports: &[u16]) -> Config {
    let mut config = test_config(ports);
    config.search.provider = "searxng".into();
    config.search.searxng_url = provider.uri();
    config.search.max_pages = 1;
    config.search.map_supplement = true;
    config
}

async fn asked(provider: &MockServer) -> Vec<Vec<(String, String)>> {
    provider
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            r.url
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .collect()
}

fn value<'a>(request: &'a [(String, String)], name: &str) -> &'a str {
    request
        .iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../fixtures/upstream/searxng/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

// ---- results ----

#[tokio::test]
async fn a_web_search_returns_ranked_results_in_the_documented_shape() {
    let sx = provider(fixture("general")).await;
    let app = App::new(config(&sx, &[])).await;
    let body = app
        .found(json!({"query": "rust programming language"}))
        .await;
    assert_eq!(
        body.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["success", "data", "id", "creditsUsed"]
    );
    assert!(body["id"].as_str().unwrap().parse::<JobId>().is_ok());
    assert_eq!(body["creditsUsed"], 2);
    assert_eq!(
        body["data"].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["web"],
        "only the requested groups are present"
    );
    let web = body["data"]["web"].as_array().unwrap();
    assert_eq!(web.len(), 5);
    assert_eq!(
        web[0].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["url", "title", "description", "position"]
    );
    assert_eq!(
        web[0]["url"],
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(web[4]["position"], 5);
    let request = &asked(&sx).await[0];
    assert_eq!(value(request, "q"), "rust programming language");
    assert_eq!(value(request, "language"), "en-US");
    assert_eq!(value(request, "safesearch"), "0");
}

#[tokio::test]
async fn sources_are_searched_separately_with_a_limit_each() {
    let sx = MockServer::start().await;
    for (category, name) in [
        ("general", "general"),
        ("news", "news"),
        ("images", "images"),
    ] {
        Mock::given(query_param("categories", category))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(name)))
            .mount(&sx)
            .await;
    }
    let app = App::new(config(&sx, &[])).await;
    let body = app
        .found(json!({"query": "rust", "limit": 2, "sources": ["web", {"type": "news"}, "images"]}))
        .await;
    for group in ["web", "news", "images"] {
        assert_eq!(body["data"][group].as_array().unwrap().len(), 2, "{group}");
    }
    assert_eq!(body["creditsUsed"], 2);
    let news = &body["data"]["news"][0];
    assert_eq!(
        news.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["url", "title", "snippet", "date", "position"]
    );
    assert_eq!(news["date"], "6 days ago");
    let image = &body["data"]["images"][0];
    assert_eq!(
        image.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "url",
            "title",
            "imageUrl",
            "imageWidth",
            "imageHeight",
            "position"
        ]
    );
    assert_eq!(
        (&image["imageWidth"], &image["imageHeight"]),
        (&json!(2048), &json!(1152))
    );

    let all = app
        .found(json!({"query": "rust", "sources": ["news"]}))
        .await;
    assert!(all["data"].get("web").is_none());
    assert_eq!(all["data"]["news"][3]["date"], "2026-01-20T18:53:18Z");
}

#[tokio::test]
async fn a_failing_source_is_a_warning_and_only_total_failure_is_an_error() {
    let sx = MockServer::start().await;
    Mock::given(query_param("categories", "general"))
        .respond_with(ResponseTemplate::new(200).set_body_json(results(&["https://a.com/"])))
        .mount(&sx)
        .await;
    Mock::given(query_param("categories", "news"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&sx)
        .await;
    let app = App::new(config(&sx, &[])).await;
    let body = app
        .found(json!({"query": "q", "sources": ["web", "news"]}))
        .await;
    assert_eq!(body["data"]["web"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"]["news"], json!([]));
    assert!(
        body["warning"]
            .as_str()
            .unwrap()
            .contains("news search failed")
    );
    let (status, body) = app.search(json!({"query": "q", "sources": ["news"]})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "SERVICE_UNAVAILABLE");
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn without_a_provider_search_says_what_to_do() {
    let app = App::new(test_config(&[])).await;
    let (status, body) = app.search(json!({"query": "q"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "SERVICE_UNAVAILABLE");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("searxng-up") && error.contains("doctor"),
        "{error}"
    );
}

#[tokio::test]
async fn query_options_reach_the_provider_per_source() {
    let sx = provider(results(&["https://a.com/"])).await;
    let app = App::new(config(&sx, &[])).await;
    let body = app
        .found(json!({
            "query": "coffee", "country": "DE", "safe": true, "location": "Berlin,Germany",
            "tbs": "qdr:w", "includeDomains": ["a.com"],
        }))
        .await;
    assert!(body["warning"].as_str().unwrap().contains("location"));
    let first = asked(&sx).await.remove(0);
    assert_eq!(value(&first, "q"), "coffee Berlin Germany site:a.com");
    assert_eq!(value(&first, "language"), "de-DE");
    assert_eq!(value(&first, "safesearch"), "2");
    assert_eq!(value(&first, "time_range"), "week");

    // A source's own options win over the request's.
    app.found(json!({
        "query": "coffee", "tbs": "qdr:w", "location": "Berlin",
        "sources": [{"type": "web", "tbs": "qdr:d", "location": "Paris"}],
        "excludeDomains": ["b.com"],
    }))
    .await;
    let second = asked(&sx).await.remove(1);
    assert_eq!(value(&second, "q"), "coffee Paris -site:b.com");
    assert_eq!(value(&second, "time_range"), "day");

    // tbs is a web option.
    let body = app
        .found(json!({"query": "coffee", "tbs": "qdr:w", "sources": ["news"]}))
        .await;
    assert!(body["warning"].as_str().unwrap().contains("tbs"));
    assert_eq!(value(&asked(&sx).await[2], "time_range"), "");
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_any_provider_is_asked() {
    let sx = provider(results(&["https://a.com/"])).await;
    let app = App::new(config(&sx, &[])).await;
    for (body, status, code) in [
        (json!({}), 400, "BAD_REQUEST"),
        (json!({"query": "q", "limit": 101}), 400, "BAD_REQUEST"),
        (json!({"query": "q", "tbs": "qdr:x"}), 400, "BAD_REQUEST"),
        (
            json!({"query": "q", "tbs": "nope", "sources": ["news"]}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "sources": [{"type": "web", "tbs": "cdr:1"}]}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "includeDomains": ["https://a.com/x"]}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "excludeDomains": ["a.com) OR (site:b.com"]}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "includeDomains": ["a.com"], "excludeDomains": ["b.com"]}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "categories": ["github"]}),
            400,
            "CATEGORY_REMOVED",
        ),
        (
            json!({"query": "q", "scrapeOptions": {"formats": ["changeTracking", "markdown"]}}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "scrapeOptions": {"formats": ["nope"]}}),
            400,
            "BAD_REQUEST",
        ),
        (
            json!({"query": "q", "sources": ["alexandria"]}),
            501,
            "FEATURE_NOT_IMPLEMENTED",
        ),
        (
            json!({"query": "q", "domainTools": true}),
            501,
            "FEATURE_NOT_IMPLEMENTED",
        ),
        (
            json!({"query": "q", "toolDetail": "full"}),
            501,
            "FEATURE_NOT_IMPLEMENTED",
        ),
        (
            json!({"query": "q", "threatProtection": {"mode": "normal"}}),
            501,
            "FEATURE_NOT_IMPLEMENTED",
        ),
        (
            json!({"query": "q", "enterprise": ["zdr"]}),
            403,
            "FORBIDDEN",
        ),
        (
            json!({"query": "q", "enterprise": ["anon"]}),
            403,
            "FORBIDDEN",
        ),
        (
            json!({"query": "q", "categories": ["developer"]}),
            503,
            "SERVICE_UNAVAILABLE",
        ),
    ] {
        let (got, response) = app.search(body.clone()).await;
        assert_eq!(got.as_u16(), status, "{body}: {response}");
        assert_eq!(response["code"], code, "{body}");
        assert_eq!(response["success"], false);
    }
    assert!(asked(&sx).await.is_empty());
}

#[tokio::test]
async fn ignore_invalid_urls_drops_what_other_endpoints_reject() {
    let sx = provider(results(&[
        "http://169.254.169.254/latest",
        "https://user:pw@a.com/",
        "https://a.com:2222/",
        "https://a.com/1",
        "https://a.com/2",
    ]))
    .await;
    let app = App::new(config(&sx, &[])).await;
    let urls = |body: &Value| -> Vec<String> {
        let web = body["data"]["web"].as_array().unwrap();
        web.iter()
            .map(|r| r["url"].as_str().unwrap().to_string())
            .collect()
    };
    let all = app.found(json!({"query": "q"})).await;
    assert_eq!(urls(&all).len(), 5);
    let valid = app
        .found(json!({"query": "q", "limit": 2, "ignoreInvalidURLs": true}))
        .await;
    assert!(
        urls(&valid).len() <= 2 && urls(&valid).iter().all(|u| u.starts_with("https://a.com/")),
        "{valid}"
    );
    let valid = app
        .found(json!({"query": "q", "ignoreInvalidURLs": true}))
        .await;
    assert_eq!(urls(&valid), ["https://a.com/1", "https://a.com/2"]);
}

#[tokio::test]
async fn web_categories_filter_and_label_results() {
    let sx = provider(results(&[
        "https://arxiv.org/abs/1",
        "https://example.com/paper.pdf",
        "https://example.com/page",
    ]))
    .await;
    let app = App::new(config(&sx, &[])).await;
    let labels = |body: &Value| -> Vec<(String, String)> {
        let web = body["data"]["web"].as_array().unwrap();
        web.iter()
            .map(|r| {
                (
                    r["url"].as_str().unwrap().to_string(),
                    r["category"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let arxiv = (
        "https://arxiv.org/abs/1".to_string(),
        "research".to_string(),
    );
    let pdf = (
        "https://example.com/paper.pdf".to_string(),
        "pdf".to_string(),
    );
    let body = app
        .found(json!({"query": "q", "categories": ["research"]}))
        .await;
    assert_eq!(labels(&body), std::slice::from_ref(&arxiv));
    let body = app
        .found(json!({"query": "q", "categories": [{"type": "pdf"}]}))
        .await;
    assert_eq!(labels(&body), std::slice::from_ref(&pdf));
    let body = app
        .found(json!({"query": "q", "categories": ["research", "pdf"]}))
        .await;
    let mut both = labels(&body);
    both.sort();
    assert_eq!(both, [arxiv, pdf]);
    let body = app
        .found(json!({"query": "q", "categories": ["pdf"], "sources": ["news"]}))
        .await;
    assert!(body["warning"].as_str().unwrap().contains("categories"));
}

// ---- specialized categories ----

type IndexCall = (SpecializedIndex, String, usize, PrincipalId, bool);

#[derive(Debug, Default)]
struct FakeIndex {
    asked: Mutex<Vec<IndexCall>>,
}

#[async_trait::async_trait]
impl SpecializedSearch for FakeIndex {
    async fn search(
        &self,
        index: SpecializedIndex,
        query: &str,
        limit: usize,
        principal: &PrincipalId,
        zero_data_retention: bool,
        _cancel: &CancellationToken,
    ) -> FcResult<Vec<SearchHit>> {
        self.asked.lock().unwrap().push((
            index,
            query.to_string(),
            limit,
            principal.clone(),
            zero_data_retention,
        ));
        Ok(["https://github.com/a/b/issues/1", "https://docs.rs/tokio"]
            .iter()
            .map(|u| SearchHit {
                url: (*u).into(),
                title: "T".into(),
                snippet: "S".into(),
                ..SearchHit::default()
            })
            .collect())
    }
}

#[tokio::test]
async fn developer_and_gov_come_from_the_specialized_index() {
    let sx = provider(results(&["https://a.com/"])).await;
    let app = App::new(config(&sx, &[])).await;
    let index = Arc::new(FakeIndex::default());
    let state = app.state.clone().with_specialized_search(index.clone());
    let app = App {
        router: router(state.clone()),
        state,
    };
    let body = app
        .found(
            json!({"query": "retries", "limit": 5, "categories": ["developer"],
                      "includeDomains": ["docs.rs"], "tbs": "qdr:d", "safe": true}),
        )
        .await;
    let web = body["data"]["web"].as_array().unwrap();
    assert_eq!(web.len(), 1);
    assert_eq!(web[0]["url"], "https://docs.rs/tokio");
    assert_eq!(web[0]["category"], "developer");
    assert_eq!(body["creditsUsed"], 2);
    let warning = body["warning"].as_str().unwrap();
    assert!(
        warning.contains("tbs") && warning.contains("safe"),
        "{warning}"
    );

    let body = app
        .found(json!({"query": "labeling", "categories": [{"type": "gov"}]}))
        .await;
    assert_eq!(body["data"]["web"][0]["category"], "gov");
    assert_eq!(body["creditsUsed"], 0, "gov adds no search credits");
    let asked_index = index.asked.lock().unwrap().clone();
    assert_eq!(
        asked_index,
        [
            (
                SpecializedIndex::Developer,
                "retries".to_string(),
                5,
                PrincipalId::local(),
                false
            ),
            (
                SpecializedIndex::Gov,
                "labeling".to_string(),
                10,
                PrincipalId::local(),
                false
            ),
        ]
    );
    assert!(
        asked(&sx).await.is_empty(),
        "the web provider is not involved"
    );
}

// ---- scraping ----

#[tokio::test]
async fn results_are_scraped_on_request_and_failures_stay_with_their_result() {
    let site = site().await;
    let (a, private, closed) = (
        site.url("/a").to_string(),
        site.url("/private").to_string(),
        "http://127.0.0.1:1/closed".to_string(),
    );
    let sx = provider(results(&[&a, &private, &closed])).await;
    let app = App::new(config(&sx, &[site.port()])).await;

    for body in [
        json!({"query": "q"}),
        json!({"query": "q", "scrapeOptions": {}}),
        json!({"query": "q", "scrapeOptions": {"formats": []}}),
    ] {
        let plain = app.found(body).await;
        assert!(plain["data"]["web"][0].get("metadata").is_none());
    }
    assert_eq!(site.hits("/a"), 0, "nothing is scraped unless asked for");

    let body = app
        .found(json!({"query": "q", "highlights": false,
                      "scrapeOptions": {"formats": ["markdown", "links", "html", "rawHtml"]}}))
        .await;
    let web = body["data"]["web"].as_array().unwrap();
    assert_eq!(web.len(), 3);
    assert_eq!(
        web[0]["title"],
        format!("Title of {a}"),
        "the result's own title stays"
    );
    assert_eq!(web[0]["description"], "Provider snippet.");
    assert!(
        web[0]["markdown"]
            .as_str()
            .unwrap()
            .contains("Ferrets enjoy")
    );
    assert!(!web[0]["markdown"].as_str().unwrap().contains("Menu"));
    assert!(web[0]["rawHtml"].as_str().unwrap().contains("<nav>"));
    assert!(web[0]["html"].is_string() && web[0]["links"].is_array());
    assert_eq!(web[0]["metadata"]["statusCode"], 200);
    assert_eq!(web[0]["metadata"]["sourceURL"], a);
    assert_eq!(web[0]["metadata"]["error"], Value::Null);
    for (i, code) in [(1, "ROBOTS_BLOCKED"), (2, "URL_BLOCKED")] {
        assert!(web[i].get("markdown").is_none());
        let error = web[i]["metadata"]["error"].as_str().unwrap();
        assert!(error.starts_with(code), "{error}");
        assert!(web[i]["url"].is_string() && web[i]["title"].is_string());
    }
    assert!(body["warning"].as_str().unwrap().starts_with("2 results"));
    assert_eq!(body["creditsUsed"], 3, "2 for the search, 1 for the page");

    // A scraped result is a scrape job like any other.
    let id = web[0]["metadata"]["scrapeId"].as_str().unwrap();
    let (status, job) = app
        .send("GET", &format!("/v2/scrape/{id}"), None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(job["data"]["markdown"], web[0]["markdown"]);
}

fn document(name: &str) -> Vec<u8> {
    let path = format!("{}/../../fixtures/docs/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(path).unwrap()
}

#[tokio::test]
async fn document_results_are_parsed_as_the_parsers_option_says() {
    let file = |kind: &'static str, name: &'static str| {
        get(move || async move { ([("content-type", kind)], document(name)) })
    };
    let site = FixtureServer::start(
        Router::new()
            .route("/report.pdf", file("application/pdf", "report.pdf"))
            .route("/text.png", file("image/png", "text.png")),
    )
    .await;
    let (pdf, png) = (
        site.url("/report.pdf").to_string(),
        site.url("/text.png").to_string(),
    );
    let sx = provider(results(&[&pdf, &png])).await;
    let mut config = config(&sx, &[site.port()]);
    // No OCR engine: an image result must say so, never come back empty.
    config.ocr.model_dir = "/nonexistent/ocr-models".into();
    let app = App::new(config).await;
    let search = |parsers: Value| {
        app.found(json!({"query": "q", "highlights": false, "scrapeOptions": {
            "formats": ["markdown"], "parsers": parsers, "maxAge": 0}}))
    };

    let body = search(json!([{"type": "pdf", "maxPages": 1, "pages": true}, "image"])).await;
    let web = body["data"]["web"].as_array().unwrap();
    let markdown = web[0]["markdown"].as_str().unwrap();
    assert!(
        markdown.contains("Revenue grew by 12 percent"),
        "{markdown}"
    );
    assert_eq!(web[0]["metadata"]["numPages"], 1, "{}", web[0]);
    assert_eq!(web[0]["pages"].as_array().unwrap().len(), 1);
    let error = web[1]["metadata"]["error"].as_str().unwrap();
    assert!(error.starts_with("SERVICE_UNAVAILABLE"), "{error}");
    assert!(web[1].get("markdown").is_none());

    // The same request with the parsers turned off: the PDF comes back as the file itself and
    // the image is refused, each exactly as a direct scrape answers.
    let body = search(json!([])).await;
    let web = body["data"]["web"].as_array().unwrap();
    assert!(web[0].get("markdown").is_none(), "{}", web[0]);
    assert!(web[0]["rawBase64"].as_str().unwrap().starts_with("JVBERi"));
    let error = web[1]["metadata"]["error"].as_str().unwrap();
    assert!(error.starts_with("UNSUPPORTED_SITE"), "{error}");
}

#[tokio::test]
async fn news_results_are_scraped_and_images_are_not() {
    let site = site().await;
    let a = site.url("/a").to_string();
    let sx = provider(json!({"results": [
        {"url": a, "title": "t", "content": "c", "img_src": "https://a.com/i.jpg"}]}))
    .await;
    let app = App::new(config(&sx, &[site.port()])).await;
    let body = app
        .found(json!({"query": "q", "sources": ["news", "images"],
                      "scrapeOptions": {"formats": ["markdown"]}}))
        .await;
    assert!(body["data"]["news"][0]["markdown"].is_string());
    assert!(body["data"]["images"][0].get("markdown").is_none());
    assert_eq!(site.hits("/a"), 1);
}

#[tokio::test]
async fn concurrent_scrapes_are_bounded() {
    let (active, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let counters = (active.clone(), peak.clone());
    let site = FixtureServer::start(Router::new().route(
        "/p/{n}",
        get(move || {
            let (active, peak) = counters.clone();
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                page("P", "text")
            }
        }),
    ))
    .await;
    let urls: Vec<String> = (0..9)
        .map(|n| site.url(&format!("/p/{n}")).into())
        .collect();
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let sx = provider(results(&refs)).await;
    let mut config = config(&sx, &[site.port()]);
    config.search.scrape_concurrency = 3;
    config.fetch.per_host_concurrency = 100;
    let app = App::new(config).await;
    let body = app
        .found(json!({"query": "q", "scrapeOptions": {"formats": ["markdown"]}}))
        .await;
    let web = body["data"]["web"].as_array().unwrap();
    assert!(web.iter().all(|r| r["markdown"].is_string()));
    let order: Vec<&str> = web.iter().map(|r| r["url"].as_str().unwrap()).collect();
    assert_eq!(order, refs, "results keep their rank");
    assert_eq!(peak.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn the_timeout_fails_a_slow_search_but_not_a_slow_page() {
    let sx = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(results(&["https://a.com/"]))
                .set_delay(Duration::from_secs(20)),
        )
        .mount(&sx)
        .await;
    let app = App::new(config(&sx, &[])).await;
    let started = Instant::now();
    let (status, body) = app.search(json!({"query": "q", "timeout": 200})).await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert_conforms("POST", "/search", 408, &body);
    assert!(started.elapsed() < Duration::from_secs(5));

    let site = FixtureServer::start(
        Router::new()
            .route("/fast", get(|| async { page("Fast", "text") }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    page("Slow", "text")
                }),
            ),
    )
    .await;
    let (fast, slow) = (site.url("/fast").to_string(), site.url("/slow").to_string());
    let sx = provider(results(&[&fast, &slow])).await;
    let app = App::new(config(&sx, &[site.port()])).await;
    let started = Instant::now();
    let body = app
        .found(json!({"query": "q", "timeout": 1500, "scrapeOptions": {"formats": ["markdown"]}}))
        .await;
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(body["data"]["web"][0]["markdown"].is_string());
    let error = body["data"]["web"][1]["metadata"]["error"]
        .as_str()
        .unwrap();
    assert!(error.starts_with("SCRAPE_TIMEOUT"), "{error}");
}

// ---- scrapeOptions reach the pipeline whole ----

/// The fields of a scraped result that describe the page, without IDs and times.
fn page_fields(value: &Value) -> serde_json::Map<String, Value> {
    let mut fields = value.as_object().unwrap().clone();
    fields.retain(|k, _| {
        !matches!(
            k.as_str(),
            "url" | "title" | "description" | "position" | "category"
        )
    });
    let metadata = fields["metadata"].as_object_mut().unwrap();
    for volatile in ["scrapeId", "cacheState", "cachedAt", "provider"] {
        metadata.remove(volatile);
    }
    fields
}

#[tokio::test]
async fn scrape_options_pass_through_to_every_result() {
    let site = FixtureServer::start(Router::new().route(
        "/p",
        get(|| async {
            Html(
                "<html><head><title>P</title></head><body><nav>Menu</nav><main><h1>P</h1>\
                 <p>Ferrets enjoy tunnels. Mail jane@example.com or call +1 415 555 2671.</p>\
                 <p>Card 4111 1111 1111 1111.</p><img src=\"/i.png\"><a href=\"/n\" class=\"x\">N</a>\
                 </main></body></html>",
            )
        }),
    ))
    .await;
    let p = site.url("/p").to_string();
    let sx = provider(results(&[&p])).await;
    let app = App::new(config(&sx, &[site.port()])).await;
    let redact = |style: &str, entities: Value| json!({"mode": "fast", "replaceStyle": style, "entities": entities});
    for options in [
        json!({"formats": ["markdown", "html", "rawHtml", "rawBase64", "links", "images",
            {"type": "attributes", "selectors": [{"selector": "a", "attribute": "class"}]},
            {"type": "highlights", "query": "ferrets"}]}),
        json!({"formats": ["markdown"], "onlyMainContent": false, "excludeTags": ["h1"]}),
        json!({"formats": ["markdown"], "redactPII": redact("tag", json!(["EMAIL", "PHONE"]))}),
        json!({"formats": ["markdown"], "redactPII": redact("mask", json!(["FINANCIAL", "SECRET"]))}),
        json!({"formats": ["markdown"], "redactPII": redact("remove", json!(["EMAIL", "FINANCIAL"]))}),
        json!({"formats": ["markdown"], "proxy": "basic", "maxAge": 0}),
        json!({"formats": ["markdown"], "proxy": "enhanced", "maxAge": 0}),
        json!({"formats": ["markdown"], "proxy": "auto", "maxAge": 0}),
    ] {
        let mut direct = options.clone();
        direct["url"] = json!(p);
        let (status, scraped) = app.send("POST", "/v2/scrape", None, Some(&direct)).await;
        assert_eq!(status, StatusCode::OK, "{options}: {scraped}");
        let body = app
            .found(json!({"query": "q", "highlights": false, "scrapeOptions": options}))
            .await;
        assert_eq!(
            page_fields(&body["data"]["web"][0]),
            page_fields(&scraped["data"]),
            "{options}"
        );
    }
    // Redaction reaches highlights too, and a cached page is not shown unredacted.
    let body = app
        .found(
            json!({"query": "jane", "scrapeOptions": {"formats": ["markdown"],
            "redactPII": redact("remove", json!(["EMAIL"]))}}),
        )
        .await;
    assert!(!body.to_string().contains("jane@example.com"), "{body}");
    // An option a direct scrape refuses fails the whole request, before anything runs.
    let before = asked(&sx).await.len();
    for options in [
        json!({"formats": ["markdown"], "redactPII": {"mode": "accurate"}}),
        json!({"formats": ["markdown"], "checkPromptInjection": true}),
    ] {
        let (status, _) = app
            .search(json!({"query": "q", "scrapeOptions": options}))
            .await;
        assert!(!status.is_success(), "{options}");
    }
    assert_eq!(asked(&sx).await.len(), before);
}

#[tokio::test]
async fn browser_options_pass_through_to_every_result() {
    use fc_browser::{FakeBackend, FakePage};
    let site = site().await;
    let a = site.url("/a").to_string();
    let sx = provider(results(&[&a])).await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&sx, &[site.port()]);
    config.storage.blob_dir = dir.path().to_string_lossy().into_owned();
    let app = App::new(config.clone()).await;
    let page = FakePage::with_html(
        "<html><head><title>T</title></head><body><main><h1>T</h1><p>Rendered text.</p></main></body></html>",
    );
    let log = page.log.clone();
    let scraper = app
        .state
        .scraper
        .clone()
        .with_browser(Arc::new(FakeBackend::new(vec![page])));
    let state = AppState::new(
        Arc::new(config),
        scraper,
        app.state.store.clone(),
        Arc::new(SystemClock),
    )
    .with_search(app.state.search.engine().clone());
    let app = App {
        router: router(state.clone()),
        state,
    };
    let body = app
        .found(json!({"query": "q", "scrapeOptions": {
        "formats": ["markdown", "screenshot", "branding"],
        "actions": [
            {"type": "wait", "milliseconds": 1},
            {"type": "click", "selector": "a"},
            {"type": "write", "text": "hi"},
            {"type": "press", "key": "Enter"},
            {"type": "scroll", "direction": "down"},
            {"type": "scroll", "direction": "up"},
            {"type": "screenshot"},
            {"type": "scrape"},
            {"type": "executeJavascript", "script": "1"},
            {"type": "pdf", "format": "A4"},
        ]}}))
        .await;
    let result = &body["data"]["web"][0];
    assert!(
        result["markdown"]
            .as_str()
            .unwrap()
            .contains("Rendered text")
    );
    assert!(
        result["screenshot"]
            .as_str()
            .unwrap()
            .contains("/v2/files/")
    );
    assert!(result["branding"].is_object());
    let actions = &result["actions"];
    assert_eq!(actions["screenshots"].as_array().unwrap().len(), 1);
    assert_eq!(actions["scrapes"].as_array().unwrap().len(), 1);
    assert_eq!(actions["pdfs"].as_array().unwrap().len(), 1);
    let log = log.lock().unwrap().join(" ");
    for step in ["click:a", "write", "press", "scroll", "pdf"] {
        assert!(log.contains(step), "{step}: {log}");
    }
    assert_eq!(site.hits("/a"), 0);
}

// ---- highlights ----

#[tokio::test]
async fn highlights_come_from_pages_at_hand_and_never_cause_a_fetch() {
    let site = site().await;
    let a = site.url("/a").to_string();
    let sx = provider(results(&[&a])).await;
    let keys = [("alice", "fc-alice"), ("bob", "fc-bob")];
    let app = App::build(
        config(&sx, &[site.port()]),
        &keys,
        Store::in_memory().await.unwrap(),
    )
    .await;
    let search = async |key: &str, body: Value| {
        let (status, body) = app.send("POST", "/v2/search", Some(key), Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_conforms("POST", "/search", 200, &body);
        body["data"]["web"][0]["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let plain = json!({"query": "ferrets tunnels"});
    assert_eq!(search("fc-alice", plain.clone()).await, "Provider snippet.");
    assert_eq!(site.hits("/a") + site.hits("/robots.txt"), 0);

    // Scraped in the same request.
    let scraped = json!({"query": "ferrets tunnels", "scrapeOptions": {"formats": ["markdown"]}});
    let highlight = search("fc-alice", scraped.clone()).await;
    assert!(highlight.contains("Ferrets enjoy tunnels"), "{highlight}");
    assert!(!highlight.contains("Introduction"), "{highlight}");
    assert_eq!(site.hits("/a"), 1);

    // Now in Alice's scrape cache, but not in Bob's.
    assert_eq!(search("fc-alice", plain.clone()).await, highlight);
    assert_eq!(search("fc-bob", plain).await, "Provider snippet.");
    assert_eq!(site.hits("/a"), 1);
    // Turned off, or with no match on the page, the provider's description stays.
    for body in [
        json!({"query": "ferrets tunnels", "highlights": false}),
        json!({"query": "zebra"}),
    ] {
        assert_eq!(search("fc-alice", body).await, "Provider snippet.");
    }
}

// ---- zero data retention ----

#[tokio::test]
async fn zero_data_retention_stores_nothing_and_uses_only_the_vouched_provider() {
    let site = site().await;
    let a = site.url("/a").to_string();
    let sx = provider(results(&[&a])).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let mut config = config(&sx, &[site.port()]);
    config.search.zdr_safe = true;
    config.search.anon_safe = true;
    let app = App::build(config, &[], Store::open_path(&db).await.unwrap()).await;

    for option in ["zdr", "anon"] {
        let body = app
            .found(json!({"query": "secretquery", "enterprise": [option],
                          "scrapeOptions": {"formats": ["markdown"]}}))
            .await;
        let web = &body["data"]["web"][0];
        assert!(web["markdown"].as_str().unwrap().contains("Ferrets"));
        let credits = if option == "zdr" { 11 } else { 3 };
        assert_eq!(body["creditsUsed"], credits, "{option}");
        let id = body["id"].as_str().unwrap();
        let (status, _) = app
            .feedback(id, None, &json!({"rating": "bad", "querySuggestions": "s"}))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "nothing to give feedback on");
        // The scrapes are zero-data-retention too.
        let scrape = web["metadata"]["scrapeId"].as_str().unwrap();
        let (status, _) = app
            .send("GET", &format!("/v2/scrape/{scrape}"), None, None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(site.hits("/a"), 2, "no cache was read or written");

    // scrapeOptions.zeroDataRetention covers the search record as well.
    let body = app
        .found(json!({"query": "secretquery",
                      "scrapeOptions": {"formats": ["markdown"], "zeroDataRetention": true}}))
        .await;
    let (status, _) = app
        .feedback(
            body["id"].as_str().unwrap(),
            None,
            &json!({"rating": "bad", "querySuggestions": "s"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = app
        .search(json!({"query": "q", "enterprise": ["zdr"],
                       "scrapeOptions": {"formats": ["screenshot"]}}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let mut bytes = std::fs::read(&db).unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut name = db.clone().into_os_string();
        name.push(suffix);
        bytes.extend(std::fs::read(name).unwrap_or_default());
    }
    let holds = |needle: &str| bytes.windows(needle.len()).any(|w| w == needle.as_bytes());
    assert!(!holds("secretquery") && !holds("Ferrets") && !holds(&a));

    // Not vouched for: the fallback is never asked, even when the primary is down.
    let dead = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&dead)
        .await;
    let fallback = MockServer::start().await;
    let mut config = test_config(&[fallback.address().port()]);
    config.search.provider = "searxng".into();
    config.search.searxng_url = dead.uri();
    config.search.fallback = "duckduckgo".into();
    config.search.duckduckgo_url = fallback.uri();
    config.search.zdr_safe = true;
    let app = App::new(config).await;
    let (status, _) = app
        .search(json!({"query": "q", "enterprise": ["zdr"]}))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fallback.received_requests().await.unwrap().is_empty());
    // An ordinary search does fall back.
    app.search(json!({"query": "q"})).await;
    assert!(!fallback.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_searches_do_leave_a_record() {
    // The counterpart that gives the zero-data-retention assertions their meaning.
    let sx = provider(results(&["https://a.com/"])).await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let app = App::build(config(&sx, &[]), &[], Store::open_path(&db).await.unwrap()).await;
    app.found(json!({"query": "secretquery"})).await;
    let mut bytes = std::fs::read(&db).unwrap();
    let mut wal = db.clone().into_os_string();
    wal.push("-wal");
    bytes.extend(std::fs::read(wal).unwrap_or_default());
    assert!(bytes.windows(11).any(|w| w == b"secretquery"));
}

// ---- feedback ----

#[tokio::test]
async fn feedback_is_stored_once_per_search() {
    let sx = provider(results(&["https://a.com/", "https://b.com/"])).await;
    let app = App::new(config(&sx, &[])).await;
    let body = app.found(json!({"query": "q"})).await;
    let id = body["id"].as_str().unwrap();
    let submission = json!({
        "rating": "partial",
        "valuableResults": [
            {"source": "web", "position": 2, "reason": "on point"},
            {"source": "web", "position": 3},
            {"source": "news", "position": 1},
        ],
        "valuableSources": [{"url": "https://c.com/", "reason": "better"}],
        "missingContent": [{"topic": "pricing", "description": "d"}],
        "querySuggestions": "be specific",
        "origin": "test",
        "integration": null,
    });
    let (status, first) = app.feedback(id, None, &submission).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["alreadySubmitted"], false);
    assert_eq!(first["creditsRefunded"], 0);
    for field in ["dailyCapReached", "creditsRefundedToday", "dailyRefundCap"] {
        assert!(first.get(field).is_some(), "{field}");
    }
    let (rating, stored) = app
        .state
        .store
        .get_feedback(&PrincipalId::local(), "search", id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rating, "partial");
    assert_eq!(
        stored["valuableResults"],
        json!([{"source": "web", "position": 2, "reason": "on point"}]),
        "positions beyond the results are ignored"
    );
    assert_eq!(stored["missingContent"][0]["topic"], "pricing");
    assert_eq!(stored["querySuggestions"], "be specific");

    let (status, second) = app
        .feedback(id, None, &json!({"rating": "bad", "querySuggestions": "s"}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["alreadySubmitted"], true);
    assert_eq!(second["feedbackId"], first["feedbackId"]);
    assert!(second["warning"].is_string());
}

#[tokio::test]
async fn feedback_errors_use_the_documented_shape_and_hide_other_principals() {
    let sx = provider(results(&["https://a.com/"])).await;
    let keys = [("alice", "fc-alice"), ("bob", "fc-bob")];
    let app = App::build(config(&sx, &[]), &keys, Store::in_memory().await.unwrap()).await;
    let (_, body) = app
        .send(
            "POST",
            "/v2/search",
            Some("fc-alice"),
            Some(&json!({"query": "q"})),
        )
        .await;
    let id = body["id"].as_str().unwrap().to_string();
    let good = json!({"rating": "good", "valuableResults": [{"source": "web", "position": 1}]});
    let (status, foreign) = app.feedback(&id, Some("fc-bob"), &good).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, unknown) = app
        .feedback(&JobId::new().to_string(), Some("fc-bob"), &good)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        foreign, unknown,
        "a foreign search looks like an unknown one"
    );
    assert_eq!(foreign["feedbackErrorCode"], "SEARCH_NOT_FOUND");

    for (path, body) in [
        ("not-a-uuid", good.clone()),
        (id.as_str(), json!({"rating": "good"})),
        (id.as_str(), json!({"rating": "superb"})),
        (id.as_str(), json!([])),
    ] {
        let (status, body) = app.feedback(path, Some("fc-alice"), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["feedbackErrorCode"], "INVALID_BODY");
        assert_eq!(body["success"], false);
    }
    let path = format!("/v2/search/{id}/feedback");
    let (status, _) = app.send("POST", &path, None, Some(&good)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = app.feedback(&id, Some("fc-alice"), &good).await;
    assert_eq!(status, StatusCode::OK);
}

// ---- map ----

/// A public-looking site that does not resolve, so only other sources can add URLs.
async fn map_app(sx: &MockServer, change: impl FnOnce(&mut Config)) -> App {
    let mut config = config(sx, &[]);
    change(&mut config);
    App::resolved(
        config,
        &[],
        Store::in_memory().await.unwrap(),
        Arc::new(StaticLookup::default()),
    )
    .await
}

async fn mapped(app: &App, body: Value) -> Vec<String> {
    let (status, body) = app.send("POST", "/v2/map", None, Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/map", 200, &body);
    let links = body["links"].as_array().unwrap();
    links
        .iter()
        .map(|l| l["url"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn map_results_include_search_engine_results() {
    let sx = provider(results(&[
        "https://docs.unresolvable-site.com/guide",
        "https://www.unresolvable-site.com/blog?utm=1",
        "https://elsewhere.com/",
    ]))
    .await;
    let app = map_app(&sx, |_| ()).await;
    let site = "https://www.unresolvable-site.com/";
    assert_eq!(
        mapped(&app, json!({"url": site, "sitemap": "skip"})).await,
        [
            site,
            "https://docs.unresolvable-site.com/guide",
            "https://www.unresolvable-site.com/blog"
        ]
    );
    let requests = asked(&sx).await;
    assert_eq!(value(&requests[0], "q"), "site:unresolvable-site.com");
    // The search words go to the engine, which also supplies titles.
    let (_, body) = app
        .send(
            "POST",
            "/v2/map",
            None,
            Some(&json!({"url": site, "sitemap": "skip", "search": "guide"})),
        )
        .await;
    assert_eq!(
        body["links"][0]["url"],
        "https://docs.unresolvable-site.com/guide"
    );
    assert!(
        body["links"][0]["title"]
            .as_str()
            .unwrap()
            .starts_with("Title of")
    );
    assert_eq!(body["links"][0]["description"], "Provider snippet.");
    let requests = asked(&sx).await;
    assert_eq!(value(&requests[1], "q"), "guide site:unresolvable-site.com");
    // `sitemap: only` means only the sitemap.
    mapped(&app, json!({"url": site, "sitemap": "only"})).await;
    assert_eq!(asked(&sx).await.len(), 2);
}

#[tokio::test]
async fn map_never_depends_on_the_search_provider() {
    let site = "https://www.unresolvable-site.com/";
    let request = json!({"url": site, "sitemap": "skip"});
    let down = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&down)
        .await;
    let app = map_app(&down, |_| ()).await;
    assert_eq!(mapped(&app, request.clone()).await, [site]);
    assert!(!asked(&down).await.is_empty());

    let slow = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(results(&["https://www.unresolvable-site.com/x"]))
                .set_delay(Duration::from_secs(20)),
        )
        .mount(&slow)
        .await;
    let app = map_app(&slow, |c| c.search.map_supplement_timeout_ms = 200).await;
    let started = Instant::now();
    assert_eq!(mapped(&app, request.clone()).await, [site]);
    assert!(started.elapsed() < Duration::from_secs(5));

    let sx = provider(results(&["https://www.unresolvable-site.com/x"])).await;
    let app = map_app(&sx, |c| c.search.map_supplement = false).await;
    assert_eq!(mapped(&app, request).await, [site]);
    assert!(asked(&sx).await.is_empty(), "turned off");
}

#[tokio::test]
async fn map_never_tells_a_search_engine_about_a_private_host() {
    let site = site().await;
    let sx = provider(results(&["https://a.com/"])).await;
    let app = App::new(config(&sx, &[site.port()])).await;
    mapped(
        &app,
        json!({"url": site.url("/a").as_str(), "sitemap": "skip"}),
    )
    .await;
    assert!(asked(&sx).await.is_empty());
}
