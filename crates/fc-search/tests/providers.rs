//! The search providers against recorded (SearXNG) and hand-written (DuckDuckGo) responses, and
//! the engine's selection, filtering and ranking.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::search::{
    Past, ProviderQuery, ProviderResults, SearchHit, SearchProvider, TimeRange, Vertical,
};
use fc_core::{Clock, ErrorCode, FcError, FcResult, SystemClock};
use fc_net::{SystemLookup, TargetFetcher};
use fc_search::{DuckDuckGo, EngineQuery, SearchEngine, Searxng, Tbs, WebCategory};
use fc_testkit::test_config;
use serde_json::json;
use time::macros::{date, datetime};
use time::{Duration as Span, OffsetDateTime};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/../../fixtures/upstream/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path).unwrap()
}

fn json_body(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(fixture(name), "application/json")
}

fn html_body(name: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(fixture(name), "text/html")
}

fn searxng(server: &MockServer) -> Searxng {
    Searxng::new(&server.uri(), "test", Duration::from_secs(5), 3).unwrap()
}

fn duckduckgo(server: &MockServer) -> DuckDuckGo {
    let fetcher = TargetFetcher::new(
        &test_config(&[server.address().port()]),
        Arc::new(SystemLookup),
    )
    .unwrap();
    DuckDuckGo::new(
        &format!("{}/html/", server.uri()),
        fetcher,
        Duration::from_secs(5),
        3,
        Arc::new(SystemClock),
    )
    .unwrap()
    .with_page_delay(Duration::ZERO)
}

fn query(vertical: Vertical, limit: usize) -> ProviderQuery {
    ProviderQuery {
        text: "rust programming language".into(),
        vertical,
        time: TimeRange::Any,
        country: "US".into(),
        safe: false,
        limit,
    }
}

