//! Crawl and batch-scrape jobs end to end: routes, runner, store and webhooks (PROMPT.md M9).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Html;
use axum::routing::get;
use fc_core::SystemClock;
use fc_core::config::{ApiKeyConfig, Config};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher, WebhookClient, sign_payload};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{FixtureServer, as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn page(title: &str, links: &[&str]) -> Html<String> {
    let links: String = links
        .iter()
        .map(|l| format!("<a href=\"{l}\">{l}</a> "))
        .collect();
    Html(format!(
        "<html><head><title>{title}</title></head><body><main><h1>{title}</h1>\
         <p>Body of {title}.</p>{links}</main></body></html>"
    ))
}

/// Requests the fixture received, and those it is still answering. An abandoned request's
/// handler is dropped, so `active` falls when the client stops.
#[derive(Debug, Default)]
struct Hits {
    total: AtomicUsize,
    active: AtomicUsize,
}

struct Active(Arc<Hits>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `/docs/` links to a..e; `a` links back (a cycle) and to `deep`.
async fn site(slow: Duration, hits: Arc<Hits>) -> FixtureServer {
    let doc = move |title: &'static str, links: &'static [&'static str], wait: Duration| {
        let hits = hits.clone();
        get(move || {
            let hits = hits.clone();
            async move {
                hits.total.fetch_add(1, Ordering::SeqCst);
                hits.active.fetch_add(1, Ordering::SeqCst);
                let _active = Active(hits);
                tokio::time::sleep(wait).await;
                page(title, links)
            }
        })
    };
    let none = Duration::ZERO;
    let router = Router::new()
        .route(
            "/robots.txt",
            get(|| async { "User-agent: *\nDisallow: /docs/private\n" }),
        )
        .route(
            "/docs/",
            doc(
                "root",
                &[
                    "/docs/a",
                    "/docs/b",
                    "/docs/c",
                    "/docs/d",
                    "/docs/e",
                    "/docs/private",
                    "/blog",
                ],
                none,
            ),
        )
        .route("/docs/a", doc("a", &["/docs/", "/docs/deep"], slow))
        .route("/docs/b", doc("b", &["/docs/a"], slow))
        .route("/docs/c", doc("c", &[], slow))
        .route("/docs/d", doc("d", &[], slow))
        .route("/docs/e", doc("e", &[], slow))
        .route("/docs/deep", doc("deep", &[], slow))
        .route("/blog", doc("blog", &[], none));
    FixtureServer::start(router).await
}

const ALL: [&str; 7] = ["a", "b", "c", "d", "deep", "e", "root"];

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

struct App {
    router: Router,
    state: AppState,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl App {
    async fn start(config: Config, store: Store) -> Self {
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let webhooks = WebhookClient::new(&config, Arc::new(SystemLookup)).unwrap();
        let config = Arc::new(config);
        let scraper = Scraper::new(config.clone(), fetcher, robots, None);
        let state = AppState::new(config, scraper, store, Arc::new(SystemClock));
        let stop = state.shutdown.clone();
        let (jobs, token) = (state.jobs.clone(), stop.clone());
        let task = tokio::spawn(async move { jobs.run(webhooks, token).await });
        Self {
            router: as_client(router(state.clone())),
            state,
            stop,
            task,
        }
    }

    async fn new(config: Config) -> Self {
        Self::start(config, Store::in_memory().await.unwrap()).await
    }

    async fn send(
        &self,
        verb: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(verb).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let response = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", path, &[], Some(&body)).await
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send("GET", path, &[], None).await
    }

    async fn submit(&self, path: &str, body: Value) -> String {
        let (status, response) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_conforms("POST", path.strip_prefix("/v2").unwrap(), 200, &response);
        response["id"].as_str().unwrap().to_string()
    }

    /// Poll until the job is terminal.
    async fn wait(&self, path: &str) -> Value {
        for _ in 0..400 {
            let (status, body) = self.get(path).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["status"] != "scraping" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the job did not finish");
    }

    async fn shut_down(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}

fn titles(data: &Value) -> Vec<String> {
    let mut out: Vec<String> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["metadata"]["title"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

fn hits() -> Arc<Hits> {
    Arc::default()
}

#[tokio::test]
async fn a_crawl_returns_every_page_once_and_reports_blocked_ones() {
    let site = site(Duration::ZERO, hits()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let id = app
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip",
                   "scrapeOptions": {"formats": ["markdown", "links"]}}),
        )
        .await;
    let body = app.wait(&format!("/v2/crawl/{id}")).await;
    assert_conforms("GET", "/crawl/{id}", 200, &body);
    assert_eq!(body["status"], "completed");
    assert_eq!(titles(&body["data"]), ALL);
    assert_eq!((&body["total"], &body["completed"]), (&json!(7), &json!(7)));
    assert!(body.get("next").is_none());
    assert!(body["completedAt"].is_string() && body["duration"].is_number());
    assert!(body["data"][0]["links"].is_array());

    let (status, errors) = app.get(&format!("/v2/crawl/{id}/errors")).await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms("GET", "/crawl/{id}/errors", 200, &errors);
    assert_eq!(errors["errors"], json!([]));
    assert_eq!(
        errors["robotsBlocked"],
        json!([site.url("/docs/private").as_str()])
    );
    // A finished crawl can't be cancelled, and isn't active.
    let (status, _) = app
        .send("DELETE", &format!("/v2/crawl/{id}"), &[], None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, active) = app.get("/v2/crawl/active").await;
    assert_conforms("GET", "/crawl/active", 200, &active);
    assert_eq!(active["crawls"], json!([]));
    // A crawl ID is not a batch ID.
    let (status, _) = app.get(&format!("/v2/batch/scrape/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    app.shut_down().await;
}

#[tokio::test]
async fn a_batch_scrapes_repeats_reports_invalid_urls_and_records_failures() {
    let site = site(Duration::ZERO, hits()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let a = site.url("/docs/a").to_string();
    let (_, started) = app
        .post(
            "/v2/batch/scrape",
            json!({"urls": [a, a, "ftp://nope", "http://127.0.0.1:1/closed",
                            site.url("/docs/private").as_str(), site.url("/missing").as_str()]}),
        )
        .await;
    assert_conforms("POST", "/batch/scrape", 200, &started);
    assert_eq!(started["invalidURLs"], json!(["ftp://nope"]));
    let id = started["id"].as_str().unwrap();
    let body = app.wait(&format!("/v2/batch/scrape/{id}")).await;
    assert_conforms("GET", "/batch/scrape/{id}", 200, &body);
    // Two copies of `a`, and the 404 (a successful scrape of an error page).
    assert_eq!(body["completed"], 3);
    assert_eq!(body["total"], 3, "failed pages are not counted");
    let (_, errors) = app.get(&format!("/v2/batch/scrape/{id}/errors")).await;
    assert_conforms("GET", "/batch/scrape/{id}/errors", 200, &errors);
    assert_eq!(errors["errors"].as_array().unwrap().len(), 1);
    assert_eq!(errors["errors"][0]["code"], "URL_BLOCKED");
    assert_eq!(errors["robotsBlocked"].as_array().unwrap().len(), 1);

    let (status, _) = app
        .post(
            "/v2/batch/scrape",
            json!({"urls": ["ftp://nope"], "ignoreInvalidURLs": false}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    app.shut_down().await;
}

#[tokio::test]
async fn polling_a_running_crawl_by_next_has_no_gaps_or_duplicates() {
    let site = site(Duration::from_millis(80), hits()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let id = app
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip", "maxConcurrency": 1}),
        )
        .await;
    let mut path = format!("/v2/crawl/{id}");
    let mut seen = Vec::new();
    let mut polls_while_running = 0;
    for _ in 0..400 {
        let (_, body) = app.get(&path).await;
        seen.extend(titles(&body["data"]));
        if body["status"] == "scraping" {
            polls_while_running += 1;
            assert!(body["next"].is_string(), "a running job always has next");
        }
        let Some(next) = body["next"].as_str() else {
            break;
        };
        let base = app.state.config.server.public_base_url.clone();
        path = next.strip_prefix(&base).unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(polls_while_running > 2);
    seen.sort();
    assert_eq!(seen, ALL);
    app.shut_down().await;
}

#[tokio::test]
async fn cancellation_is_prompt_final_and_persisted() {
    let hits = hits();
    let site = site(Duration::from_secs(20), hits.clone()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let id = app
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip"}),
        )
        .await;
    let path = format!("/v2/crawl/{id}");
    // Wait until slow pages are in flight.
    while hits.total.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (_, active) = app.get("/v2/crawl/active").await;
    assert_conforms("GET", "/crawl/active", 200, &active);
    assert_eq!(active["crawls"][0]["id"], id);
    let started = Instant::now();
    let (status, body) = app.send("DELETE", &path, &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms("DELETE", "/crawl/{id}", 200, &body);
    assert_eq!(body["status"], "cancelled");
    let at_cancel = hits.total.load(Ordering::SeqCst);
    let (_, after) = app.get(&path).await;
    assert_eq!(after["status"], "cancelled");
    assert_eq!(after["total"], after["completed"]);
    // Cancelling again is harmless.
    let (status, _) = app.send("DELETE", &path, &[], None).await;
    assert_eq!(status, StatusCode::OK);
    // In-flight work stops within the bound, with the server still running.
    while hits.active.load(Ordering::SeqCst) > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "requests are still in flight after {:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    app.shut_down().await;
    assert_eq!(hits.total.load(Ordering::SeqCst), at_cancel, "no new work");
}

#[tokio::test]
async fn jobs_belong_to_their_principal() {
    let site = site(Duration::ZERO, hits()).await;
    let mut config = test_config(&[site.port()]);
    config.server.api_keys = ["alice", "bob"]
        .iter()
        .map(|p| ApiKeyConfig {
            principal: (*p).into(),
            key_sha256: sha256_hex(&format!("fc-{p}")),
        })
        .collect();
    let app = App::new(config).await;
    let alice = [("authorization", "Bearer fc-alice")];
    let bob = [("authorization", "Bearer fc-bob")];
    let body = json!({"url": site.url("/docs/").as_str(), "sitemap": "skip"});
    let (_, started) = app.send("POST", "/v2/crawl", &alice, Some(&body)).await;
    let path = format!("/v2/crawl/{}", started["id"].as_str().unwrap());
    let unknown = "/v2/crawl/019a0000-0000-7000-8000-000000000001";
    for (verb, p) in [
        ("GET", path.clone()),
        ("DELETE", path.clone()),
        ("GET", format!("{path}/errors")),
    ] {
        let (status, foreign) = app.send(verb, &p, &bob, None).await;
        let (_, missing) = app.send(verb, &p.replace(&path, unknown), &bob, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(foreign, missing, "foreign and unknown look the same");
    }
    let (_, active) = app.send("GET", "/v2/crawl/active", &bob, None).await;
    assert_eq!(active["crawls"], json!([]));
    assert_eq!(app.send("GET", &path, &alice, None).await.0, StatusCode::OK);
    assert_eq!(
        app.get("/v2/crawl/not-a-uuid").await.0,
        StatusCode::UNAUTHORIZED
    );
    app.shut_down().await;
}

#[tokio::test]
async fn idempotency_keys_return_the_original_job_or_conflict() {
    let site = site(Duration::ZERO, hits()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let body = json!({"urls": [site.url("/docs/a").as_str()]});
    for header in ["idempotency-key", "x-idempotency-key"] {
        let key = [(header, "k-1")];
        let (_, first) = app
            .send("POST", "/v2/batch/scrape", &key, Some(&body))
            .await;
        let (_, again) = app
            .send("POST", "/v2/batch/scrape", &key, Some(&body))
            .await;
        assert_eq!(first["id"], again["id"]);
        let other = json!({"urls": [site.url("/docs/b").as_str()]});
        let (status, conflict) = app
            .send("POST", "/v2/batch/scrape", &key, Some(&other))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "CONFLICT");
    }
    // Another operation is a separate scope.
    let crawl = json!({"url": site.url("/docs/c").as_str(), "sitemap": "skip"});
    let key = [("idempotency-key", "k-1")];
    let (status, _) = app.send("POST", "/v2/crawl", &key, Some(&crawl)).await;
    assert_eq!(status, StatusCode::OK);
    let long = "x".repeat(300);
    let (status, _) = app
        .send(
            "POST",
            "/v2/crawl",
            &[("idempotency-key", &long)],
            Some(&crawl),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    app.shut_down().await;
}

#[tokio::test]
async fn requests_a_job_cannot_honor_are_rejected_before_creation() {
    let site = site(Duration::ZERO, hits()).await;
    let mut config = test_config(&[site.port()]);
    config.security.allow_ignore_robots = Some(false);
    config.budgets.max_batch_urls = 2;
    let app = App::new(config).await;
    let url = site.url("/docs/").to_string();
    for (path, body, status, code) in [
        (
            "/v2/crawl",
            json!({"url": url, "prompt": "only docs"}),
            503,
            "SERVICE_UNAVAILABLE",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "includePaths": ["("]}),
            400,
            "BAD_REQUEST",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "ignoreRobotsTxt": true}),
            403,
            "SECURITY_PROFILE_FORBIDDEN",
        ),
        (
            "/v2/crawl",
            json!({"url": "http://169.254.169.254/"}),
            403,
            "URL_BLOCKED",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "webhook": "http://169.254.169.254/"}),
            403,
            "URL_BLOCKED",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "webhook": {"url": url, "headers": {"X-Firecrawl-Signature": "x"}}}),
            400,
            "BAD_REQUEST",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "scrapeOptions": {"formats": ["summary"]}}),
            503,
            "SERVICE_UNAVAILABLE",
        ),
        (
            "/v2/crawl",
            json!({"url": url, "zeroDataRetention": true, "scrapeOptions": {"formats": ["screenshot"]}}),
            400,
            "BAD_REQUEST",
        ),
        (
            "/v2/batch/scrape",
            json!({"urls": [url, url, url]}),
            400,
            "BAD_REQUEST",
        ),
        (
            "/v2/crawl/params-preview",
            json!({"url": url, "prompt": "p"}),
            503,
            "SERVICE_UNAVAILABLE",
        ),
    ] {
        let (got, response) = app.post(path, body.clone()).await;
        assert_eq!(got.as_u16(), status, "{body} -> {response}");
        assert_eq!(response["code"], code, "{body}");
    }
    let (_, active) = app.get("/v2/crawl/active").await;
    assert_eq!(active["crawls"], json!([]));
    app.shut_down().await;
}

#[tokio::test]
async fn a_crawl_survives_a_killed_server_without_losing_or_repeating_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let site = site(Duration::from_millis(100), hits()).await;
    let mut config = test_config(&[site.port()]);
    config.storage.job_lease_secs = 1;
    let first = App::start(config.clone(), Store::open_path(&path).await.unwrap()).await;
    let id = first
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip", "maxConcurrency": 2}),
        )
        .await;
    let status_path = format!("/v2/crawl/{id}");
    loop {
        let (_, body) = first.get(&status_path).await;
        if body["completed"].as_u64().unwrap() >= 2 {
            assert_eq!(body["status"], "scraping");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Killed: no shutdown, no release, items left leased.
    first.task.abort();
    let _ = first.task.await;
    drop((first.router, first.state));

    let second = App::start(config, Store::open_path(&path).await.unwrap()).await;
    let body = second.wait(&status_path).await;
    assert_eq!(body["status"], "completed", "{body}");
    assert_eq!(titles(&body["data"]), ALL);
    second.shut_down().await;
}

#[tokio::test]
async fn graceful_shutdown_hands_running_jobs_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let hits = hits();
    let site = site(Duration::from_millis(150), hits.clone()).await;
    let config = test_config(&[site.port()]);
    let first = App::start(config.clone(), Store::open_path(&path).await.unwrap()).await;
    let id = first
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip", "maxConcurrency": 1}),
        )
        .await;
    while hits.total.load(Ordering::SeqCst) < 3 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    first.shut_down().await;
    // The default 300 s lease would block a restart if the job had not been released.
    let second = App::start(config, Store::open_path(&path).await.unwrap()).await;
    let body = second.wait(&format!("/v2/crawl/{id}")).await;
    assert_eq!(titles(&body["data"]), ALL);
    second.shut_down().await;
}

#[tokio::test]
async fn webhooks_are_signed_ordered_by_lifecycle_and_match_the_contract() {
    let site = site(Duration::ZERO, hits()).await;
    let receiver = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&receiver)
        .await;
    let port = receiver.address().port();
    let mut config = test_config(&[site.port(), port]);
    config.storage.webhook_secret = "s3cret".into();
    let app = App::new(config).await;
    let id = app
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/c").as_str(), "sitemap": "skip",
                   "webhook": {"url": format!("http://127.0.0.1:{port}/hook"),
                               "headers": {"x-token": "t"}, "metadata": {"job": "j1"}}}),
        )
        .await;
    app.wait(&format!("/v2/crawl/{id}")).await;
    let mut requests = Vec::new();
    for _ in 0..200 {
        requests = receiver.received_requests().await.unwrap();
        if requests.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut types = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for request in &requests {
        let signature = request.headers["x-firecrawl-signature"].to_str().unwrap();
        assert_eq!(signature, sign_payload(b"s3cret", &request.body));
        assert_eq!(request.headers["x-token"], "t");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["success"], true);
        assert_eq!(body["id"], id);
        assert_eq!(body["metadata"], json!({"job": "j1"}));
        if body["type"] == "crawl.page" {
            assert_eq!(body["data"][0]["metadata"]["title"], "c");
        } else {
            assert_eq!(body["data"], json!([]));
        }
        types.insert(body["type"].as_str().unwrap().to_string());
        ids.insert(body["webhookId"].as_str().unwrap().to_string());
    }
    assert_eq!(requests.len(), 3);
    assert_eq!(ids.len(), 3);
    assert_eq!(
        types.into_iter().collect::<Vec<_>>(),
        ["crawl.completed", "crawl.page", "crawl.started"]
    );
    app.shut_down().await;
}

