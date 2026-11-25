//! Crawl `prompt`, `POST /v2/crawl/params-preview`, the ZDR approval ledger, and what a
//! disconnected client or the metrics endpoint sees of model calls (PROMPT.md M11).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::get;
use fc_core::ErrorCode;
use fc_core::config::Config;
use fc_llm::testing::ScriptedLlm;
use fc_server::{admin_router, describe_zdr, load_llm, reassert_zdr};
use fc_store::Store;
use fc_testkit::{FixtureServer, as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use support::{App, Gate, Setup};
use tower::ServiceExt as _;

async fn site() -> FixtureServer {
    site_linking_to("").await
}

/// A site whose start page also links to `extra`.
async fn site_linking_to(extra: &str) -> FixtureServer {
    let extra = format!("<a href=\"{extra}\">extra</a>");
    let link = |path: &'static str| format!("<a href=\"{path}\">{path}</a>");
    let doc = move |links: String| {
        get(move || async move { Html(format!("<html><body><main>{links}</main></body></html>")) })
    };
    FixtureServer::start(
        Router::new()
            .route(
                "/",
                doc([link("/blog/a"), link("/blog/b"), link("/shop/x"), extra].concat()),
            )
            .route("/blog/a", doc(link("/blog/b")))
            .route("/blog/b", doc(String::new()))
            .route("/shop/x", doc(String::new())),
    )
    .await
}

async fn app(site: &FixtureServer, llm: &ScriptedLlm) -> App {
    Setup::new(test_config(&[site.port()]), Arc::new(llm.clone()))
        .start()
        .await
}

fn urls(body: &Value) -> Vec<String> {
    let mut out: Vec<String> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let url = d["metadata"]["url"].as_str().unwrap();
            url::Url::parse(url).unwrap().path().to_string()
        })
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn preview_returns_generated_options_and_conforms() {
    let site = site().await;
    let llm = ScriptedLlm::new().reply(
        r#"{"includePaths": ["^/blog/.*"], "limit": 7, "maxDiscoveryDepth": 2, "delay": 1.5,
            "sitemap": "skip", "ignoreQueryParameters": true, "allowExternalLinks": true}"#,
    );
    let app = app(&site, &llm).await;
    let (status, body) = app
        .post(
            "/v2/crawl/params-preview",
            json!({"url": "https://a.example/docs", "prompt": "only the blog, 7 pages"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/crawl/params-preview", 200, &body);
    assert_eq!(
        body["data"],
        json!({"url": "https://a.example/docs",
               "includePaths": ["^/blog/.*", "^/docs$"], "maxDiscoveryDepth": 2,
               "sitemap": "skip", "ignoreQueryParameters": true, "delay": 1500, "limit": 7})
    );
    // Options that widen the crawl appear when the prompt asks for them.
    llm.push_reply(
        r#"{"excludePaths": ["^/tags"], "crawlEntireDomain": true, "allowExternalLinks": true,
            "allowSubdomains": true}"#,
    );
    let (_, wide) = app
        .post(
            "/v2/crawl/params-preview",
            json!({"url": "https://a.example/docs",
                   "prompt": "the entire domain, subdomains and external links"}),
        )
        .await;
    assert_conforms("POST", "/crawl/params-preview", 200, &wide);
    assert_eq!(
        wide["data"],
        json!({"url": "https://a.example/docs", "excludePaths": ["^/tags"],
               "crawlEntireDomain": true, "allowExternalLinks": true, "allowSubdomains": true})
    );
    // The prompt and URL are delimited data; nothing was fetched and no job exists.
    assert!(
        llm.transcript()
            .contains("<<<UNTRUSTED_CRAWLREQUEST_BEGIN ")
    );
    assert_eq!(app.get("/v2/crawl/active").await.1["crawls"], json!([]));
    app.shut_down().await;
}

#[tokio::test]
async fn preview_reports_its_documented_errors() {
    let site = site().await;
    let llm = ScriptedLlm::new().when("translate a user's description", "not json");
    let app = app(&site, &llm).await;
    for (body, status) in [
        (json!({"prompt": "p"}), 400),
        (json!({"url": "https://a.example"}), 400),
        (json!({"url": "https://a.example", "prompt": " "}), 400),
        (
            json!({"url": "https://a.example", "prompt": "p".repeat(10_001)}),
            400,
        ),
        (json!({"url": "https://a.example", "prompt": "p"}), 500),
    ] {
        let (got, response) = app.post("/v2/crawl/params-preview", body).await;
        assert_eq!(got.as_u16(), status, "{response}");
        assert_conforms("POST", "/crawl/params-preview", status, &response);
        if status == 500 {
            assert_eq!(
                response["error"],
                "Failed to process natural language prompt"
            );
        }
    }
    app.shut_down().await;
    let app = Setup::without_llm(test_config(&[site.port()]))
        .start()
        .await;
    for path in ["/v2/crawl/params-preview", "/v2/crawl"] {
        let (status, body) = app
            .post(path, json!({"url": site.url("/").as_str(), "prompt": "p"}))
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert_eq!(body["details"]["feature"], "prompt");
    }
    app.shut_down().await;
}

#[tokio::test]
async fn a_crawl_prompt_narrows_the_crawl_and_is_stored_with_the_job() {
    let site = site().await;
    let llm = ScriptedLlm::new().reply(r#"{"includePaths": ["^/blog/.*"], "sitemap": "skip"}"#);
    let app = app(&site, &llm).await;
    let (status, started) = app
        .post(
            "/v2/crawl",
            json!({"url": site.url("/").as_str(), "prompt": "only blog posts"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let id = started["id"].as_str().unwrap();
    let body = app.wait(&format!("/v2/crawl/{id}")).await;
    assert_eq!(urls(&body), ["/", "/blog/a", "/blog/b"]);
    assert_eq!(site.hits("/shop/x"), 0);
    assert_eq!(llm.requests().len(), 1, "derived once, at submission");
    app.shut_down().await;
}

#[tokio::test]
async fn explicit_fields_override_derived_ones_and_the_model_cannot_widen_scope() {
    let other = site().await;
    let site = site_linking_to(other.url("/blog/b").as_str()).await;
    let llm = ScriptedLlm::new().when(
        "translate a user's description",
        r#"{"includePaths": ["^/blog/.*"], "limit": 50, "allowExternalLinks": true,
            "allowSubdomains": true, "crawlEntireDomain": true, "sitemap": "skip"}"#,
    );
    let app = Setup::new(
        test_config(&[site.port(), other.port()]),
        Arc::new(llm.clone()),
    )
    .start()
    .await;
    let start = site.url("/").to_string();
    let body = app
        .run(
            "/v2/crawl",
            json!({"url": start, "prompt": "the shop pages", "limit": 2,
                   "includePaths": ["^/shop/.*", "^/$"]}),
        )
        .await;
    assert_eq!(urls(&body), ["/", "/shop/x"]);
    // The prompt never asked for a wider scope, so the model's flags were dropped.
    let body = app
        .run(
            "/v2/crawl",
            json!({"url": start, "prompt": "the blog posts"}),
        )
        .await;
    assert_eq!(urls(&body), ["/", "/blog/a", "/blog/b"]);
    assert_eq!(other.hits("/blog/b"), 0, "an external page was fetched");
    // The caller's own words do allow it.
    let body = app
        .run(
            "/v2/crawl",
            json!({"url": start, "prompt": "the blog, and follow external links"}),
        )
        .await;
    assert_eq!(urls(&body), ["/", "/blog/a", "/blog/b", "/blog/b"]);
    assert_eq!(other.hits("/blog/b"), 1);
    // Robots and egress rules apply to derived crawls as to any other.
    let (status, _) = app
        .post(
            "/v2/crawl",
            json!({"url": "http://169.254.169.254/", "prompt": "everything"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    app.shut_down().await;
}

#[tokio::test]
async fn a_zdr_crawl_prompt_needs_an_approved_endpoint() {
    let site = site().await;
    let llm = ScriptedLlm::new().reply(r#"{"sitemap": "skip"}"#);
    let app = app(&site, &llm).await;
    let body = json!({"url": site.url("/").as_str(), "prompt": "p", "zeroDataRetention": true});
    let (status, response) = app.post("/v2/crawl", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["details"]["code"], "zdr_endpoint_not_approved");
    assert!(llm.requests().is_empty(), "the prompt was not sent");
    app.shut_down().await;
}

/// The whole approval lifecycle over a persisted ledger: approved, lost on either change,
/// lost across restarts, and re-asserted.
#[tokio::test]
async fn zdr_approval_survives_restarts_and_is_lost_when_the_endpoint_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let mut config = Config::default();
    config.llm.enabled = true;
    config.llm.base_url = "http://llm.internal:11434/v1".into();
    config.llm.model = "one".into();
    config.llm.zdr_safe = true;
    let approved = async |config: &Config| {
        let store = Store::open_path(&path).await.unwrap();
        let llm = load_llm(config, &store).await.unwrap().unwrap();
        llm.require_zdr(&llm.endpoint()).is_ok()
    };
    assert!(approved(&config).await, "a fresh assertion");
    assert!(approved(&config).await, "still the same endpoint");
    for change in [
        (|c: &mut Config| c.llm.model = "two".into()) as fn(&mut Config),
        |c: &mut Config| c.llm.base_url = "http://elsewhere:11434/v1".into(),
    ] {
        let mut changed = config.clone();
        change(&mut changed);
        assert!(!approved(&changed).await);
        assert!(!approved(&changed).await, "still lost after a restart");
    }
    assert!(approved(&config).await, "the approved endpoint is back");

    config.llm.model = "two".into();
    let store = Store::open_path(&path).await.unwrap();
    let error = reassert_zdr(&config, &store, Some("llm.embeddings"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BadRequest);
    assert!(!approved(&config).await);
    let reports = reassert_zdr(&config, &store, Some("llm")).await.unwrap();
    assert!(describe_zdr(&reports[0]).contains("ZDR approved"));
    assert!(approved(&config).await);
    // Without `zdr_safe`, re-asserting does nothing.
    config.llm.zdr_safe = false;
    assert!(reassert_zdr(&config, &store, Some("llm")).await.is_err());
    assert!(!approved(&config).await);
    // A corrupt ledger is an error, never a fresh approval.
    config.llm.zdr_safe = true;
    store
        .set_operator_state("llm.zdr_approvals", "{broken")
        .await
        .unwrap();
    assert!(load_llm(&config, &store).await.is_err());
}

#[tokio::test]
async fn a_disconnected_client_stops_its_model_calls() {
    let site = site().await;
    let gate = Gate::closed("a summary");
    let app = Setup::new(test_config(&[site.port()]), gate.clone())
        .start()
        .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = app.router.clone();
    let server = tokio::spawn(async move { axum::serve(listener, service).await });
    for (path, body) in [
        (
            "/v2/scrape",
            json!({"url": site.url("/blog/a").as_str(), "formats": ["summary"]}),
        ),
        (
            "/v2/crawl/params-preview",
            json!({"url": site.url("/").as_str(), "prompt": "p"}),
        ),
    ] {
        let request = tokio::spawn(
            reqwest::Client::new()
                .post(format!("http://{address}{path}"))
                .json(&body)
                .send(),
        );
        gate.entered().await;
        request.abort();
        for _ in 0..200 {
            if gate.active() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(gate.active(), 0, "{path}");
    }
    server.abort();
    app.shut_down().await;
}

#[tokio::test]
async fn metrics_report_model_usage() {
    let site = site().await;
    let llm = ScriptedLlm::new().reply("A summary.");
    let app = app(&site, &llm).await;
    let (status, _) = app
        .post(
            "/v2/scrape",
            json!({"url": site.url("/blog/a").as_str(), "formats": ["summary"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let response = as_client(admin_router(app.state.clone()))
        .oneshot(
            axum::http::Request::get("/metrics")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("ferrocrawl_llm_requests_total 1"), "{text}");
    assert!(text.contains("ferrocrawl_llm_in_flight 0"), "{text}");
    assert!(!text.contains("ferrocrawl_llm_tokens_total{kind=\"prompt\"} 0"));
    app.shut_down().await;
}