fn param(request: &Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

fn token() -> CancellationToken {
    CancellationToken::new()
}

// ---- SearXNG ----

#[tokio::test]
async fn searxng_results_of_every_kind_are_read() {
    let server = MockServer::start().await;
    for (category, file) in [
        ("general", "searxng/general.json"),
        ("news", "searxng/news.json"),
        ("images", "searxng/images.json"),
    ] {
        Mock::given(path("/search"))
            .and(query_param("categories", category))
            .respond_with(json_body(file))
            .mount(&server)
            .await;
    }
    let sx = searxng(&server);
    let web = sx.search(&query(Vertical::Web, 3), &token()).await.unwrap();
    assert_eq!(web.hits.len(), 5);
    assert_eq!(
        web.hits[0].url,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(web.hits[0].title, "Rust (programming language) - Wikipedia");
    assert!(web.hits[0].snippet.contains("memory safety"));
    assert!(web.time_applied && web.warnings.is_empty());
    assert_eq!(web.hits[0].image_url, None, "an empty img_src is no image");

    let news = sx
        .search(&query(Vertical::News, 3), &token())
        .await
        .unwrap();
    assert_eq!(news.hits[0].published_text.as_deref(), Some("6 days ago"));
    assert_eq!(
        news.hits[3].published,
        Some(datetime!(2026-01-20 18:53:18 UTC))
    );

    let images = sx
        .search(&query(Vertical::Images, 3), &token())
        .await
        .unwrap();
    assert_eq!(images.hits[0].image_size, Some((2048, 1152)));
    assert_eq!(images.hits[3].image_size, Some((700, 444)));
    assert!(images.hits.iter().all(|h| h.image_url.is_some()));
}

#[tokio::test]
async fn searxng_requests_carry_every_option() {
    let server = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(json_body("searxng/general.json"))
        .mount(&server)
        .await;
    let sx = searxng(&server);
    let mut q = query(Vertical::Web, 1);
    q.text = "!!g rust :de site:rust-lang.org".into();
    q.country = "DE".into();
    q.safe = true;
    for (past, range) in [
        (Past::Hour, "day"),
        (Past::Day, "day"),
        (Past::Week, "week"),
        (Past::Month, "month"),
        (Past::Year, "year"),
    ] {
        q.time = TimeRange::Past(past);
        let out = sx.search(&q, &token()).await.unwrap();
        assert_eq!(out.time_applied, past != Past::Hour);
        let requests = server.received_requests().await.unwrap();
        let last = requests.last().unwrap();
        assert_eq!(param(last, "time_range").as_deref(), Some(range));
        assert_eq!(
            param(last, "q").as_deref(),
            Some("g rust de site:rust-lang.org"),
            "SearXNG's own query syntax must not be reachable"
        );
        assert_eq!(param(last, "language").as_deref(), Some("de-DE"));
        assert_eq!(param(last, "safesearch").as_deref(), Some("2"));
        assert_eq!(param(last, "format").as_deref(), Some("json"));
        assert_eq!(param(last, "pageno").as_deref(), Some("1"));
    }
    q.safe = false;
    q.time = TimeRange::Between {
        from: Some(date!(2024 - 01 - 01)),
        to: None,
    };
    q.country = "XX".into();
    assert!(!sx.search(&q, &token()).await.unwrap().time_applied);
    let requests = server.received_requests().await.unwrap();
    let last = requests.last().unwrap();
    assert_eq!(param(last, "time_range"), None);
    assert_eq!(param(last, "safesearch").as_deref(), Some("0"));
    assert_eq!(param(last, "language").as_deref(), Some("all"));
}

fn numbered(prefix: &str, n: usize) -> serde_json::Value {
    json!({"results": (0..n).map(|i| json!({
        "url": format!("https://{prefix}{i}.example.com/"), "title": format!("{prefix}{i}"),
        "content": "text",
    })).collect::<Vec<_>>()})
}

#[tokio::test]
async fn searxng_pages_until_the_limit_or_nothing_new() {
    let server = MockServer::start().await;
    for (number, body) in [("1", numbered("a", 4)), ("2", numbered("b", 4))] {
        Mock::given(query_param("pageno", number))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(query_param("pageno", "3"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let sx = searxng(&server);
    let out = sx.search(&query(Vertical::Web, 4), &token()).await.unwrap();
    assert_eq!(out.hits.len(), 4);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // A later page's failure keeps what was read, and says so.
    let out = sx
        .search(&query(Vertical::Web, 50), &token())
        .await
        .unwrap();
    assert_eq!(out.hits.len(), 8);
    assert!(out.warnings[0].contains("Only 2 pages"), "{out:?}");
}

#[tokio::test]
async fn searxng_failures_say_what_to_fix_and_never_leak_the_query() {
    for (response, expected) in [
        (ResponseTemplate::new(403), "add `json`"),
        (ResponseTemplate::new(429), "rate limiting"),
        (ResponseTemplate::new(502), "HTTP 502"),
        (
            ResponseTemplate::new(200).set_body_string("<html>"),
            "not answer with JSON",
        ),
        (
            ResponseTemplate::new(200).set_body_json(
                json!({"results": [], "unresponsive_engines": [["google", "CAPTCHA"], ["brave", "timeout"]]}),
            ),
            "google: CAPTCHA, brave: timeout",
        ),
        (
            ResponseTemplate::new(200).set_body_bytes(vec![b' '; 9 * 1024 * 1024]),
            "too large",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(response).mount(&server).await;
        let err = searxng(&server)
            .search(&query(Vertical::Web, 5), &token())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ServiceUnavailable);
        assert!(err.message.contains(expected), "{expected}: {err}");
        assert!(!err.message.contains("rust"), "{err}");
    }
    let closed = Searxng::new("http://127.0.0.1:1", "t", Duration::from_secs(2), 1).unwrap();
    let err = closed
        .search(&query(Vertical::Web, 5), &token())
        .await
        .unwrap_err();
    assert!(err.message.contains("did not answer"), "{err}");
    // No result and no engine failure is simply an empty answer.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&server)
        .await;
    let out = searxng(&server)
        .search(&query(Vertical::Web, 5), &token())
        .await
        .unwrap();
    assert!(out.hits.is_empty());
}

#[tokio::test]
async fn searxng_redirects_to_another_site_are_refused() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(json_body("searxng/general.json"))
        .mount(&elsewhere)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", elsewhere.uri()))
        .mount(&server)
        .await;
    let err = searxng(&server)
        .search(&query(Vertical::Web, 5), &token())
        .await
        .unwrap_err();
    assert!(err.message.contains("redirected"), "{err}");
    assert!(
        elsewhere.received_requests().await.unwrap().is_empty(),
        "the query was sent to the other site"
    );
}

#[tokio::test]
async fn searxng_health_probes_the_json_format_without_a_query() {
    let server = MockServer::start().await;
    Mock::given(path("/search"))
        .and(query_param("format", "json"))
        .and(query_param_is_missing("q"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "No query"})))
        .mount(&server)
        .await;
    assert!(searxng(&server).health(&token()).await.is_ok());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let err = searxng(&server).health(&token()).await.unwrap_err();
    assert!(err.message.contains("json"), "{err}");
}

#[tokio::test]
async fn cancellation_stops_a_provider() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let cancel = token();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
    });
    let err = searxng(&server)
        .search(&query(Vertical::Web, 5), &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
}

