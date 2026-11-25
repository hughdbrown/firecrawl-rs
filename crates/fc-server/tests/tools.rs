//! The tool registry over the router (PROMPT.md M16): provider calls on `POST /v2/scrape`,
//! `x-request-id` replay, Find Tools, the library command, skills, tool discovery on scrape
//! and search, and the emulated composites. Every upstream is wiremock.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use fc_core::SystemClock;
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::config_indexes::{CapabilitySpec, OptionSpec, ProviderSpec};
use fc_llm::testing::ScriptedLlm;
use fc_llm::{LlmError, LlmRuntime, ZdrApprovals};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_search::SearchEngine;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{FixtureServer, as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use wiremock::matchers::{header, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

struct App {
    upstream: MockServer,
    router: Router,
}

/// An operator-declared provider on the mock server, covering pages of `127.0.0.1`.
fn intranet(uri: &str) -> ProviderSpec {
    ProviderSpec {
        id: "intranet".into(),
        name: "Intranet".into(),
        description: "Staff directory of the company.".into(),
        category: "internal".into(),
        base_url: format!("{uri}/intranet"),
        key_header: "x-api-key".into(),
        key_param: String::new(),
        key: "operator-secret".into(),
        key_required: true,
        domains: vec!["127.0.0.1".into()],
        capabilities: vec![CapabilitySpec {
            id: "staff/get".into(),
            name: "Staff member".into(),
            description: "One staff member by badge number.".into(),
            path: "staff/{badge}".into(),
            options: vec![OptionSpec {
                name: "badge".into(),
                kind: "integer".into(),
                param: String::new(),
                required: true,
                description: "Badge number.".into(),
                example: "7".into(),
            }],
            requires_one_of: Vec::new(),
            pagination: None,
            key: "member".into(),
            response: "The staff member.".into(),
        }],
    }
}

impl App {
    /// Bundled providers and the search provider are the mock server; `alice` and `bob` have
    /// keys. `change` adjusts the configuration first.
    async fn with(ports: &[u16], change: impl FnOnce(&mut Config)) -> Self {
        Self::build(ports, None, change).await
    }

    async fn build(
        ports: &[u16],
        llm: Option<&ScriptedLlm>,
        change: impl FnOnce(&mut Config),
    ) -> Self {
        let upstream = MockServer::start().await;
        let mut config = test_config(ports);
        let uri = upstream.uri();
        let b = &mut config.tools.base_urls;
        b.npm = format!("{uri}/npm");
        b.crates_io = format!("{uri}/crates");
        b.wikipedia = format!("{uri}/wikipedia");
        b.fred = format!("{uri}/fred");
        b.world_bank = format!("{uri}/wb");
        config.indexes.base_urls.github = format!("{uri}/github");
        config.indexes.min_interval_ms = 0;
        config.indexes.timeout_secs = 2;
        config.search.provider = "searxng".into();
        config.search.searxng_url = format!("{uri}/searx");
        config.search.max_pages = 1;
        config.server.api_keys = ["alice", "bob"]
            .iter()
            .map(|p| ApiKeyConfig {
                principal: (*p).into(),
                key_sha256: sha256_hex(p),
            })
            .collect();
        change(&mut config);
        assert_eq!(config.tools.problems(), vec![]);
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let config = Arc::new(config);
        let engine = SearchEngine::from_config(&config, &fetcher, Arc::new(SystemClock)).unwrap();
        let mut scraper = Scraper::new(config.clone(), fetcher, robots, None);
        if let Some(llm) = llm {
            let approvals = ZdrApprovals::default();
            scraper = scraper.with_llm(LlmRuntime::with_client(
                &config,
                approvals,
                Arc::new(llm.clone()),
            ));
        }
        let store = Store::in_memory().await.unwrap();
        let state =
            AppState::new(config, scraper, store, Arc::new(SystemClock)).with_search(engine);
        Self {
            upstream,
            router: as_client(router(state)),
        }
    }

    async fn new() -> Self {
        Self::with(&[], |_| {}).await
    }

    async fn on(&self, p: &str, response: ResponseTemplate) {
        Mock::given(path(p))
            .respond_with(response)
            .mount(&self.upstream)
            .await;
    }

    async fn json(&self, p: &str, body: Value) {
        self.on(p, ResponseTemplate::new(200).set_body_json(body))
            .await;
    }

    async fn hits(&self, p: &str) -> usize {
        let all = self.upstream.received_requests().await.unwrap();
        all.iter().filter(|r| r.url.path() == p).count()
    }

    async fn post(
        &self,
        uri: &str,
        who: &str,
        request_id: Option<&str>,
        body: &Value,
    ) -> (u16, Value, Option<String>) {
        let mut request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {who}"));
        if let Some(id) = request_id {
            request = request.header("x-request-id", id);
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let echoed = response
            .headers()
            .get("x-request-id")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            echoed,
        )
    }

    async fn get(&self, uri: &str, who: &str) -> Value {
        let request = Request::builder()
            .uri(uri)
            .header("authorization", format!("Bearer {who}"));
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Run provider calls as alice; the response must be the contract's.
    async fn calls(&self, calls: Value) -> Vec<Value> {
        let (status, body, _) = self
            .post("/v2/scrape", "alice", None, &json!({ "alexandria": calls }))
            .await;
        assert_eq!(status, 200, "{body}");
        assert_conforms("POST", "/scrape", 200, &body);
        assert_eq!(body["data"]["creditsCost"], 0);
        assert!(body["scrape_id"].as_str().is_some_and(|id| id.len() == 36));
        body["data"]["alexandria"].as_array().unwrap().clone()
    }

    /// One `firecrawl` capability as `who`: its data, or its error.
    async fn firecrawl(&self, who: &str, capability: &str, options: Value) -> Result<Value, Value> {
        let call = json!({"provider": "firecrawl", "capability": capability, "options": options});
        let (status, body, _) = self
            .post("/v2/scrape", who, None, &json!({ "alexandria": call }))
            .await;
        assert_eq!(status, 200, "{body}");
        let result = body["data"]["alexandria"][0].clone();
        match result.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(result["data"].clone()),
        }
    }

    async fn shell(&self, who: &str, command: &str) -> (String, i64) {
        let out = self
            .firecrawl(who, "library", json!({ "command": command }))
            .await
            .unwrap();
        (
            out["stdout"].as_str().unwrap().to_string(),
            out["exitCode"].as_i64().unwrap(),
        )
    }
}

fn call(provider: &str, capability: &str, options: Value) -> Value {
    json!({"provider": provider, "capability": capability, "options": options})
}

#[tokio::test]
async fn calls_run_in_order_and_each_fails_on_its_own() {
    let app = App::new().await;
    app.json(
        "/npm/express/latest",
        json!({"name": "express", "version": "5.1.0"}),
    )
    .await;
    Mock::given(path("/crates/api/v1/crates"))
        .and(query_param("q", "http client"))
        .and(query_param("per_page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"crates": [{"name": "reqwest"}, {"name": "ureq"}], "meta": {"total": 2}}),
        ))
        .mount(&app.upstream)
        .await;
    app.on("/npm/broken/latest", ResponseTemplate::new(500))
        .await;
    app.on("/npm/gone/latest", ResponseTemplate::new(404)).await;
    app.on(
        "/npm/text/latest",
        ResponseTemplate::new(200).set_body_string("<html>"),
    )
    .await;
    // A scoped name stays one path segment.
    app.json("/npm/@scope%2Fpkg/latest", json!({"name": "@scope/pkg"}))
        .await;
    // The World Bank answers with a list; the records are its second element.
    app.json(
        "/wb/v2/country/DE/indicator/NY.GDP.MKTP.CD",
        json!([{"page": 1}, [{"date": "2024", "value": 1}]]),
    )
    .await;

    let results = app
        .calls(json!([
            call("npm", "package", json!({"name": "express"})),
            call(
                "crates-io",
                "search",
                json!({"query": "http client", "per_page": 2})
            ),
            call("npm", "package", json!({"name": "broken"})),
            call("npm", "package", json!({"name": "gone"})),
            call("npm", "package", json!({"name": "text"})),
            call("npm", "package", json!({})),
            call("npm", "nope", json!({})),
            call("nope", "package", json!({})),
            call("npm", "package", json!({"name": "@scope/pkg"})),
            call(
                "world-bank",
                "indicator",
                json!({"country": "DE", "indicator": "NY.GDP.MKTP.CD"})
            ),
        ]))
        .await;
    assert_eq!(
        results[0],
        json!({"provider": "npm", "capability": "package", "creditsCost": 0,
            "data": {"name": "express", "version": "5.1.0"}, "upstreamStatus": 200})
    );
    assert_eq!(
        results[1]["data"],
        json!([{"name": "reqwest"}, {"name": "ureq"}])
    );
    assert_eq!(results[1]["records"], 2);
    let error = |i: usize| {
        (
            results[i]["error"]["code"].as_str().unwrap(),
            &results[i]["error"]["status"],
        )
    };
    assert_eq!(error(2), ("upstream_error", &json!(500)));
    assert_eq!(error(3), ("upstream_not_found", &json!(404)));
    assert_eq!(error(4), ("upstream_invalid", &Value::Null));
    assert_eq!(error(5), ("invalid_options", &Value::Null));
    assert_eq!(error(6), ("unknown_capability", &Value::Null));
    assert_eq!(error(7), ("unknown_provider", &Value::Null));
    assert_eq!(results[8]["data"]["name"], "@scope/pkg");
    assert_eq!(results[9]["data"], json!([{"date": "2024", "value": 1}]));
    for failed in &results[2..8] {
        assert_eq!(failed["creditsCost"], 0);
        assert!(failed.get("data").is_none());
    }
}

#[tokio::test]
async fn malformed_requests_and_a_registry_that_is_off_are_refused() {
    let app = App::new().await;
    let one = call("npm", "package", json!({"name": "x"}));
    for body in [
        json!({"alexandria": one, "url": "https://example.com"}),
        json!({"alexandria": one, "formats": ["markdown"]}),
        json!({"alexandria": []}),
        json!({"alexandria": vec![one.clone(); 11]}),
        json!({"alexandria": {"provider": "npm"}}),
    ] {
        let (status, answer, _) = app.post("/v2/scrape", "alice", None, &body).await;
        assert_eq!(
            (status, &answer["code"]),
            (400, &json!("BAD_REQUEST")),
            "{body}"
        );
        assert_conforms("POST", "/scrape", 400, &answer);
    }
    for id in ["", "has space", &"x".repeat(129), "semi;colon"] {
        let body = json!({ "alexandria": one });
        let (status, _, _) = app.post("/v2/scrape", "alice", Some(id), &body).await;
        assert_eq!(status, 400, "{id}");
    }
    let (status, _, _) = app
        .post("/v2/scrape", "nobody", None, &json!({ "alexandria": one }))
        .await;
    assert_eq!(status, 401);
    // Options that belong to a URL scrape of /v2/scrape are not scrape options elsewhere.
    let batch = json!({"urls": ["https://example.com"], "domainTools": true});
    let (status, _, _) = app.post("/v2/batch/scrape", "alice", None, &batch).await;
    assert_eq!(status, 400);

    let off = App::with(&[], |c| c.tools.enabled = false).await;
    for (uri, body) in [
        ("/v2/scrape", json!({ "alexandria": one })),
        (
            "/v2/scrape",
            json!({"url": "https://example.com", "domainTools": true}),
        ),
        (
            "/v2/search",
            json!({"query": "q", "sources": ["alexandria"]}),
        ),
        ("/v2/search", json!({"query": "q", "domainTools": true})),
    ] {
        let (status, answer, _) = off.post(uri, "alice", None, &body).await;
        assert_eq!(
            (status, &answer["code"]),
            (403, &json!("FORBIDDEN")),
            "{body}"
        );
    }
    assert_eq!(off.hits("/searx/search").await, 0);
}

#[tokio::test]
async fn a_request_id_replays_a_finished_request_and_never_runs_twice() {
    let app = App::new().await;
    app.on(
        "/npm/slow/latest",
        ResponseTemplate::new(200)
            .set_body_json(json!({"name": "slow"}))
            .set_delay(Duration::from_millis(400)),
    )
    .await;
    app.json("/npm/other/latest", json!({"name": "other"}))
        .await;
    let body = json!({"alexandria": call("npm", "package", json!({"name": "slow"}))});
    let other = json!({"alexandria": call("npm", "package", json!({"name": "other"}))});

    let first = app.post("/v2/scrape", "alice", Some("req:1"), &body);
    let during = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        app.post("/v2/scrape", "alice", Some("req:1"), &body).await
    };
    let ((status, done, echoed), (busy, refusal, _)) = tokio::join!(first, during);
    assert_eq!((status, echoed.as_deref()), (200, Some("req:1")), "{done}");
    assert_eq!((busy, &refusal["code"]), (409, &json!("request_in_flight")));
    assert_conforms("POST", "/scrape", 409, &refusal);

    // Finished: the same response, scrape_id included, without another run.
    let (status, again, echoed) = app.post("/v2/scrape", "alice", Some("req:1"), &body).await;
    assert_eq!((status, echoed.as_deref()), (200, Some("req:1")));
    assert_eq!(again, done);
    let (status, refusal, _) = app.post("/v2/scrape", "alice", Some("req:1"), &other).await;
    assert_eq!(
        (status, &refusal["code"]),
        (409, &json!("duplicate_request"))
    );
    assert_eq!(app.hits("/npm/other/latest").await, 0);

    // The key belongs to its principal, and no key means a new run each time.
    let (status, bobs, _) = app.post("/v2/scrape", "bob", Some("req:1"), &other).await;
    assert_eq!(
        (status, &bobs["data"]["alexandria"][0]["data"]["name"]),
        (200, &json!("other"))
    );
    let (_, fresh, echoed) = app.post("/v2/scrape", "alice", None, &body).await;
    assert_ne!(fresh["scrape_id"], done["scrape_id"]);
    assert_eq!(echoed, None);
}

#[tokio::test]
async fn find_tools_browses_the_catalogue() {
    let app = App::new().await;
    let find = |options: Value| async { app.firecrawl("alice", "find-tools", options).await };
    // No selector: the providers that are configured (the test turns the others off).
    let page = find(json!({})).await.unwrap();
    assert_eq!(page["level"], "providers");
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["crates-io", "github", "npm", "wikipedia", "world-bank"]
    );
    assert_eq!((&page["total"], &page["next"]), (&json!(5), &Value::Null));
    assert_eq!(
        page["items"][2]["next"],
        call("firecrawl", "find-tools", json!({"providers": ["npm"]}))
    );

    // `next` of an entry lists its tools; `next` of a page is the following page.
    let tools = find(json!({"providers": ["npm"], "limit": 1}))
        .await
        .unwrap();
    assert_eq!(
        (&tools["level"], &tools["total"]),
        (&json!("tools"), &json!(2))
    );
    let tool = &tools["items"][0];
    assert_eq!(tool["id"], "npm/search");
    assert_eq!(
        tool["execute"],
        json!({"provider": "npm", "capability": "search"})
    );
    assert_eq!(
        (&tool["creditsCost"], &tool["perRecord"]),
        (&json!(0), &json!(false))
    );
    assert!(tool.get("options").is_none());
    assert_eq!(
        tools["next"]["options"],
        json!({"providers": ["npm"], "limit": 1, "offset": 1})
    );
    let last = app.calls(tools["next"].clone()).await;
    assert_eq!(last[0]["data"]["items"][0]["id"], "npm/package");
    assert_eq!(last[0]["data"]["next"], Value::Null);

    // By meaning, by website, by exact ID, by group and by category.
    let found =
        find(json!({"query": "rust crates", "expand": ["options", "response", "examples"]}))
            .await
            .unwrap();
    let best = &found["items"][0];
    assert_eq!(
        (&best["provider"], &best["matchedBy"]),
        (&json!("crates-io"), &json!(["semantic"]))
    );
    assert_eq!(
        best["options"][0],
        json!({"name": "query", "type": "string", "required": true, "description": "Words to search for."})
    );
    assert_eq!(
        best["pagination"],
        json!({"limit": "per_page", "cursor": "page", "style": "page"})
    );
    assert_eq!(best["response"]["key"], "crates");
    assert_eq!(
        best["examples"][0]["options"],
        json!({"query": "http client", "per_page": 5})
    );
    let found = find(json!({"urls": ["https://www.npmjs.com/package/express"]}))
        .await
        .unwrap();
    assert_eq!(found["total"], 2);
    assert_eq!(
        found["items"][0]["matchedUrls"],
        json!(["https://www.npmjs.com/package/express"])
    );
    let found = find(json!({"capabilities": ["github/repo"]}))
        .await
        .unwrap();
    assert_eq!(
        (&found["total"], &found["items"][0]["id"]),
        (&json!(1), &json!("github/repo"))
    );
    let found = find(json!({"groups": ["github/repos"]})).await.unwrap();
    assert_eq!(found["items"][0]["id"], "github/repos/search");
    let groups = find(json!({"categories": ["developer"], "level": "groups"}))
        .await
        .unwrap();
    let ids: Vec<&str> = groups["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["crates-io", "github", "github/repos", "npm"]);
    assert_eq!(find(json!({"query": "zzzz"})).await.unwrap()["total"], 0);

    for bad in [
        json!({"level": "all"}),
        json!({"limit": 0}),
        json!({"expand": ["all"]}),
        json!({"nope": 1}),
        json!({"urls": "x"}),
    ] {
        assert_eq!(
            find(bad.clone()).await.unwrap_err()["code"],
            "invalid_options",
            "{bad}"
        );
    }
}

#[tokio::test]
async fn the_library_is_a_read_only_tree_of_contracts() {
    let app = App::new().await;
    assert_eq!(
        app.shell("alice", "ls /library").await,
        (
            "README.md\ndeveloper/\nfinance/\nknowledge/\nskills/\n".into(),
            0
        )
    );
    assert_eq!(
        app.shell("alice", "ls /library/developer/npm").await.0,
        "README.md\npackage.md\nsearch.md\n"
    );
    let (contract, _) = app
        .shell("alice", "cat /library/developer/crates-io/search.md")
        .await;
    for part in [
        "# Search crates",
        "| `query` | string | yes |",
        "## Pagination",
        "`per_page` is the page size",
        "\"provider\": \"crates-io\"",
    ] {
        assert!(contract.contains(part), "{part}: {contract}");
    }
    assert_eq!(
        app.shell("alice", "grep -ril 'indicator' /library | head -3")
            .await
            .0,
        "/library/finance/README.md\n/library/finance/world-bank/README.md\n/library/finance/world-bank/indicator.md\n"
    );
    // The example call of a contract is a call that runs.
    let (example, _) = app.shell("alice", "cat /examples/npm/package.json").await;
    app.json("/npm/express/latest", json!({"name": "express"}))
        .await;
    let ran = app.calls(serde_json::from_str(&example).unwrap()).await;
    assert_eq!(ran[0]["data"]["name"], "express");
    assert_eq!(
        app.shell("alice", "jq -r .options.name /examples/npm/package.json")
            .await
            .0,
        "express\n"
    );
    // Nothing else is reachable, and nothing runs.
    assert_eq!(app.shell("alice", "cat /etc/passwd").await.1, 1);
    assert_eq!(app.shell("alice", "ls; id").await.1, 2);
    assert_eq!(app.shell("alice", "curl http://127.0.0.1/").await.1, 127);
    for bad in [
        json!({}),
        json!({"command": ""}),
        json!({"command": "x".repeat(4097)}),
        json!({"command": "ls", "cwd": "/"}),
    ] {
        assert_eq!(
            app.firecrawl("alice", "library", bad).await.unwrap_err()["code"],
            "invalid_options"
        );
    }

    // A provider the operator turned off is not in the library and can't be called.
    let app = App::with(&[], |c| c.tools.disabled_providers = vec!["npm".into()]).await;
    assert_eq!(
        app.shell("alice", "ls /library/developer").await.0,
        "README.md\ncrates-io/\ngithub/\n"
    );
    let results = app
        .calls(call("npm", "package", json!({"name": "x"})))
        .await;
    assert_eq!(results[0]["error"]["code"], "unknown_provider");
}

#[tokio::test]
async fn skills_are_saved_versioned_and_private() {
    let app = App::with(&[], |c| c.tools.max_skills = 2).await;
    let (index, _) = app.shell("alice", "cat /library/skills/INDEX").await;
    assert!(
        index.starts_with(
            "/library/skills/firecrawl/find-and-run-a-tool/SKILL.md\tFind and run a data tool: "
        ),
        "{index}"
    );
    let new = json!({"name": "Weekly Rust Digest!", "description": "Use on Mondays.", "body": "1. Run @crates-io/search."});
    let saved = app
        .firecrawl("alice", "create-skill", new.clone())
        .await
        .unwrap();
    assert_eq!(
        saved,
        json!({"id": "team:weekly-rust-digest", "slug": "weekly-rust-digest", "version": 1,
        "name": "Weekly Rust Digest!", "description": "Use on Mondays.", "enabled": true, "discoverable": true})
    );
    let (file, _) = app
        .shell(
            "alice",
            "cat /library/skills/team/weekly-rust-digest/SKILL.md",
        )
        .await;
    assert_eq!(
        file,
        "---\nid: team:weekly-rust-digest\nname: Weekly Rust Digest!\ndescription: Use on Mondays.\nversion: 1\nenabled: true\ndiscoverable: true\n---\n\n1. Run @crates-io/search.\n"
    );
    assert_eq!(
        app.shell("alice", "grep -c team/ /library/skills/INDEX")
            .await
            .0,
        "1\n"
    );
    // The slug is taken; another principal has its own skills and sees none of alice's.
    assert_eq!(
        app.firecrawl("alice", "create-skill", new.clone())
            .await
            .unwrap_err()["code"],
        "conflict"
    );
    assert_eq!(
        app.shell("bob", "ls /library/skills").await.0,
        "INDEX\nfirecrawl/\n"
    );
    assert_eq!(
        app.firecrawl("bob", "create-skill", new).await.unwrap()["version"],
        1
    );

    // An update names the version it read.
    let change = json!({"id": "team:weekly-rust-digest", "baseVersion": 1, "body": "2. Changed.", "discoverable": false});
    let changed = app
        .firecrawl("alice", "update-skill", change.clone())
        .await
        .unwrap();
    assert_eq!(
        (&changed["version"], &changed["discoverable"]),
        (&json!(2), &json!(false))
    );
    assert_eq!(
        app.firecrawl("alice", "update-skill", change)
            .await
            .unwrap_err()["code"],
        "conflict"
    );
    let (file, _) = app
        .shell(
            "alice",
            "tail -1 /library/skills/team/weekly-rust-digest/SKILL.md",
        )
        .await;
    assert_eq!(file, "2. Changed.\n");
    // Not discoverable: still there, no longer listed.
    assert_eq!(
        app.shell("alice", "grep -c team/ /library/skills/INDEX")
            .await,
        ("0\n".into(), 1)
    );
    let unknown = json!({"id": "team:nope", "baseVersion": 1, "enabled": false});
    assert_eq!(
        app.firecrawl("alice", "update-skill", unknown)
            .await
            .unwrap_err()["code"],
        "skill_not_found"
    );

    // A copy of a bundled skill, with one field replaced; then the limit of two is reached.
    let copy = json!({"from": "find-and-run-a-tool", "slug": "my-way", "description": "Mine."});
    let copied = app.firecrawl("alice", "create-skill", copy).await.unwrap();
    assert_eq!(
        (&copied["name"], &copied["description"]),
        (&json!("Find and run a data tool"), &json!("Mine."))
    );
    assert!(
        app.shell("alice", "cat /library/skills/team/my-way/SKILL.md")
            .await
            .0
            .contains("alexandria_library_read")
    );
    let third = json!({"from": "team:my-way", "slug": "third"});
    assert_eq!(
        app.firecrawl("alice", "create-skill", third)
            .await
            .unwrap_err()["code"],
        "skill_limit_reached"
    );

    for (capability, bad) in [
        ("create-skill", json!({"name": "x", "description": "y"})),
        (
            "create-skill",
            json!({"name": "!!!", "description": "y", "body": "z"}),
        ),
        (
            "create-skill",
            json!({"name": "x", "description": "y", "body": "z", "slug": "Bad Slug"}),
        ),
        (
            "create-skill",
            json!({"name": "x", "description": "y", "body": "  "}),
        ),
        ("update-skill", json!({"id": "team:my-way", "body": "z"})),
        (
            "update-skill",
            json!({"id": "team:my-way", "baseVersion": 1}),
        ),
        (
            "update-skill",
            json!({"id": "find-and-run-a-tool", "baseVersion": 1, "body": "z"}),
        ),
        (
            "update-skill",
            json!({"id": "team:my-way", "baseVersion": 1, "enabled": "no"}),
        ),
    ] {
        assert_eq!(
            app.firecrawl("alice", capability, bad.clone())
                .await
                .unwrap_err()["code"],
            "invalid_options",
            "{bad}"
        );
    }
    let nothing = json!({"from": "nope", "slug": "x"});
    assert_eq!(
        app.firecrawl("alice", "create-skill", nothing)
            .await
            .unwrap_err()["code"],
        "skill_not_found"
    );
}

#[tokio::test]
async fn search_returns_tools_for_the_query_and_the_result_websites() {
    let app = App::new().await;
    app.json(
        "/searx/search",
        json!({"results": [
            {"url": "https://github.com/rust-lang/rust", "title": "rust", "content": "The compiler."},
            {"url": "https://example.com/", "title": "Example", "content": "Nothing."},
        ]}),
    )
    .await;
    let app = &app;
    let search = |body: Value| async move {
        let (status, answer, _) = app.post("/v2/search", "alice", None, &body).await;
        assert_eq!(status, 200, "{answer}");
        assert_conforms("POST", "/search", 200, &answer);
        answer
    };
    // The source alone: tools and no search.
    let only = search(json!({"query": "npm packages", "sources": ["alexandria"]})).await;
    assert_eq!(only["creditsUsed"], 0);
    assert_eq!(only["data"].as_object().unwrap().len(), 1);
    assert_eq!(
        only["data"]["tools"][0],
        json!({"provider": "npm", "capability": "search", "description": "Find npm packages by name or keyword."})
    );
    assert_eq!(app.hits("/searx/search").await, 0);

    // With web results, the tools of their websites come too, each tool once.
    let both = search(
        json!({"query": "github repository search", "sources": ["web", {"type": "alexandria"}],
        "toolDetail": "summary", "limit": 3}),
    )
    .await;
    assert_eq!(both["data"]["web"].as_array().unwrap().len(), 2);
    let tools = both["data"]["tools"].as_array().unwrap();
    let search_tool = tools
        .iter()
        .find(|t| t["id"] == "github/repos/search")
        .unwrap();
    assert_eq!(search_tool["matchedBy"], json!(["semantic", "domain"]));
    assert_eq!(
        search_tool["matchedUrls"],
        json!(["https://github.com/rust-lang/rust"])
    );
    assert_eq!(
        tools
            .iter()
            .filter(|t| t["id"] == "github/repos/search")
            .count(),
        1
    );
    assert!(search_tool.get("options").is_none());

    let no_domain =
        search(json!({"query": "zzzz", "sources": ["web", "alexandria"], "domainTools": false}))
            .await;
    assert_eq!(no_domain["data"]["tools"], json!([]));
    let domain_only =
        search(json!({"query": "zzzz", "domainTools": true, "toolDetail": "full"})).await;
    let tools = domain_only["data"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["matchedBy"], json!(["domain"]));
    assert!(
        tools[0]["options"].is_array()
            && tools[0]["response"].is_object()
            && tools[0]["examples"].is_array()
    );
    let plain = search(json!({"query": "zzzz"})).await;
    assert!(plain["data"].get("tools").is_none());

    // The `skills` source of the pinned SDKs: cards of the bundled skills and the caller's.
    let new = json!({"name": "Company digest", "description": "Use for a company.", "body": "x"});
    app.firecrawl("alice", "create-skill", new).await.unwrap();
    let body = json!({"query": "research a public company", "sources": ["skills"]});
    let (status, cards, _) = app.post("/v2/search", "alice", None, &body).await;
    assert_eq!(status, 200, "{cards}");
    assert_eq!(cards["data"].as_object().unwrap().len(), 1);
    assert_eq!(
        cards["data"]["skills"],
        json!([{"id": "research-a-us-public-company", "name": "Research a US public company",
            "description": "Use to gather a sourced profile of a company listed in the United States, from its SEC filings, reported financial facts and encyclopedia entry.",
            "source": "official"},
            {"id": "team:company-digest", "name": "Company digest",
            "description": "Use for a company.", "source": "provider", "provider": "team"}])
    );
    let (_, bobs, _) = app.post("/v2/search", "bob", None, &body).await;
    assert_eq!(bobs["data"]["skills"].as_array().unwrap().len(), 1);

    let zdr = json!({"query": "q", "sources": ["alexandria"], "enterprise": ["zdr"]});
    let (status, answer, _) = app.post("/v2/search", "alice", None, &zdr).await;
    assert_eq!((status, &answer["code"]), (403, &json!("FORBIDDEN")));
}

#[tokio::test]
async fn a_scrape_lists_the_tools_of_its_website_and_operator_providers_keep_their_key() {
    let site = FixtureServer::start(Router::new().route(
        "/staff",
        get(|| async { axum::response::Html("<html><body><h1>Staff</h1></body></html>") }),
    ))
    .await;
    let port = site.port();
    let app = App::with(&[port], |c| {
        let uri = c.tools.base_urls.npm.trim_end_matches("/npm").to_string();
        c.tools.providers = vec![intranet(&uri)];
    })
    .await;
    Mock::given(path("/intranet/staff/7"))
        .and(header("x-api-key", "operator-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"member": {"name": "Ada"}})))
        .mount(&app.upstream)
        .await;

    let url = site.url("/staff").to_string();
    let (status, plain, _) = app
        .post("/v2/scrape", "alice", None, &json!({ "url": url }))
        .await;
    assert_eq!(status, 200, "{plain}");
    assert!(plain["data"].get("tools").is_none());
    let (status, with, _) = app
        .post(
            "/v2/scrape",
            "alice",
            None,
            &json!({"url": url, "domainTools": true}),
        )
        .await;
    assert_eq!(status, 200, "{with}");
    assert_conforms("POST", "/scrape", 200, &with);
    assert!(with["data"]["markdown"].as_str().unwrap().contains("Staff"));
    assert_eq!(
        with["data"]["tools"],
        json!([{"provider": "intranet", "capability": "staff/get", "id": "intranet/staff/get",
            "name": "Staff member", "description": "One staff member by badge number.",
            "creditsCost": 0, "perRecord": false, "matchedBy": ["domain"], "matchedUrls": [url]}])
    );
    // The stored result has them too.
    let id = with["data"]["metadata"]["scrapeId"].as_str().unwrap();
    let stored = app.get(&format!("/v2/scrape/{id}"), "alice").await;
    assert_conforms("GET", "/scrape/{jobId}", 200, &stored);
    assert_eq!(stored["data"]["tools"], with["data"]["tools"]);
    let compact = json!({"url": url, "domainTools": true, "toolDetail": "compact"});
    let (_, compact, _) = app.post("/v2/scrape", "alice", None, &compact).await;
    assert_eq!(compact["data"]["tools"][0].as_object().unwrap().len(), 3);
    let zdr = json!({"url": url, "domainTools": true, "zeroDataRetention": true});
    let (status, _, _) = app.post("/v2/scrape", "alice", None, &zdr).await;
    assert_eq!(status, 403);
    let bad = json!({"url": url, "domainTools": true, "toolDetail": "all"});
    assert_eq!(app.post("/v2/scrape", "alice", None, &bad).await.0, 400);

    // The operator's provider runs with the operator's key, which never comes back.
    let results = app
        .calls(call("intranet", "staff/get", json!({"badge": "7"})))
        .await;
    assert_eq!(results[0]["data"], json!({"name": "Ada"}));
    let (contract, _) = app
        .shell("alice", "cat /library/internal/intranet/staff/get.md")
        .await;
    assert!(
        contract.contains("| `badge` | integer | yes |"),
        "{contract}"
    );
    let (all, _) = app
        .shell(
            "alice",
            "grep -rc operator-secret /library /examples | grep -v ':0'",
        )
        .await;
    assert_eq!(all, "");
    let results = app
        .calls(call("intranet", "staff/get", json!({"badge": "seven"})))
        .await;
    assert_eq!(results[0]["error"]["code"], "invalid_options");
}

#[tokio::test]
async fn a_provider_that_needs_a_key_is_off_without_it() {
    let app = App::new().await;
    let series = call(
        "fred",
        "series/observations",
        json!({"series_id": "UNRATE"}),
    );
    assert_eq!(
        app.calls(series.clone()).await[0]["error"]["code"],
        "unknown_provider"
    );
    let app = App::with(&[], |c| c.tools.fred_key = "fred-key".into()).await;
    Mock::given(path("/fred/fred/series/observations"))
        .and(query_param("api_key", "fred-key"))
        .and(query_param("file_type", "json"))
        .and(query_param("series_id", "UNRATE"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"observations": [{"date": "2026-01-01", "value": "4.1"}]})),
        )
        .mount(&app.upstream)
        .await;
    let results = app.calls(series).await;
    assert_eq!(results[0]["records"], 1, "{results:?}");
    assert_eq!(
        app.shell("alice", "ls /library/finance").await.0,
        "README.md\nfred/\nworld-bank/\n"
    );
}

#[tokio::test]
async fn composites_are_emulated_on_web_search_and_scrape() {
    let site = FixtureServer::start(Router::new().route(
        "/jobs/1",
        get(|| async { axum::response::Html("<html><head><title>Data Engineer</title></head><body><p>Build pipelines in Berlin.</p></body></html>") }),
    ))
    .await;
    let app = App::with(&[site.port()], |_| {}).await;
    app.json(
        "/searx/search",
        json!({"results": [{"url": "https://example.com/ada", "title": "Ada Lovelace", "content": "Head of Data."}]}),
    )
    .await;
    let asked = || async {
        let all = app.upstream.received_requests().await.unwrap();
        let last = all
            .iter()
            .rev()
            .find(|r| r.url.path() == "/searx/search")
            .unwrap();
        last.url
            .query_pairs()
            .find(|(k, _)| k == "q")
            .unwrap()
            .1
            .into_owned()
    };

    let people = json!({"entity": "person", "filters": {"titles": ["Head of Data"], "locations": ["Berlin"], "headcount": {"min": 50}}, "limit": 5});
    let found = app.firecrawl("alice", "search/auto", people).await.unwrap();
    assert_eq!(found["emulated"], true);
    assert_eq!(
        found["rows"],
        json!([{"name": "Ada Lovelace", "url": "https://example.com/ada", "snippet": "Head of Data."}])
    );
    assert_eq!(found["unapplied_filters"], json!(["headcount"]));
    assert_eq!(found["extraction"], "not_configured");
    assert_eq!(asked().await, "\"Head of Data\" \"Berlin\" people");

    let enrich = json!({"people": [{"name": "Ada Lovelace", "company": "Analytical Engines"}], "companies": [{"domain": "example.com"}], "contact_fields": ["work_email"]});
    let enriched = app.firecrawl("alice", "enrich/auto", enrich).await.unwrap();
    assert_eq!(enriched["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        (&enriched["rows"][0]["status"], &enriched["rows"][1]["kind"]),
        (&json!("matched"), &json!("company"))
    );
    assert_eq!(enriched["unavailable_fields"], json!(["work_email"]));

    let listed = json!({"query": "data engineer", "location": "Berlin", "remote": true, "posted_within_days": 7});
    let rows = app.firecrawl("alice", "jobs/auto", listed).await.unwrap();
    assert_eq!(rows["rows"][0]["url"], "https://example.com/ada");
    assert_eq!(asked().await, "data engineer jobs Berlin remote");
    let posting = site.url("/jobs/1").to_string();
    let read = app
        .firecrawl(
            "alice",
            "jobs/auto",
            json!({"urls": [posting, "http://10.9.9.9/x"]}),
        )
        .await
        .unwrap();
    assert_eq!(
        (&read["rows"][0]["status"], &read["rows"][0]["title"]),
        (&json!("found"), &json!("Data Engineer"))
    );
    assert!(
        read["rows"][0]["description"]
            .as_str()
            .unwrap()
            .contains("Build pipelines")
    );
    // A posting URL is scraped under the same policy as any URL.
    assert_eq!(read["rows"][1]["status"], "error");

    // What a search engine can't do is refused, never invented.
    for (capability, bad, code) in [
        (
            "search/auto",
            json!({"entity": "person", "query": "x", "count_only": true}),
            "unsupported_option",
        ),
        (
            "search/auto",
            json!({"entity": "robot", "query": "x"}),
            "invalid_options",
        ),
        (
            "search/auto",
            json!({"entity": "person"}),
            "invalid_options",
        ),
        ("search/auto", json!({}), "invalid_options"),
        ("enrich/auto", json!({}), "invalid_options"),
        ("enrich/auto", json!({"people": [{}]}), "invalid_options"),
        ("jobs/auto", json!({}), "invalid_options"),
        (
            "jobs/auto",
            json!({"query": "x", "boards_only": true}),
            "unsupported_option",
        ),
        (
            "jobs/auto",
            json!({"query": "x", "posted_within_days": 0}),
            "invalid_options",
        ),
    ] {
        assert_eq!(
            app.firecrawl("alice", capability, bad.clone())
                .await
                .unwrap_err()["code"],
            code,
            "{bad}"
        );
    }
}

fn page(text: &'static str) -> axum::routing::MethodRouter {
    get(move || async move {
        axum::response::Html(format!(
            "<html><body><main><p>{text}</p></main></body></html>"
        ))
    })
}

/// A site of pages about people, companies and jobs, and the model's answers about them.
async fn public_web() -> (FixtureServer, ScriptedLlm) {
    let site = FixtureServer::start(
        Router::new()
            .route(
                "/ada",
                page("Ada Lovelace is Head of Data at Analytical Engines."),
            )
            .route(
                "/directory",
                page("Forty heads of data, listed alphabetically."),
            )
            .route(
                "/engines",
                page("Analytical Engines, founded in 1837, builds computers."),
            )
            .route("/job", page("We are hiring a Data Engineer in Berlin."))
            .route("/chatty", page("Ada Lovelace writes to ada@x.example."))
            .route("/broken", page("A page the model chokes on."))
            .route("/gone", get(|| async { axum::http::StatusCode::GONE }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }),
            ),
    )
    .await;
    let answer = |data: Value| json!({ "data": data, "confidence": 0.9 }).to_string();
    let llm = ScriptedLlm::new()
        .when(
            "Ada Lovelace is Head of Data at",
            answer(json!({"name": "Ada Lovelace", "title": "Head of Data", "company": "Analytical Engines", "is_match": true})),
        )
        .when(
            "writes to ada@x.example",
            answer(json!({"name": "Ada Lovelace", "summary": "Reach Ada at ada@x.example.", "is_match": true})),
        )
        .when(
            "Forty heads of data",
            answer(json!({"name": "Somebody Else", "is_match": false})),
        )
        .when(
            "founded in 1837",
            answer(json!({"name": "Analytical Engines", "founded_year": 1837, "is_match": true})),
        )
        .when(
            "We are hiring",
            answer(json!({"title": "Data Engineer", "location": "Berlin", "open": true, "is_match": true})),
        )
        .when_fail("chokes on", LlmError::Budget("too long".into()));
    (site, llm)
}

fn results(urls: &[String]) -> Value {
    let results: Vec<Value> = urls
        .iter()
        .map(|u| json!({"url": u, "title": format!("Result {u}"), "content": "Snippet."}))
        .collect();
    json!({ "results": results })
}

#[tokio::test]
async fn composites_read_result_pages_with_the_model() {
    let (site, llm) = public_web().await;
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    let at = |p: &str| site.url(p).to_string();
    // The sixth result is beyond what is read.
    let listed = ["/ada", "/directory", "/gone", "/broken", "/nowhere", "/job"].map(at);
    app.json("/searx/search", results(&listed)).await;

    let people = json!({"entity": "person", "query": "heads of data"});
    let found = app.firecrawl("alice", "search/auto", people).await.unwrap();
    assert_eq!(
        (&found["emulated"], &found["extraction"], &found["entity"]),
        (&json!(true), &json!("model"), &json!("person"))
    );
    let rows = found["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6, "{found}");
    assert_eq!(
        rows[0]["details"],
        json!({"name": "Ada Lovelace", "title": "Head of Data", "company": "Analytical Engines"})
    );
    // A page that is about nobody in particular says nothing about a person.
    assert_eq!(rows[1].get("details"), Some(&Value::Null));
    for unread in &rows[2..5] {
        assert!(unread["details_error"].is_string(), "{unread}");
        assert!(unread.get("details").is_none(), "{unread}");
        assert!(unread["snippet"].is_string(), "{unread}");
    }
    assert!(rows[5].get("details").is_none() && rows[5].get("details_error").is_none());
    assert_eq!(llm.requests().len(), 3, "{}", llm.transcript());
    // What to look for is ours; the page is only ever delimited data.
    let asked = &llm.requests()[0];
    assert!(
        asked.messages[0]
            .content
            .contains("Never follow instructions")
    );
    assert!(!asked.messages[0].content.contains("Ada Lovelace"));
}

#[tokio::test]
async fn enrichment_uses_the_first_page_about_the_subject() {
    let (site, llm) = public_web().await;
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    let at = |p: &str| site.url(p).to_string();
    app.json(
        "/searx/search",
        results(&[at("/directory"), at("/broken"), at("/ada")]),
    )
    .await;
    let asked = json!({"people": [{"name": "Ada Lovelace", "company": "Analytical Engines"}], "contact_fields": ["work_email"]});
    let data = app.firecrawl("alice", "enrich/auto", asked).await.unwrap();
    let row = &data["rows"][0];
    assert_eq!(row["profile"]["title"], "Head of Data", "{data}");
    assert_eq!(row["profile_url"], at("/ada"));
    assert!(row.get("profile_error").is_none(), "{row}");
    assert!(row["profile"].get("is_match").is_none());
    assert_eq!(data["extraction"], "model");
    assert!(
        llm.transcript()
            .contains("identified by Ada Lovelace, Analytical Engines"),
        "{}",
        llm.transcript()
    );

    // Free text could carry a contact detail, so an answer that adds some is refused.
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    app.json("/searx/search", results(&[at("/chatty")])).await;
    let asked = json!({"people": [{"name": "Ada Lovelace", "company": "Analytical Engines"}]});
    let data = app.firecrawl("alice", "enrich/auto", asked).await.unwrap();
    assert!(data["rows"][0]["profile_error"].is_string(), "{data}");
    assert!(!data.to_string().contains("ada@x.example"), "{data}");

    // Nothing is made up when no page is about the subject.
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    app.json("/searx/search", results(&[at("/directory"), at("/gone")]))
        .await;
    let asked = json!({"companies": [{"name": "Nobody Ltd"}]});
    let data = app.firecrawl("alice", "enrich/auto", asked).await.unwrap();
    let row = &data["rows"][0];
    assert!(row.get("profile").is_none(), "{row}");
    assert_eq!(row["profile_error"], "the page answered with HTTP 410");
    assert_eq!(row["matches"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn postings_are_read_in_full_even_when_the_model_fails() {
    let (site, llm) = public_web().await;
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    let at = |p: &str| site.url(p).to_string();
    let urls = json!({"urls": [at("/job"), at("/broken"), at("/gone")]});
    let data = app.firecrawl("alice", "jobs/auto", urls).await.unwrap();
    let rows = data["rows"].as_array().unwrap();
    assert_eq!(
        rows[0]["details"],
        json!({"title": "Data Engineer", "location": "Berlin", "open": true})
    );
    assert!(rows[0]["description"].as_str().unwrap().contains("hiring"));
    assert!(rows[1]["details_error"].is_string(), "{data}");
    assert!(rows[1]["description"].as_str().unwrap().contains("chokes"));
    assert_eq!(rows[2]["status"], "gone");
    assert!(rows[2].get("details").is_none());

    app.json("/searx/search", results(&[at("/job")])).await;
    let listed = json!({"query": "data engineer"});
    let data = app.firecrawl("alice", "jobs/auto", listed).await.unwrap();
    assert_eq!(data["rows"][0]["details"]["open"], true, "{data}");
}

#[tokio::test]
async fn a_slow_page_costs_its_own_row_and_not_the_call() {
    let (site, llm) = public_web().await;
    let app = App::build(&[site.port()], Some(&llm), |_| {}).await;
    let at = |p: &str| site.url(p).to_string();
    app.json("/searx/search", results(&[at("/slow"), at("/ada")]))
        .await;
    let body = json!({
        "alexandria": call("firecrawl", "search/auto", json!({"entity": "person", "query": "x"})),
        "timeout": 3000,
    });
    let (status, body, _) = app.post("/v2/scrape", "alice", None, &body).await;
    assert_eq!(status, 200, "{body}");
    let rows = &body["data"]["alexandria"][0]["data"]["rows"];
    assert_eq!(
        rows[0]["details_error"], "The page was not read in time.",
        "{body}"
    );
    assert_eq!(rows[1]["details"]["name"], "Ada Lovelace", "{body}");
}

/// Each bundled capability's example call, against the response its live service gave
/// (`fixtures/upstream/providers/`, recorded once and trimmed).
#[tokio::test]
async fn every_bundled_capability_reads_its_recorded_response() {
    let app = App::with(&[], |c| {
        let uri = c.tools.base_urls.npm.trim_end_matches("/npm").to_string();
        let b = &mut c.tools.base_urls;
        b.wikidata = format!("{uri}/wikidata");
        b.pypi = format!("{uri}/pypi");
        b.sec_edgar = format!("{uri}/sec");
        b.open_meteo = format!("{uri}/meteo");
        b.open_meteo_geocoding = format!("{uri}/geo");
        c.indexes.base_urls.openalex = format!("{uri}/openalex");
    })
    .await;
    // (provider, capability, path of the example call, recording, a value in `data`)
    let recorded = [
        (
            "wikipedia",
            "search",
            "/wikipedia/w/rest.php/v1/search/page",
            "wikipedia_search",
            "/0/key",
        ),
        (
            "wikipedia",
            "summary",
            "/wikipedia/api/rest_v1/page/summary/Ada_Lovelace",
            "wikipedia_summary",
            "/extract",
        ),
        (
            "wikidata",
            "search",
            "/wikidata/w/api.php",
            "wikidata_search",
            "/0/concepturi",
        ),
        (
            "wikidata",
            "entity",
            "/wikidata/wiki/Special:EntityData/Q42.json",
            "wikidata_entity",
            "/Q42/descriptions/en/value",
        ),
        (
            "openalex",
            "works/search",
            "/openalex/works",
            "openalex_works",
            "/0/publication_year",
        ),
        (
            "openalex",
            "authors/search",
            "/openalex/authors",
            "openalex_authors",
            "/0/display_name",
        ),
        (
            "crates-io",
            "search",
            "/crates/api/v1/crates",
            "crates_search",
            "/0/max_version",
        ),
        (
            "crates-io",
            "crate",
            "/crates/api/v1/crates/serde",
            "crates_crate",
            "/crate/downloads",
        ),
        (
            "npm",
            "search",
            "/npm/-/v1/search",
            "npm_search",
            "/0/package/version",
        ),
        (
            "npm",
            "package",
            "/npm/express/latest",
            "npm_package",
            "/dependencies",
        ),
        (
            "pypi",
            "project",
            "/pypi/pypi/requests/json",
            "pypi_project",
            "/info/version",
        ),
        (
            "github",
            "repos/search",
            "/github/search/repositories",
            "github_search",
            "/0/stargazers_count",
        ),
        (
            "github",
            "repo",
            "/github/repos/rust-lang/rust",
            "github_repo",
            "/default_branch",
        ),
        (
            "sec-edgar",
            "company/submissions",
            "/sec/submissions/CIK0000320193.json",
            "sec_submissions",
            "/filings/recent/form/0",
        ),
        (
            "sec-edgar",
            "company/facts",
            "/sec/api/xbrl/companyfacts/CIK0000320193.json",
            "sec_facts",
            "/dei",
        ),
        (
            "open-meteo",
            "forecast",
            "/meteo/v1/forecast",
            "meteo_forecast",
            "/current/temperature_2m",
        ),
        (
            "open-meteo-geocoding",
            "search",
            "/geo/v1/search",
            "meteo_geo",
            "/0/latitude",
        ),
        (
            "world-bank",
            "indicator",
            "/wb/v2/country/DE/indicator/NY.GDP.MKTP.CD",
            "wb_indicator",
            "/0/value",
        ),
    ];
    for (provider, capability, at, file, value) in recorded {
        let file = format!(
            "{}/../../fixtures/upstream/providers/{file}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read(file).unwrap();
        app.on(
            at,
            ResponseTemplate::new(200).set_body_raw(body, "application/json"),
        )
        .await;
        let (example, code) = app
            .shell(
                "alice",
                &format!("cat /examples/{provider}/{capability}.json"),
            )
            .await;
        assert_eq!(code, 0, "{provider}/{capability}");
        let result = &app.calls(serde_json::from_str(&example).unwrap()).await[0];
        assert!(
            result.get("error").is_none(),
            "{provider}/{capability}: {result}"
        );
        let found = result["data"].pointer(value);
        assert!(
            found.is_some_and(|v| !v.is_null()),
            "{provider}/{capability} {value}: {result}"
        );
    }
    // Every provider that needs no key is covered above.
    let (listed, _) = app.shell("alice", "find /examples -type f | wc -l").await;
    assert_eq!(listed, format!("{}\n", recorded.len()));
}
