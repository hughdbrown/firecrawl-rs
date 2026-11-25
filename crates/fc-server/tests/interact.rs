//! Interact routes over a scripted browser, sandbox, model and clock. Every successful response
//! is validated against the pinned contract (`PROMPT.md` M12).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Html;
use axum::routing::get;
use fc_browser::{FakeBackend, FakePage};
use fc_core::config::Config;
use fc_core::sandbox::{CodeLanguage, CodeOutput, SandboxDialer, SandboxService, SandboxStream};
use fc_core::{FcError, FcResult};
use fc_interact::testing::{FakeSandbox, Script, TestClock};
use fc_interact::{InteractParts, InteractService};
use fc_llm::testing::ScriptedLlm;
use fc_llm::{ApprovalLedger, LlmRuntime, ZdrApprovals};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_search::SearchEngine;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{FixtureServer, as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use support::with_keys;
use tower::ServiceExt as _;

const PAGE: &str = "<html><head><title>Shop</title></head><body><main><h1>Shop</h1>\
<p>Three rings are on sale today.</p></main></body></html>";
const UNKNOWN: &str = "019a0000-0000-7000-8000-000000000001";

#[derive(Debug)]
struct NoEgress;

#[async_trait::async_trait]
impl SandboxDialer for NoEgress {
    async fn dial(&self, _: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
        Err(FcError::internal("no egress in this test"))
    }
}

struct App {
    router: Router,
    state: AppState,
    service: InteractService,
    clock: Arc<TestClock>,
    backend: Arc<FakeBackend>,
    sandbox: FakeSandbox,
    _blobs: tempfile::TempDir,
}

async fn site() -> FixtureServer {
    FixtureServer::start(
        Router::new()
            .route(
                "/page",
                get(|| async { ([(header::SET_COOKIE, "sid=42")], Html(PAGE)) }),
            )
            .route("/private/page", get(|| async { Html(PAGE) }))
            .route(
                "/robots.txt",
                get(|| async { "User-agent: *\nDisallow: /private/\n" }),
            ),
    )
    .await
}

/// A server whose browser hands out `pages` in order.
async fn app(mut config: Config, pages: Vec<FakePage>, llm: Option<&ScriptedLlm>) -> App {
    let blobs = tempfile::tempdir().unwrap();
    config.storage.blob_dir = blobs.path().display().to_string();
    config.llm.model = "m".into();
    let store = Store::in_memory().await.unwrap();
    let clock = Arc::new(TestClock::default());
    let backend = Arc::new(FakeBackend::new(pages));
    let sandbox = FakeSandbox::default();
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let config = Arc::new(config);
    let llm = llm.map(|llm| {
        let approvals = ZdrApprovals::load(&config.llm, &ApprovalLedger::default()).approvals;
        LlmRuntime::with_client(&config, approvals, Arc::new(llm.clone()))
    });
    let service = InteractService::new(InteractParts {
        config: config.clone(),
        store: store.clone(),
        clock: clock.clone(),
        browser: backend.clone(),
        sandbox: Arc::new(sandbox.clone()),
        egress: Arc::new(NoEgress),
        llm,
        replay_secret: "secret".into(),
        serves_urls: true,
    })
    .unwrap();
    let scraper = Scraper::new(config.clone(), fetcher, robots, None)
        .with_browser(service.backend())
        .with_retention(service.retention());
    let search = SearchEngine::from_config(&config, &scraper.fetcher(), clock.clone()).unwrap();
    let state = AppState::new(config, scraper, store, clock.clone())
        .with_search(search)
        .with_interact(service.clone());
    App {
        router: as_client(router(state.clone())),
        state,
        service,
        clock,
        backend,
        sandbox,
        _blobs: blobs,
    }
}

fn page() -> (FakePage, Arc<Mutex<Vec<String>>>) {
    let page = FakePage::with_html(PAGE);
    let log = page.log.clone();
    (page, log)
}

impl App {
    async fn raw(&self, verb: &str, path: &str, key: &str, body: &Value) -> (StatusCode, String) {
        let mut request = Request::builder().method(verb).uri(path);
        if !key.is_empty() {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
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
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn send(&self, verb: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
        let (status, text) = self.raw(verb, path, key, &body).await;
        (
            status.as_u16(),
            serde_json::from_str(&text).unwrap_or_default(),
        )
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send("POST", path, "", body).await
    }

    async fn scrape(&self, key: &str, body: Value) -> String {
        let (status, body) = self.send("POST", "/v2/scrape", key, body).await;
        assert_eq!(status, 200, "{body}");
        body["data"]["metadata"]["scrapeId"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn interact_path(scrape: &str) -> String {
    format!("/v2/scrape/{scrape}/interact")
}

#[tokio::test]
async fn a_scrape_is_continued_with_code_and_stopped() {
    let site = site().await;
    let (first, log) = page();
    let mut app = app(test_config(&[site.port()]), vec![first], None).await;
    app.sandbox = app.sandbox.script([Script::Output(CodeOutput {
        stdout: "out".into(),
        stderr: "err".into(),
        result: Some("Shop".into()),
        exit_code: Some(0),
        ..CodeOutput::default()
    })]);
    let scrape = app
        .scrape(
            "",
            json!({"url": site.url("/page").as_str(), "waitFor": 10}),
        )
        .await;
    let path = interact_path(&scrape);
    let body = json!({"code": "await page.title()", "language": "python", "timeout": 9,
                      "origin": "test"});
    let (status, out) = app.post(&path, body).await;
    assert_eq!(status, 200, "{out}");
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &out);
    let kept = [
        "success", "stdout", "result", "stderr", "exitCode", "killed", "error",
    ]
    .map(|field| out[field].clone());
    assert_eq!(
        json!(kept),
        json!([true, "out", "Shop", "err", 0, false, null])
    );
    assert!(out.get("output").is_none(), "only with a prompt");
    assert!(out["cdpUrl"].as_str().unwrap().starts_with("ws://"));
    let run = &app.sandbox.runs()[0];
    assert_eq!(run.language, CodeLanguage::Python);
    assert_eq!(run.timeout, Duration::from_secs(9));
    assert!(
        !log.lock().unwrap().contains(&"close".to_string()),
        "the scrape's own page is the session"
    );

    let (status, stopped) = app.send("DELETE", &path, "", Value::Null).await;
    assert_eq!((status, &stopped), (200, &json!({"success": true})));
    assert_conforms("DELETE", "/scrape/{jobId}/interact", 200, &stopped);
    let (status, again) = app.send("DELETE", &path, "", Value::Null).await;
    assert_eq!(status, 404);
    assert_eq!(again["error"], "Browser session not found.");
    assert_conforms("DELETE", "/scrape/{jobId}/interact", 404, &again);
}

#[tokio::test]
async fn a_prompt_answers_with_output_and_code_that_fails_is_a_result() {
    let site = site().await;
    let (first, _) = page();
    first.eval_queue.lock().unwrap().push_back(Ok(json!({
        "url": "https://shop.test/", "title": "Shop", "text": "12 EUR", "elements": []
    })));
    let llm = ScriptedLlm::new().reply(r#"{"action":"done","answer":"12 EUR"}"#);
    let mut app = app(test_config(&[site.port()]), vec![first], Some(&llm)).await;
    app.sandbox = app.sandbox.script([
        Script::Output(CodeOutput {
            exit_code: Some(1),
            error: Some("boom".into()),
            ..CodeOutput::default()
        }),
        Script::Output(CodeOutput {
            killed: true,
            error: Some("Execution timed out after 1 seconds".into()),
            ..CodeOutput::default()
        }),
    ]);
    let scrape = app
        .scrape("", json!({"url": site.url("/page").as_str()}))
        .await;
    let path = interact_path(&scrape);
    let (status, out) = app
        .post(&path, json!({"prompt": "price?", "language": "node"}))
        .await;
    assert_eq!(status, 200, "{out}");
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &out);
    assert_eq!(out["output"], "12 EUR");
    assert_eq!(
        (&out["success"], &out["exitCode"]),
        (&json!(true), &json!(0))
    );

    let (status, out) = app.post(&path, json!({"code": "throw 1"})).await;
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &out);
    assert_eq!(
        (status, &out["success"], &out["error"]),
        (200, &json!(false), &json!("boom"))
    );
    let (_, out) = app
        .post(&path, json!({"code": "for(;;){}", "timeout": 1}))
        .await;
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &out);
    assert_eq!(
        (&out["killed"], &out["exitCode"]),
        (&json!(true), &Value::Null)
    );
}

#[tokio::test]
async fn standalone_sessions_work_under_the_spec_s_and_the_sdks_names() {
    for base in ["/v2/interact", "/v2/browser"] {
        let (first, _) = page();
        let mut app = app(test_config(&[]), vec![first], None).await;
        app.sandbox = app.sandbox.stdout("hi");
        let body = json!({
            "ttl": 60, "activityTtl": 30, "streamWebView": true, "blockAds": false,
            "location": {"country": "de"}, "profile": {"name": "work", "saveChanges": false}
        });
        let (status, created) = app.post(base, body).await;
        assert_eq!(status, 200, "{created}");
        assert_conforms("POST", "/interact", 200, &created);
        let id = created["id"].as_str().unwrap();
        for field in [
            "cdpUrl",
            "liveViewUrl",
            "interactiveLiveViewUrl",
            "expiresAt",
        ] {
            assert!(created[field].is_string(), "{field}");
        }
        {
            let opened = app.backend.opened.lock().unwrap();
            let spec = &opened[0];
            assert!(!spec.block_ads);
            assert_eq!(spec.location.as_ref().unwrap().country, "DE");
            assert!(spec.accept_language.as_deref().unwrap().starts_with("de"));
            let profile = spec.profile.as_ref().unwrap();
            assert!(!profile.save_changes);
        }
        let (status, out) = app
            .post(
                &format!("{base}/{id}/execute"),
                json!({"code": "ls", "language": "bash"}),
            )
            .await;
        assert_eq!(status, 200, "{out}");
        assert_conforms("POST", "/interact/{sessionId}/execute", 200, &out);
        assert_eq!(out["stdout"], "hi");
        assert_eq!(
            out["result"], "hi",
            "an alias for stdout when there is no value"
        );

        for (query, count) in [("", 1), ("?status=active", 1), ("?status=destroyed", 0)] {
            let (status, listed) = app
                .send("GET", &format!("{base}{query}"), "", Value::Null)
                .await;
            assert_eq!(status, 200);
            assert_conforms("GET", "/interact", 200, &listed);
            assert_eq!(
                listed["sessions"].as_array().unwrap().len(),
                count,
                "{query}"
            );
        }
        let (status, _) = app
            .send("GET", &format!("{base}?status=broken"), "", Value::Null)
            .await;
        assert_eq!(status, 400);

        app.clock.advance(Duration::from_secs(20));
        let path = format!("{base}/{id}");
        let (status, ended) = app.send("DELETE", &path, "", Value::Null).await;
        assert_eq!(status, 200);
        assert_conforms("DELETE", "/interact/{sessionId}", 200, &ended);
        assert_eq!(ended["sessionDurationMs"], 20_000);
        assert_eq!(ended["creditsBilled"], 2);
        let (status, gone) = app
            .post(&format!("{path}/execute"), json!({"code": "1"}))
            .await;
        assert_eq!(
            (status, &gone["error"]),
            (410, &json!("Browser session has been destroyed."))
        );
    }
}

#[tokio::test]
async fn foreign_and_unknown_ids_look_the_same_and_malformed_ones_are_400() {
    let site = site().await;
    let mut config = test_config(&[site.port()]);
    with_keys(&mut config, &["alice", "bob"]);
    let pages = (0..2).map(|_| page().0).collect();
    let app = app(config, pages, None).await;
    let scrape = app
        .scrape(
            "alice-key",
            json!({"url": site.url("/page").as_str(), "waitFor": 10}),
        )
        .await;
    let (_, session) = app
        .send("POST", "/v2/interact", "alice-key", json!({}))
        .await;
    let session = session["id"].as_str().unwrap();
    let code = json!({"code": "1"});
    for (verb, path, body) in [
        ("POST", interact_path("ID"), &code),
        ("DELETE", interact_path("ID"), &Value::Null),
        ("POST", "/v2/interact/ID/execute".to_string(), &code),
        ("DELETE", "/v2/interact/ID".to_string(), &Value::Null),
    ] {
        let own = if path.contains("scrape") {
            scrape.as_str()
        } else {
            session
        };
        let foreign = app
            .raw(verb, &path.replace("ID", own), "bob-key", body)
            .await;
        let unknown = app
            .raw(verb, &path.replace("ID", UNKNOWN), "bob-key", body)
            .await;
        assert_eq!(foreign.0, StatusCode::NOT_FOUND, "{verb} {path}");
        assert_eq!(foreign, unknown, "{verb} {path}");
        let anonymous = app.raw(verb, &path.replace("ID", own), "", body).await;
        assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED);
    }
    let (_, listed) = app
        .send("GET", "/v2/interact", "bob-key", Value::Null)
        .await;
    assert_eq!(listed["sessions"], json!([]));
    for verb in ["POST", "DELETE"] {
        let (status, refused) = app
            .send(
                verb,
                &interact_path("not-a-uuid"),
                "alice-key",
                code.clone(),
            )
            .await;
        assert_eq!(status, 400);
        assert_eq!(refused["error"], "Invalid job ID format.");
        assert_conforms("POST", "/scrape/{jobId}/interact", 400, &refused);
    }
    // The owner still can.
    let (status, _) = app
        .send("POST", &interact_path(&scrape), "alice-key", code)
        .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_zdr_scrape_answers_409_then_opens_a_zdr_session_at_a_url() {
    let site = site().await;
    let (fresh, log) = page();
    let app = app(test_config(&[site.port()]), vec![fresh], None).await;
    let url = site.url("/page").to_string();
    let scrape = app
        .scrape("", json!({"url": url, "zeroDataRetention": true}))
        .await;
    let path = interact_path(&scrape);
    let (status, refused) = app.post(&path, json!({"code": "1"})).await;
    assert_eq!(status, 409, "{refused}");
    assert_conforms("POST", "/scrape/{jobId}/interact", 409, &refused);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("Replay context is unavailable")
    );
    let (status, out) = app.post(&path, json!({"code": "1", "url": url})).await;
    assert_eq!(status, 200, "{out}");
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &out);
    assert!(log.lock().unwrap().contains(&format!("navigate:{url}")));
    // Still ZDR when the flag is omitted.
    for (field, value) in [
        ("profile", json!({"name": "p"})),
        ("recordSession", json!(true)),
    ] {
        let (status, refused) = app.post(&path, json!({"code": "1", field: value})).await;
        assert_eq!(status, 400, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains(field));
    }
    // Nothing is left of it.
    let (status, _) = app
        .send("GET", &format!("/v2/scrape/{scrape}"), "", Value::Null)
        .await;
    assert_eq!(status, 404);
    app.send("DELETE", &path, "", Value::Null).await;
    assert_eq!(app.post(&path, json!({"code": "1"})).await.0, 409);
}

#[tokio::test]
async fn documented_refusals() {
    let site = site().await;
    let mut config = test_config(&[site.port()]);
    config.interact.max_sessions_per_principal = 1;
    let pages = (0..3).map(|_| page().0).collect();
    let app = app(config, pages, None).await;
    let scrape = app
        .scrape("", json!({"url": site.url("/page").as_str()}))
        .await;
    let path = interact_path(&scrape);
    for body in [
        json!({}),
        json!({"code": "1", "prompt": "x"}),
        json!({"code": ""}),
        json!({"code": "1", "language": "ruby"}),
        json!({"code": "1", "timeout": 301}),
    ] {
        let (status, refused) = app.post(&path, body.clone()).await;
        assert_eq!(status, 400, "{body}");
        assert_conforms("POST", "/scrape/{jobId}/interact", 400, &refused);
    }
    // Recordings are out of scope in every mode, never ignored.
    for path in [path.as_str(), "/v2/interact"] {
        let body = json!({"code": "1", "recordSession": true});
        let (status, refused) = app.post(path, body).await;
        assert_eq!(
            (status, &refused["code"]),
            (501, &json!("FEATURE_NOT_IMPLEMENTED"))
        );
        let body = json!({"code": "1", "recordSession": true, "zeroDataRetention": true});
        assert_eq!(app.post(path, body).await.0, 400);
    }
    // No model.
    let (status, refused) = app.post(&path, json!({"prompt": "x"})).await;
    assert_eq!(
        (status, &refused["code"]),
        (503, &json!("SERVICE_UNAVAILABLE"))
    );
    // A start URL is under the same policy as a scrape's.
    let zdr = app
        .scrape(
            "",
            json!({"url": site.url("/page").as_str(), "zeroDataRetention": true}),
        )
        .await;
    for (url, code) in [
        ("http://169.254.169.254/".to_string(), "URL_BLOCKED"),
        (site.url("/private/page").to_string(), "ROBOTS_BLOCKED"),
    ] {
        let (_, refused) = app
            .post(&interact_path(&zdr), json!({"code": "1", "url": url}))
            .await;
        assert_eq!(refused["code"], code, "{refused}");
    }
    assert!(
        app.backend.opened.lock().unwrap().is_empty(),
        "nothing was opened"
    );
    // One session is open: no room for another.
    assert_eq!(app.post(&path, json!({"code": "1"})).await.0, 200);
    let (status, refused) = app.post("/v2/interact", json!({})).await;
    assert_eq!(status, 429);
    assert_eq!(
        refused["error"],
        "You have reached the maximum number of active browser sessions."
    );
    // Switching it to ZDR is a conflict.
    let (status, _) = app
        .post(&path, json!({"code": "1", "zeroDataRetention": true}))
        .await;
    assert_eq!(status, 409);
    // The job expires, and its session with it.
    let hours = app.state.config.storage.job_retention_hours;
    app.clock.advance(Duration::from_secs(hours * 3600 + 1));
    let (status, gone) = app.post(&path, json!({"code": "1"})).await;
    assert_eq!(status, 404);
    assert_conforms("POST", "/scrape/{jobId}/interact", 404, &gone);
    app.service.sweep().await;
    assert_eq!(app.service.counts(), (0, 0));
}

#[tokio::test]
async fn code_is_refused_by_the_security_profile_and_without_a_sandbox() {
    let site = site().await;
    let mut config = test_config(&[site.port()]);
    config.security.allow_code_execution = Some(false);
    let app1 = app(config, Vec::new(), None).await;
    let body = json!({"url": site.url("/page").as_str()});
    let scrape = app1.scrape("", body.clone()).await;
    let (status, refused) = app1
        .post(&interact_path(&scrape), json!({"code": "1"}))
        .await;
    assert_eq!(
        (status, &refused["code"]),
        (403, &json!("SECURITY_PROFILE_FORBIDDEN"))
    );

    let mut app2 = app(test_config(&[site.port()]), Vec::new(), None).await;
    app2.sandbox = app2.sandbox.unavailable("no container runtime");
    let scrape = app2.scrape("", body).await;
    let (status, refused) = app2
        .post(&interact_path(&scrape), json!({"code": "1"}))
        .await;
    assert_eq!(
        (status, &refused["code"]),
        (503, &json!("SANDBOX_UNAVAILABLE"))
    );
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("just images-sandbox")
    );
}