// ---- DuckDuckGo ----

#[tokio::test]
async fn duckduckgo_obeys_robots_before_sending_the_query() {
    for response in [
        ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /html/\n"),
        ResponseTemplate::new(503),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/robots.txt"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/html/"))
            .respond_with(html_body("duckduckgo/page2.html"))
            .expect(0)
            .mount(&server)
            .await;
        let err = duckduckgo(&server)
            .search(&query(Vertical::Web, 1), &token())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ServiceUnavailable);
        assert!(err.message.contains("robots.txt"), "{err}");
    }
}

#[tokio::test]
async fn duckduckgo_can_cancel_a_pending_robots_check() {
    let server = MockServer::start().await;
    Mock::given(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    let ddg = duckduckgo(&server);
    let cancel = token();
    let q = query(Vertical::Web, 1);
    let search = ddg.search(&q, &cancel);
    let stop = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(search, stop) })
            .await
            .unwrap();
    assert_eq!(result.unwrap_err().code, ErrorCode::Conflict);
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.url.path() == "/robots.txt")
    );
}

#[tokio::test]
async fn duckduckgo_results_are_unwrapped_and_paged() {
    let server = MockServer::start().await;
    Mock::given(path("/html/"))
        .and(query_param_is_missing("s"))
        .respond_with(html_body("duckduckgo/page1.html"))
        .mount(&server)
        .await;
    Mock::given(path("/html/"))
        .and(query_param("s", "10"))
        .and(query_param("vqd", "4-123"))
        .respond_with(html_body("duckduckgo/page2.html"))
        .mount(&server)
        .await;
    let ddg = duckduckgo(&server);
    let out = ddg
        .search(&query(Vertical::Web, 10), &token())
        .await
        .unwrap();
    let urls: Vec<&str> = out.hits.iter().map(|h| h.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://www.rust-lang.org/",
            "https://doc.rust-lang.org/book/",
            "https://crates.io/"
        ],
        "the ad is dropped, both pages are read, and the back form is not followed"
    );
    assert_eq!(out.hits[0].title, "Rust Programming Language");
    assert_eq!(out.hits[0].snippet, "A language empowering everyone.");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert!(!ddg.supports(Vertical::News) && !ddg.supports(Vertical::Images));
}

