//! Route tests: every response is validated against the pinned contract (upstream operations)
//! or a local contract (`spec/local/`), per PROMPT.md M5.
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use fc_core::SystemClock;
use fc_core::config::{ApiKeyConfig, Config};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_server::{AppState, admin_router, router};
use fc_store::Store;
use fc_testkit::{
    Contract, FixtureServer, as_client, assert_conforms, assert_conforms_local, test_config,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PAGE: &str = "<html><head><title>T</title></head><body><main><h1>T</h1><p>Body text here.</p></main></body></html>";

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

async fn fixture() -> FixtureServer {
    FixtureServer::start(Router::new().route("/page", get(|| async { axum::response::Html(PAGE) })))
        .await
}

async fn app(mut config: Config, keys: &[(&str, &str)]) -> (Router, AppState) {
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
    let scraper = Scraper::new(config.clone(), fetcher, robots, None);
    let state = AppState::new(
        config,
        scraper,
        Store::in_memory().await.unwrap(),
        Arc::new(SystemClock),
    );
    (as_client(router(state.clone())), state)
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(k) = key {
        req = req.header("authorization", format!("Bearer {k}"));
    }
    let body = match body {
        Some(v) => {
            req = req.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn scrape_then_fetch_by_job_id() {
    let s = fixture().await;
    let (app, _) = app(test_config(&[s.port()]), &[]).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v2/scrape",
        None,
        Some(json!({"url": s.url("/page").as_str()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/scrape", 200, &body);
    assert!(
        body["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Body text here.")
    );
    let id = body["data"]["metadata"]["scrapeId"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, again) = call(&app, "GET", &format!("/v2/scrape/{id}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms("GET", "/scrape/{jobId}", 200, &again);
    assert_eq!(again["data"], body["data"]);
}

#[tokio::test]
async fn auth_is_required_when_keys_are_configured() {
    let s = fixture().await;
    let (app, _) = app(test_config(&[s.port()]), &[("alice", "fc-alice")]).await;
    let req = json!({"url": s.url("/page").as_str()});
    for key in [None, Some("fc-wrong")] {
        let (status, body) = call(&app, "POST", "/v2/scrape", key, Some(req.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");
        assert_eq!(body["success"], false);
    }
    assert_eq!(s.hits("/page"), 0);
    let (status, _) = call(&app, "POST", "/v2/scrape", Some("fc-alice"), Some(req)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn another_principals_job_is_not_found() {
    let s = fixture().await;
    let (app, _) = app(
        test_config(&[s.port()]),
        &[("alice", "fc-alice"), ("bob", "fc-bob")],
    )
    .await;
    let (_, body) = call(
        &app,
        "POST",
        "/v2/scrape",
        Some("fc-alice"),
        Some(json!({"url": s.url("/page").as_str()})),
    )
    .await;
    let id = body["data"]["metadata"]["scrapeId"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/v2/scrape/{id}");
    assert_eq!(
        call(&app, "GET", &path, Some("fc-alice"), None).await.0,
        StatusCode::OK
    );
    let (status, foreign) = call(&app, "GET", &path, Some("fc-bob"), None).await;
    let (_, unknown) = call(
        &app,
        "GET",
        "/v2/scrape/019a0000-0000-7000-8000-000000000001",
        Some("fc-bob"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        foreign, unknown,
        "foreign and unknown IDs must be indistinguishable"
    );
}

#[tokio::test]
async fn zero_data_retention_scrapes_are_not_retrievable() {
    let s = fixture().await;
    let (app, _) = app(test_config(&[s.port()]), &[]).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v2/scrape",
        None,
        Some(json!({"url": s.url("/page").as_str(), "zeroDataRetention": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id = body["data"]["metadata"]["scrapeId"].as_str().unwrap();
    assert_eq!(
        call(&app, "GET", &format!("/v2/scrape/{id}"), None, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn errors_use_the_documented_shape_and_codes() {
    let s = fixture().await;
    let (app, _) = app(Config::default(), &[]).await;
    let cases = [
        (
            json!({"url": s.url("/page").as_str()}),
            StatusCode::FORBIDDEN,
            "URL_BLOCKED",
        ),
        (
            json!({"formats": ["markdown"]}),
            StatusCode::BAD_REQUEST,
            "INVALID_URL",
        ),
        (
            json!({"url": "https://example.com", "formats": ["nope"]}),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        ),
        (
            json!({"url": "https://example.com", "formats": ["summary"]}),
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
        ),
    ];
    for (req, expected, code) in cases {
        let (status, body) = call(&app, "POST", "/v2/scrape", None, Some(req)).await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(body["code"], code);
        if matches!(status.as_u16(), 400 | 403) {
            assert_conforms("POST", "/scrape", status.as_u16(), &body);
        }
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v2/scrape")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let (status, _) = call(&app, "GET", "/v2/scrape/not-a-uuid", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unbuilt_endpoints_say_so_and_unknown_paths_are_404() {
    let (app, _) = app(Config::default(), &[]).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v2/not-built-yet",
        None,
        Some(json!({"query": "rust"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["code"], "FEATURE_NOT_IMPLEMENTED");
    let (status, body) = call(&app, "GET", "/nope", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "NOT_FOUND");
}

#[tokio::test]
async fn health_endpoints_conform_to_local_contracts_and_need_no_auth() {
    let (app, state) = app(Config::default(), &[("alice", "fc-alice")]).await;
    for path in ["/livez", "/health"] {
        let (status, body) = call(&app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_conforms_local("livez", &body);
    }
    let (status, body) = call(&app, "GET", "/readyz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms_local("readyz", &body);
    assert_eq!(body["checks"]["llm"], "disabled");

    // Metrics exist only on the admin router, with route templates as labels.
    assert_eq!(
        call(&app, "GET", "/metrics", Some("fc-alice"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let _ = call(
        &app,
        "GET",
        "/v2/scrape/019a0000-0000-7000-8000-000000000001",
        Some("fc-alice"),
        None,
    )
    .await;
    let response = as_client(admin_router(state))
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let text = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        text.contains("route=\"/v2/scrape/{job_id}\",status=\"404\""),
        "{text}"
    );
    assert!(
        text.contains("ferrocrawl_jobs{state=\"queued\"} 0\nferrocrawl_jobs{state=\"running\"} 0"),
        "{text}"
    );
    assert!(
        !text.contains("019a0000"),
        "concrete IDs must not appear in labels: {text}"
    );
}

#[tokio::test]
async fn rate_limit_returns_429_with_retry_after() {
    let mut config = Config::default();
    config.server.rate_limit_per_minute = 2;
    let (app, _) = app(config, &[]).await;
    let path = "/v2/scrape/019a0000-0000-7000-8000-000000000001";
    assert_eq!(
        call(&app, "GET", path, None, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "GET", path, None, None).await.0,
        StatusCode::NOT_FOUND
    );
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get("retry-after").unwrap(), "60");
    // Health checks are never rate limited.
    assert_eq!(
        call(&app, "GET", "/livez", None, None).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn oversized_bodies_are_rejected() {
    let mut config = Config::default();
    config.server.max_body_bytes = 64;
    let (app, _) = app(config, &[]).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v2/scrape",
        None,
        Some(json!({"url": "https://example.com", "pad": "x".repeat(500)})),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "PAYLOAD_TOO_LARGE");
}

/// Route coverage (PROMPT.md M0a): every pinned operation must be served. Ignored until M21;
/// meanwhile the companion test below keeps the served list honest.
#[test]
#[ignore = "full route coverage is the M21 gate"]
fn routes_cover_every_pinned_operation() {
    let missing = unserved_operations();
    assert!(
        missing.is_empty(),
        "{} operations not served:\n{}",
        missing.len(),
        missing.join("\n")
    );
}

fn unserved_operations() -> Vec<String> {
    let mut missing = Vec::new();
    for (version, contract) in [("/v2", Contract::v2()), ("/v1", Contract::v1())] {
        for (path, item) in contract.spec()["paths"].as_object().unwrap() {
            for method in item.as_object().unwrap().keys() {
                if !matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                    continue;
                }
                let op = (method.to_uppercase(), format!("{version}{path}"));
                if !fc_server::SERVED_OPERATIONS
                    .iter()
                    .any(|(m, p)| *m == op.0 && *p == op.1)
                {
                    missing.push(format!("{} {}", op.0, op.1));
                }
            }
        }
    }
    missing
}

#[test]
fn served_operations_exist_in_the_pinned_contract() {
    let missing = unserved_operations();
    let total = 80;
    assert_eq!(
        missing.len(),
        total - fc_server::SERVED_OPERATIONS.len(),
        "a served operation is not in the contract"
    );
}

#[tokio::test]
async fn map_route_conforms_and_applies_discovery_options() {
    let site = FixtureServer::start(Router::new()
        .route("/start", get(|| async { axum::response::Html(
            "<html><head><title>Map Home</title></head><body><a href='/docs?a=1'>Docs</a><a href='/docs?a=2'>More</a><a href='https://elsewhere.test/out'>External</a></body></html>"
        ) }))
        .route("/sitemap.xml", get(|headers: axum::http::HeaderMap| async move { format!("<urlset><url><loc>http://{}/only</loc></url></urlset>", headers["host"].to_str().unwrap()) })))
        .await;
    let (app, _) = app(test_config(&[site.port()]), &[]).await;
    let url = site.url("/start");
    for (options, paths) in [
        (json!({"sitemap": "skip"}), vec!["/start", "/docs"]),
        (
            json!({"sitemap": "include"}),
            vec!["/start", "/docs", "/only"],
        ),
        (json!({"sitemap": "only"}), vec!["/only"]),
        (
            json!({"sitemap": "skip", "ignoreQueryParameters": false}),
            vec!["/start", "/docs?a=1", "/docs?a=2"],
        ),
        (
            json!({"sitemap": "skip", "search": "docs", "limit": 1}),
            vec!["/docs"],
        ),
    ] {
        let mut req = options;
        req["url"] = json!(url.as_str());
        let (status, body) = call(&app, "POST", "/v2/map", None, Some(req)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_conforms("POST", "/map", 200, &body);
        let urls: Vec<_> = body["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["url"].as_str().unwrap())
            .collect();
        let expected: Vec<_> = paths.iter().map(|p| site.url(p).to_string()).collect();
        assert_eq!(urls, expected);
    }
}

#[tokio::test]
async fn map_history_is_owned_and_sensitive_scrapes_leave_no_inventory() {
    use fc_crawl::PastUrlStore;
    let s = fixture().await;
    let (app, state) = app(
        test_config(&[s.port()]),
        &[("alice", "fc-alice"), ("bob", "fc-bob")],
    )
    .await;
    let url = s.url("/page");
    for options in [
        json!({"zeroDataRetention": true}),
        json!({"storeInCache": false}),
        json!({"headers": {"X-Secret": "private"}}),
    ] {
        let mut req = options;
        req["url"] = json!(url.as_str());
        let (status, body) = call(&app, "POST", "/v2/scrape", Some("fc-alice"), Some(req)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            state
                .past_urls
                .past_urls(&fc_core::PrincipalId::new("alice"), &url, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let (status, body) = call(
        &app,
        "POST",
        "/v2/scrape",
        Some("fc-alice"),
        Some(json!({"url": url.as_str()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = json!({"url": s.url("/missing").as_str(), "sitemap": "skip", "search": "page"});
    for (key, count) in [("fc-alice", 1), ("fc-bob", 0)] {
        let (status, body) = call(&app, "POST", "/v2/map", Some(key), Some(request.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["links"].as_array().unwrap().len(), count, "{body}");
        assert_conforms("POST", "/map", 200, &body);
    }
}

#[tokio::test]
async fn map_auth_policy_and_unsupported_options_fail_before_fetch() {
    let s = fixture().await;
    let (app, state) = app(test_config(&[s.port()]), &[("alice", "fc-alice")]).await;
    let request = json!({"url": s.url("/page").as_str()});
    assert_eq!(
        call(&app, "POST", "/v2/map", None, Some(request.clone()))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for option in ["auditMetadata", "threatProtection"] {
        let mut req = request.clone();
        req[option] = json!({});
        assert_eq!(
            call(&app, "POST", "/v2/map", Some("fc-alice"), Some(req))
                .await
                .0,
            StatusCode::NOT_IMPLEMENTED
        );
    }
    let (_, body) = call(
        &app,
        "POST",
        "/v2/map",
        Some("fc-alice"),
        Some(json!({"url": "http://169.254.169.254/"})),
    )
    .await;
    assert_eq!(body["code"], "URL_BLOCKED");
    state.shutdown.cancel();
    let (status, _) = call(&app, "POST", "/v2/map", Some("fc-alice"), Some(request)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(s.hits("/page"), 0);
    assert_eq!(s.hits("/robots.txt"), 0);
}

#[tokio::test]
async fn map_search_filters_history_before_applying_the_limit() {
    use fc_crawl::{MapLink, PastUrlStore};
    let s = fixture().await;
    let (app, state) = app(test_config(&[s.port()]), &[]).await;
    state
        .past_urls
        .record(
            &fc_core::PrincipalId::local(),
            &[
                MapLink::new(s.url("/old").as_str()),
                MapLink::new(s.url("/needle").as_str()),
            ],
        )
        .await
        .unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/v2/map",
        None,
        Some(json!({
            "url": s.url("/missing").as_str(), "sitemap": "skip", "search": "needle", "limit": 1
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["links"][0]["url"], s.url("/needle").as_str());
}