#[tokio::test]
async fn zero_data_retention_crawls_are_pollable_and_then_gone() {
    let site = site(Duration::ZERO, hits()).await;
    let receiver = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&receiver)
        .await;
    let port = receiver.address().port();
    let app = App::new(test_config(&[site.port(), port])).await;
    let id = app
        .submit(
            "/v2/crawl",
            json!({"url": site.url("/docs/").as_str(), "sitemap": "skip",
                   "zeroDataRetention": true,
                   "webhook": {"url": format!("http://127.0.0.1:{port}/"), "events": ["page"]}}),
        )
        .await;
    let path = format!("/v2/crawl/{id}");
    let body = app.wait(&path).await;
    assert_eq!(titles(&body["data"]), ALL);
    // The same cursor again returns the same page.
    assert_eq!(app.get(&path).await.1["data"], body["data"]);
    let (_, rest) = app.get(&format!("{path}?skip=3")).await;
    assert_eq!(rest["data"].as_array().unwrap().len(), 4);
    let (status, gone) = app.get(&path).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(gone["details"]["reason"], "zdr_expired");
    // Nothing reaches the URL inventory, and webhooks carry no content.
    let (_, map) = app
        .post(
            "/v2/map",
            json!({"url": site.url("/blog").as_str(), "sitemap": "skip", "search": "deep"}),
        )
        .await;
    assert_eq!(map["links"], json!([]));
    for _ in 0..200 {
        if receiver.received_requests().await.unwrap().len() >= 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for request in receiver.received_requests().await.unwrap() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["data"], json!([]), "no content under ZDR");
    }
    app.shut_down().await;
}