#[tokio::test]
async fn duckduckgo_requests_carry_every_option() {
    let server = MockServer::start().await;
    Mock::given(path("/html/"))
        .respond_with(html_body("duckduckgo/page2.html"))
        .mount(&server)
        .await;
    let ddg = duckduckgo(&server);
    let mut q = query(Vertical::Web, 1);
    q.country = "GB".into();
    q.safe = true;
    for (time, df, applied) in [
        (TimeRange::Past(Past::Hour), Some("d".to_string()), false),
        (TimeRange::Past(Past::Week), Some("w".to_string()), true),
        (
            TimeRange::Between {
                from: Some(date!(2024 - 12 - 01)),
                to: Some(date!(2024 - 12 - 31)),
            },
            Some("2024-12-01..2024-12-31".to_string()),
            true,
        ),
        (
            TimeRange::Between {
                from: Some(date!(2024 - 12 - 01)),
                to: None,
            },
            Some(format!("2024-12-01..{}", OffsetDateTime::now_utc().date())),
            true,
        ),
        (TimeRange::Any, None, true),
    ] {
        q.time = time;
        let out = ddg.search(&q, &token()).await.unwrap();
        assert_eq!(out.time_applied, applied, "{time:?}");
        let requests = server.received_requests().await.unwrap();
        let last = requests.last().unwrap();
        assert_eq!(param(last, "df"), df);
        assert_eq!(param(last, "kl").as_deref(), Some("uk-en"));
        assert_eq!(param(last, "kp").as_deref(), Some("1"));
        assert_eq!(
            param(last, "q").as_deref(),
            Some("rust programming language")
        );
    }
    q.safe = false;
    ddg.search(&q, &token()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(param(requests.last().unwrap(), "kp").as_deref(), Some("-2"));
}

#[tokio::test]
async fn duckduckgo_challenges_are_reported_not_solved() {
    for (response, expected) in [
        (html_body("duckduckgo/challenge.html"), "challenge page"),
        (ResponseTemplate::new(202), "HTTP 202"),
        (ResponseTemplate::new(403), "HTTP 403"),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/html/"))
            .respond_with(response)
            .mount(&server)
            .await;
        let err = duckduckgo(&server)
            .search(&query(Vertical::Web, 5), &token())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ServiceUnavailable);
        assert!(err.message.contains(expected), "{err}");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn duckduckgo_goes_through_the_egress_policy() {
    // The default policy blocks loopback, so the same endpoint is unreachable without the
    // test allowlist.
    let server = MockServer::start().await;
    Mock::given(path("/html/"))
        .respond_with(html_body("duckduckgo/page2.html"))
        .mount(&server)
        .await;
    let mut config = test_config(&[server.address().port()]);
    config.security.target_allowlist_cidrs.clear();
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let ddg = DuckDuckGo::new(
        &server.uri(),
        fetcher,
        Duration::from_secs(5),
        1,
        Arc::new(SystemClock),
    )
    .unwrap();
    let err = ddg
        .search(&query(Vertical::Web, 5), &token())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ServiceUnavailable);
    assert!(server.received_requests().await.unwrap().is_empty());
}

// ---- engine ----

type Answer = Box<dyn Fn(&ProviderQuery) -> FcResult<ProviderResults> + Send + Sync>;

struct Fake {
    name: &'static str,
    verticals: Vec<Vertical>,
    answer: Answer,
    asked: Mutex<Vec<ProviderQuery>>,
}

impl std::fmt::Debug for Fake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

#[async_trait::async_trait]
impl SearchProvider for Fake {
    fn name(&self) -> &'static str {
        self.name
    }
    fn supports(&self, vertical: Vertical) -> bool {
        self.verticals.contains(&vertical)
    }
    async fn search(
        &self,
        query: &ProviderQuery,
        _cancel: &CancellationToken,
    ) -> FcResult<ProviderResults> {
        self.asked.lock().unwrap().push(query.clone());
        (self.answer)(query)
    }
    async fn health(&self, _cancel: &CancellationToken) -> FcResult<String> {
        Ok(String::new())
    }
}

fn fake(
    name: &'static str,
    verticals: &[Vertical],
    answer: impl Fn(&ProviderQuery) -> FcResult<ProviderResults> + Send + Sync + 'static,
) -> Arc<Fake> {
    Arc::new(Fake {
        name,
        verticals: verticals.to_vec(),
        answer: Box::new(answer),
        asked: Mutex::default(),
    })
}

const ALL: [Vertical; 4] = [
    Vertical::Web,
    Vertical::News,
    Vertical::Images,
    Vertical::Science,
];