#[tokio::test]
async fn session_urls_carry_their_own_scoped_authorization() {
    let mut config = test_config(&[]);
    with_keys(&mut config, &["alice", "bob"]);
    let app = app(config, vec![page().0], None).await;
    let (_, created) = app
        .send("POST", "/v2/interact", "alice-key", json!({}))
        .await;
    let path = |field: &str| {
        let url = url::Url::parse(created[field].as_str().unwrap()).unwrap();
        format!("{}?{}", url.path(), url.query().unwrap())
    };
    let (live, control, cdp) = (
        path("liveViewUrl"),
        path("interactiveLiveViewUrl"),
        path("cdpUrl"),
    );
    for (url, flag) in [
        (&live, "data-control=\"false\""),
        (&control, "data-control=\"true\""),
    ] {
        let (status, html) = app.raw("GET", url, "", &Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(flag));
        assert!(!html.contains("NONCE") && !html.contains("CONTROL"));
        assert_eq!(app.raw("GET", url, "alice-key", &Value::Null).await.0, 200);
        // Presenting someone else's key, or a bad one, is refused like an unknown session.
        for key in ["bob-key", "nonsense"] {
            assert_eq!(app.raw("GET", url, key, &Value::Null).await.0, 404, "{key}");
        }
    }
    let token = |path: &str| path.split_once("token=").unwrap().1.to_string();
    for wrong in [
        live.replace(&token(&live), &token(&cdp)),
        live.replace(&token(&live), "x"),
        live.split_once('?').unwrap().0.to_string(),
    ] {
        assert_eq!(
            app.raw("GET", &wrong, "", &Value::Null).await.0,
            404,
            "{wrong}"
        );
    }
    let response = app
        .router
        .clone()
        .oneshot(Request::get(&live).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let csp = response.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(
        csp.starts_with("default-src 'none'; script-src 'nonce-"),
        "{csp}"
    );
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");

    // A live-view token never opens CDP, and a CDP token never a live view.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = app.router.clone();
    tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });
    let upgrade_from = async |path: &str, origin: Option<&str>| {
        let origin = origin.map(|origin| ("origin", origin));
        reqwest::Client::new()
            .get(format!("http://{addr}{path}"))
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .headers(
                origin
                    .into_iter()
                    .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
                    .collect(),
            )
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    let upgrade = async |path: &str| upgrade_from(path, None).await;
    let socket = live.replace("/live?", "/live/ws?");
    assert_eq!(upgrade(&socket).await, 101);
    // The served view opens its socket from a page of this server. Other pages may not, even with
    // the link.
    let page = format!("http://{addr}");
    assert_eq!(upgrade_from(&socket, Some(&page)).await, 101);
    for other in ["http://evil.example", "http://127.0.0.1:1", "null"] {
        assert_eq!(upgrade_from(&socket, Some(other)).await, 403, "{other}");
        assert_eq!(upgrade_from(&cdp, Some(other)).await, 403, "{other}");
    }
    assert_eq!(
        upgrade(&cdp.replace(&token(&cdp), &token(&control))).await,
        404
    );
    assert_eq!(
        upgrade(&socket.replace(&token(&live), &token(&cdp))).await,
        404
    );
    assert_eq!(
        upgrade(&cdp).await,
        502,
        "this browser offers no DevTools access"
    );
}

#[tokio::test]
async fn a_scrape_is_kept_warm_unless_it_is_zdr() {
    let site = site().await;
    let pages = (0..2).map(|_| page().0).collect();
    let app = app(test_config(&[site.port()]), pages, None).await;
    let url = site.url("/page").to_string();
    app.scrape("", json!({"url": url, "waitFor": 10})).await;
    assert_eq!(app.service.counts(), (0, 1));
    app.scrape(
        "",
        json!({"url": url, "waitFor": 10, "zeroDataRetention": true}),
    )
    .await;
    assert_eq!(app.service.counts(), (0, 1), "a ZDR scrape leaves nothing");
}

#[tokio::test]
async fn without_the_service_the_routes_say_so() {
    let site = site().await;
    let app = support::Setup::without_llm(test_config(&[site.port()]))
        .start()
        .await;
    let (status, refused) = app.post("/v2/interact", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
    app.shut_down().await;
}