#[tokio::test]
async fn an_oversized_page_is_reduced_and_the_cursor_moves_past_it() {
    let big = "word ".repeat(1_300_000);
    let router = Router::new()
        .route("/big", get(move || async move { big }))
        .route("/small", get(|| async { page("small", &[]) }));
    let site = FixtureServer::start(router).await;
    let app = App::new(test_config(&[site.port()])).await;
    let id = app
        .submit(
            "/v2/batch/scrape",
            json!({"urls": [site.url("/big").as_str(), site.url("/small").as_str()],
                   "formats": ["markdown", "rawHtml"]}),
        )
        .await;
    let mut path = format!("/v2/batch/scrape/{id}");
    app.wait(&path).await;
    let mut items = Vec::new();
    loop {
        let (_, body) = app.get(&path).await;
        items.extend(body["data"].as_array().unwrap().clone());
        let Some(next) = body["next"].as_str() else {
            break;
        };
        path = next
            .strip_prefix(&app.state.config.server.public_base_url)
            .unwrap()
            .to_string();
    }
    assert_eq!(items.len(), 2);
    let reduced: Vec<_> = items
        .iter()
        .filter(|i| {
            i["warning"]
                .as_str()
                .is_some_and(|w| w.contains("result size limit"))
        })
        .collect();
    assert_eq!(reduced.len(), 1);
    app.shut_down().await;
}

#[tokio::test]
async fn batch_scrape_options_apply_to_every_url() {
    let site = site(Duration::ZERO, hits()).await;
    let app = App::new(test_config(&[site.port()])).await;
    let id = app
        .submit(
            "/v2/batch/scrape",
            json!({"urls": [site.url("/docs/a").as_str(), site.url("/docs/b").as_str()],
                   "formats": ["markdown", "html", "rawHtml", "links", "rawBase64"],
                   "onlyMainContent": false, "excludeTags": ["h1"], "maxConcurrency": 1}),
        )
        .await;
    let body = app.wait(&format!("/v2/batch/scrape/{id}")).await;
    assert_conforms("GET", "/batch/scrape/{id}", 200, &body);
    assert_eq!(body["completed"], 2);
    for doc in body["data"].as_array().unwrap() {
        assert!(doc["rawHtml"].as_str().unwrap().contains("<h1>"));
        assert!(!doc["html"].as_str().unwrap().contains("<h1>"));
        assert!(doc["rawBase64"].is_string() && doc["links"].is_array());
        assert!(doc["markdown"].as_str().unwrap().contains("Body of"));
    }
    app.shut_down().await;
}