fn hit(url: &str) -> SearchHit {
    SearchHit {
        url: url.into(),
        title: url.into(),
        ..SearchHit::default()
    }
}

fn found(urls: &[&str]) -> FcResult<ProviderResults> {
    Ok(ProviderResults {
        hits: urls.iter().map(|u| hit(u)).collect(),
        time_applied: true,
        warnings: Vec::new(),
    })
}

fn failed() -> FcResult<ProviderResults> {
    Err(FcError::new(ErrorCode::ServiceUnavailable, "it is down"))
}

fn engine(providers: &[&Arc<Fake>]) -> SearchEngine {
    SearchEngine::new(
        providers
            .iter()
            .map(|p| Arc::clone(p) as Arc<dyn SearchProvider>)
            .collect(),
        Arc::new(SystemClock),
    )
}

fn urls(results: &fc_search::EngineResults) -> Vec<&str> {
    results.hits.iter().map(|h| h.hit.url.as_str()).collect()
}

#[tokio::test]
async fn the_fallback_answers_only_when_the_primary_cannot() {
    let backup = fake("backup", &ALL, |_| found(&["https://b.com/"]));
    let good = fake("good", &ALL, |_| found(&["https://a.com/"]));
    let out = engine(&[&good, &backup])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap();
    assert_eq!(urls(&out), ["https://a.com/"]);
    assert!(out.warnings.is_empty() && backup.asked.lock().unwrap().is_empty());

    let down = fake("down", &ALL, |_| failed());
    let out = engine(&[&down, &backup])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap();
    assert_eq!(urls(&out), ["https://b.com/"]);
    assert!(
        out.warnings[0].contains("backup") && out.warnings[0].contains("down: it is down"),
        "{out:?}"
    );

    let empty = fake("empty", &ALL, |_| found(&[]));
    let out = engine(&[&empty, &backup])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap();
    assert_eq!(urls(&out), ["https://b.com/"]);

    // An empty answer is an answer, even if the other provider failed.
    let out = engine(&[&empty, &down])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap();
    assert!(out.hits.is_empty() && out.warnings[0].contains("it is down"));
}

#[tokio::test]
async fn no_usable_provider_is_a_clear_unavailable_error() {
    let (a, b) = (
        fake("first", &ALL, |_| failed()),
        fake("second", &ALL, |_| failed()),
    );
    let err = engine(&[&a, &b])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ServiceUnavailable);
    for part in ["first: it is down", "second: it is down", "doctor"] {
        assert!(err.message.contains(part), "{err}");
    }
    let err = engine(&[])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ServiceUnavailable);
    let web_only = fake("web", &[Vertical::Web], |_| found(&["https://a.com/"]));
    let mut news = EngineQuery::web("q", 5);
    news.vertical = Vertical::News;
    let err = engine(&[&web_only])
        .search(&news, &token())
        .await
        .unwrap_err();
    assert!(err.message.contains("news"), "{err}");
}

#[tokio::test]
async fn zero_data_retention_never_reaches_the_fallback() {
    let down = fake("down", &ALL, |_| failed());
    let backup = fake("backup", &ALL, |_| found(&["https://b.com/"]));
    let mut q = EngineQuery::web("q", 5);
    q.primary_only = true;
    let err = engine(&[&down, &backup])
        .search(&q, &token())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ServiceUnavailable);
    assert!(backup.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_is_not_a_provider_failure() {
    let cancelled = fake("c", &ALL, |_| {
        Err(FcError::new(ErrorCode::Conflict, "cancelled"))
    });
    let backup = fake("backup", &ALL, |_| found(&["https://b.com/"]));
    let err = engine(&[&cancelled, &backup])
        .search(&EngineQuery::web("q", 5), &token())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(backup.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn duplicates_are_joined_and_the_limit_is_applied_after_ranking() {
    let p = fake("p", &ALL, |_| {
        found(&[
            "https://a.com/x",
            "http://www.a.com/x/#frag",
            "https://a.com/x?page=2",
            "ftp://a.com/file",
            "not a url",
            "https://b.com/",
        ])
    });
    let out = engine(&[&p])
        .search(&EngineQuery::web("q", 10), &token())
        .await
        .unwrap();
    assert_eq!(
        urls(&out),
        [
            "https://a.com/x",
            "https://a.com/x?page=2",
            "https://b.com/"
        ]
    );
    let out = engine(&[&p])
        .search(&EngineQuery::web("q", 1), &token())
        .await
        .unwrap();
    assert_eq!(urls(&out), ["https://a.com/x"]);
}

#[tokio::test]
async fn domain_filters_are_sent_and_enforced() {
    let p = fake("p", &ALL, |_| {
        found(&[
            "https://docs.example.com/1",
            "https://other.org/2",
            "https://notexample.com/3",
            "https://example.com/4",
        ])
    });
    let mut q = EngineQuery::web("web scraping", 10);
    q.include_domains = vec!["example.com".into()];
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(
        urls(&out),
        ["https://docs.example.com/1", "https://example.com/4"]
    );
    q.include_domains = vec!["example.com".into(), "other.org".into()];
    engine(&[&p]).search(&q, &token()).await.unwrap();
    q.include_domains.clear();
    q.exclude_domains = vec!["example.com".into(), "other.org".into()];
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(urls(&out), ["https://notexample.com/3"]);
    let asked: Vec<String> = p
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.text.clone())
        .collect();
    assert_eq!(
        asked,
        [
            "web scraping site:example.com",
            "web scraping (site:example.com OR site:other.org)",
            "web scraping -site:example.com -site:other.org",
        ]
    );
}

#[tokio::test]
async fn categories_filter_tag_and_merge() {
    let p = fake("p", &ALL, |q| {
        if q.vertical == Vertical::Science {
            found(&["https://arxiv.org/abs/2", "https://blog.example.com/"])
        } else if q.text.contains("filetype:pdf") {
            found(&[
                "https://example.com/a.pdf",
                "https://example.com/a.html",
                "https://arxiv.org/pdf/1",
            ])
        } else {
            found(&["https://www.nature.com/1", "https://example.com/"])
        }
    });
    let mut q = EngineQuery::web("neural networks", 15);
    q.categories = vec![WebCategory::Research, WebCategory::Pdf];
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    let mut got: Vec<(&str, Option<&str>)> = out
        .hits
        .iter()
        .map(|h| (h.hit.url.as_str(), h.category))
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        [
            ("https://arxiv.org/abs/2", Some("research")),
            ("https://arxiv.org/pdf/1", Some("pdf")),
            ("https://example.com/a.pdf", Some("pdf")),
            ("https://www.nature.com/1", Some("research")),
        ]
    );
    let asked = p.asked.lock().unwrap().clone();
    assert!(asked[0].text.contains("site:arxiv.org"), "{asked:?}");
    assert_eq!(asked[2].text, "neural networks filetype:pdf");

    // The academic supplement is optional; the site-restricted query is not.
    let no_science = fake("p", &ALL, |q| {
        if q.vertical == Vertical::Science {
            failed()
        } else {
            found(&["https://www.nature.com/1"])
        }
    });
    q.categories = vec![WebCategory::Research];
    let out = engine(&[&no_science]).search(&q, &token()).await.unwrap();
    assert_eq!(urls(&out), ["https://www.nature.com/1"]);
    assert!(out.warnings.is_empty());
}

fn dated(url: &str, age: Option<Span>) -> SearchHit {
    SearchHit {
        published: age.map(|a| SystemClock.now_utc() - a),
        ..hit(url)
    }
}

#[tokio::test]
async fn time_ranges_are_checked_against_known_dates() {
    for (applied, expected, warns) in [
        (
            true,
            vec!["https://new.com/", "https://undated.com/"],
            false,
        ),
        (false, vec!["https://new.com/"], true),
    ] {
        let p = fake("p", &ALL, move |_| {
            Ok(ProviderResults {
                hits: vec![
                    dated("https://new.com/", Some(Span::minutes(30))),
                    dated("https://old.com/", Some(Span::days(3))),
                    dated("https://undated.com/", None),
                ],
                time_applied: applied,
                warnings: Vec::new(),
            })
        });
        let mut q = EngineQuery::web("q", 10);
        q.tbs = Tbs::parse("qdr:h").unwrap();
        let out = engine(&[&p]).search(&q, &token()).await.unwrap();
        assert_eq!(urls(&out), expected);
        assert_eq!(
            out.warnings
                .iter()
                .any(|w| w.contains("without a publication date")),
            warns
        );
        assert_eq!(p.asked.lock().unwrap()[0].time, TimeRange::Past(Past::Hour));
    }
}

#[tokio::test]
async fn sorting_by_date_puts_the_newest_first_and_undated_last() {
    let p = fake("p", &ALL, |_| {
        Ok(ProviderResults {
            hits: vec![
                dated("https://undated.com/", None),
                dated("https://old.com/", Some(Span::days(3))),
                dated("https://new.com/", Some(Span::hours(1))),
            ],
            time_applied: true,
            warnings: Vec::new(),
        })
    });
    let mut q = EngineQuery::web("q", 10);
    q.tbs = Tbs::parse("sbd:1").unwrap();
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(
        urls(&out),
        [
            "https://new.com/",
            "https://old.com/",
            "https://undated.com/"
        ]
    );
    assert!(out.warnings[0].contains("1 results have no publication date"));
}

#[tokio::test]
async fn image_sizes_filter_on_known_dimensions() {
    let sized = |url: &str, size| SearchHit {
        image_url: Some(format!("{url}.jpg")),
        image_size: size,
        ..hit(url)
    };
    let p = fake("p", &ALL, move |_| {
        Ok(ProviderResults {
            hits: vec![
                sized("https://a.com/1", Some((1920, 1080))),
                sized("https://a.com/2", Some((640, 480))),
                sized("https://a.com/3", None),
            ],
            time_applied: true,
            warnings: Vec::new(),
        })
    });
    let mut q = EngineQuery::web("sunset imagesize:1920x1080", 10);
    q.vertical = Vertical::Images;
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(urls(&out), ["https://a.com/1"]);
    assert_eq!(p.asked.lock().unwrap()[0].text, "sunset");
    // A web query keeps the words.
    q.vertical = Vertical::Web;
    engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(
        p.asked.lock().unwrap()[1].text,
        "sunset imagesize:1920x1080"
    );
}

#[tokio::test]
async fn location_and_country_are_emulated_with_warnings() {
    let p = fake("p", &ALL, |_| found(&["https://a.com/"]));
    let mut q = EngineQuery::web("coffee", 5);
    q.location = Some("San Francisco,California,United States".into());
    q.country = "zz".into();
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert_eq!(
        p.asked.lock().unwrap()[0].text,
        "coffee San Francisco California United States"
    );
    assert!(out.warnings.iter().any(|w| w.starts_with("location")));
    assert!(out.warnings.iter().any(|w| w.contains("`ZZ`")));
    q.location = None;
    q.country = "de".into();
    let out = engine(&[&p]).search(&q, &token()).await.unwrap();
    assert!(out.warnings.is_empty());
    assert_eq!(p.asked.lock().unwrap()[1].country, "DE");
}

#[test]
fn configuration_selects_the_providers() {
    for (provider, fallback, expected) in [
        ("searxng", "duckduckgo", vec!["searxng", "duckduckgo"]),
        ("searxng", "none", vec!["searxng"]),
        ("duckduckgo", "duckduckgo", vec!["duckduckgo"]),
        ("none", "duckduckgo", vec![]),
    ] {
        let mut config = fc_core::config::Config::default();
        config.search.provider = provider.into();
        config.search.fallback = fallback.into();
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let engine = SearchEngine::from_config(&config, &fetcher, Arc::new(SystemClock)).unwrap();
        let names: Vec<&str> = engine.providers().iter().map(|p| p.name()).collect();
        assert_eq!(names, expected);
    }
}
