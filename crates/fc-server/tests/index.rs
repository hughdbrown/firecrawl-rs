//! `/v2/search/research/*`, `/v2/search/developer` and `/v2/search/gov` over the router
//! (PROMPT.md M15). Upstreams are recorded responses (`fixtures/upstream/`) in wiremock.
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
use fc_core::SystemClock;
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::config_indexes::{LocalSourceConfig, LocalSourceKind};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher, WebhookClient};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{
    Contract, FixtureServer, as_client, assert_conforms, assert_conforms_local, test_config,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use wiremock::matchers::{path, query_param_contains};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture(name: &str, kind: &str) -> ResponseTemplate {
    let file = format!(
        "{}/../../fixtures/upstream/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    ResponseTemplate::new(200).set_body_raw(std::fs::read(file).unwrap(), kind)
}

fn json_file(name: &str) -> ResponseTemplate {
    fixture(name, "application/json")
}

fn xml_file(name: &str) -> ResponseTemplate {
    fixture(name, "application/atom+xml")
}

struct App {
    upstream: MockServer,
    router: Router,
    state: AppState,
}

impl App {
    /// Every upstream is the mock server; `change` adjusts the configuration first.
    async fn with(change: impl FnOnce(&mut Config)) -> Self {
        let upstream = MockServer::start().await;
        let mut config = test_config(&[]);
        let uri = upstream.uri();
        let b = &mut config.indexes.base_urls;
        b.openalex = format!("{uri}/openalex");
        b.arxiv = format!("{uri}/arxiv");
        b.europepmc = format!("{uri}/epmc");
        b.uniprot = format!("{uri}/uniprot");
        b.github = format!("{uri}/github");
        b.ecfr = format!("{uri}/ecfr");
        b.federal_register = format!("{uri}/fr");
        b.courtlistener = format!("{uri}/cl");
        config.indexes.min_interval_ms = 0;
        config.indexes.timeout_secs = 2;
        change(&mut config);
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let config = Arc::new(config);
        let scraper = Scraper::new(config.clone(), fetcher, robots, None);
        let store = Store::in_memory().await.unwrap();
        let state = AppState::new(config, scraper, store, Arc::new(SystemClock));
        Self {
            upstream,
            router: as_client(router(state.clone())),
            state,
        }
    }

    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn on(&self, p: &str, response: ResponseTemplate) {
        Mock::given(path(p))
            .respond_with(response)
            .with_priority(10)
            .mount(&self.upstream)
            .await;
    }

    async fn papers(&self) {
        self.on("/openalex/works", json_file("openalex_search.json"))
            .await;
        self.on(
            "/openalex/works/W3162926177",
            json_file("openalex_work.json"),
        )
        .await;
        self.on(
            "/openalex/works/doi:10.48550%2Farxiv.2105.05233",
            json_file("openalex_work.json"),
        )
        .await;
        self.on("/arxiv/api/query", xml_file("arxiv_id.xml")).await;
        self.on("/epmc/search", json_file("europepmc.json")).await;
        self.on(
            "/epmc/PMC9000001/fullTextXML",
            xml_file("europepmc_fulltext.xml"),
        )
        .await;
    }

    async fn github(&self) {
        for (kind, file) in [
            ("is:issue", "github_issues.json"),
            ("is:pr is:merged", "github_pulls.json"),
        ] {
            Mock::given(path("/github/search/issues"))
                .and(query_param_contains("q", kind))
                .respond_with(json_file(file))
                .mount(&self.upstream)
                .await;
        }
        self.on(
            "/github/search/repositories",
            json_file("github_repos.json"),
        )
        .await;
        self.on("/github/repos/acme/httpkit", json_file("github_repo.json"))
            .await;
        let readme = "# httpkit\n\n## Retries\n\nConfigure retries with `Retry::new(3)`.";
        self.on(
            "/github/repos/acme/httpkit/readme",
            ResponseTemplate::new(200).set_body_string(readme),
        )
        .await;
    }

    async fn gov(&self) {
        self.on("/ecfr/api/search/v1/results", json_file("ecfr.json"))
            .await;
        self.on(
            "/fr/api/v1/documents.json",
            json_file("federal_register.json"),
        )
        .await;
        self.on("/cl/feed/search/", xml_file("courtlistener_feed.xml"))
            .await;
    }

    async fn uniprot(&self) {
        for (contains, file) in [
            ("accession:Q6P087", "uniprot_Q6P087.json"),
            ("gene_exact:\"SCRIB\"", "uniprot_scrib.json"),
        ] {
            Mock::given(path("/uniprot/uniprotkb/search"))
                .and(query_param_contains("query", contains))
                .respond_with(json_file(file).insert_header("x-uniprot-release", "2026_04"))
                .with_priority(1)
                .mount(&self.upstream)
                .await;
        }
        self.on(
            "/uniprot/uniprotkb/search",
            ResponseTemplate::new(200)
                .set_body_string("{\"results\":[]}")
                .insert_header("x-uniprot-release", "2026_04"),
        )
        .await;
    }

    async fn send(
        &self,
        verb: &str,
        uri: &str,
        key: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut request = Request::builder().method(verb).uri(uri);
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
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A request whose answer must conform to the contract for `operation`. Where the contract
    /// gives a status no schema, the answer must still be the documented error shape.
    async fn checked(
        &self,
        verb: &str,
        operation: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let (status, answer) = self.send(verb, uri, None, body).await;
        if Contract::v2()
            .response_schema(verb, operation, status)
            .is_some()
        {
            assert_conforms(verb, operation, status, &answer);
        } else {
            assert_eq!(answer["success"], false, "{uri}: {answer}");
            assert!(
                answer["error"].is_string() && answer["code"].is_string(),
                "{uri}: {answer}"
            );
        }
        (status, answer)
    }

    async fn get(&self, operation: &str, uri: &str) -> (u16, Value) {
        self.checked("GET", operation, uri, None).await
    }

    async fn post(&self, operation: &str, body: &Value) -> (u16, Value) {
        self.checked("POST", operation, &format!("/v2{operation}"), Some(body))
            .await
    }

    async fn asked(&self, prefix: &str) -> usize {
        let requests = self.upstream.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.url.path().starts_with(prefix))
            .count()
    }
}

const PAPERS: &str = "/search/research/papers";
const PAPER: &str = "/search/research/papers/{id}";
const SIMILAR: &str = "/search/research/papers/{id}/similar";
const PROTEINS: &str = "/search/research/proteins";

#[tokio::test]
async fn papers_are_searched_inspected_and_read() {
    let app = App::new().await;
    app.papers().await;
    let (status, found) = app
        .get(
            PAPERS,
            "/v2/search/research/papers?query=diffusion+models&k=5&authors=Dhariwal,Nichol",
        )
        .await;
    assert_eq!(status, 200, "{found}");
    let first = &found["results"][0];
    assert_eq!(first["primaryId"], "arxiv:2105.05233", "{found}");
    assert_eq!(first["paperId"], "3162926177");
    assert!(found.get("warning").is_none(), "{found}");

    // The canonical ID, a source ID, and a percent-encoded one with a slash in it.
    for id in [
        "3162926177",
        "arxiv:2105.05233",
        "doi%3A10.48550%2FarXiv.2105.05233",
    ] {
        let (status, body) = app
            .get(PAPER, &format!("/v2/search/research/papers/{id}"))
            .await;
        assert_eq!(status, 200, "{id}: {body}");
        assert_eq!(body["paper"]["paperId"], "3162926177", "{id}");
        assert!(
            body.get("passages").is_none(),
            "inspecting returns no passages"
        );
    }

    app.on("/openalex/works/pmid:90000001", ResponseTemplate::new(404))
        .await;
    let (status, read) = app
        .get(
            PAPER,
            "/v2/search/research/papers/pmid:90000001?query=what+share+was+edited+by+sequencing%3F&k=1",
        )
        .await;
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["query"], "what share was edited by sequencing?");
    assert_eq!(read["passages"].as_array().unwrap().len(), 1, "{read}");
    assert!(
        read["passages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("42% of cells")
    );
}

#[tokio::test]
async fn an_unknown_paper_is_404_and_a_failed_lookup_is_not() {
    let app = App::new().await;
    app.on(
        "/epmc/search",
        ResponseTemplate::new(200).set_body_string("{\"resultList\":{\"result\":[]}}"),
    )
    .await;
    app.on("/openalex/works/pmid:1", ResponseTemplate::new(404))
        .await;
    for id in ["pmid:1", "not-an-id"] {
        let (status, body) = app
            .get(PAPER, &format!("/v2/search/research/papers/{id}"))
            .await;
        assert_eq!(
            (status, &body["code"]),
            (404, &json!("NOT_FOUND")),
            "{id}: {body}"
        );
    }
    // Every source is down: that is not "unknown".
    let down = App::new().await;
    for source in ["/openalex/works/pmid:1", "/epmc/search"] {
        down.on(source, ResponseTemplate::new(500)).await;
    }
    let (status, body) = down
        .send("GET", "/v2/search/research/papers/pmid:1", None, None)
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn related_papers_are_ranked_from_the_seed() {
    let app = App::new().await;
    app.papers().await;
    let neighbor = json!({"id": "https://openalex.org/W2", "title": "Classifier guidance",
        "ids": {}, "authorships": [], "referenced_works": []});
    Mock::given(path("/openalex/works"))
        .and(query_param_contains("filter", "cites:W3162926177"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [neighbor]})))
        .mount(&app.upstream)
        .await;
    let (status, body) = app
        .get(
            SIMILAR,
            "/v2/search/research/papers/3162926177/similar?intent=classifier+guidance&mode=citers&k=3&anchor=arxiv:bogus",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["results"][0]["title"], "Classifier guidance");
    assert_eq!(body["poolSize"], 1);
    assert!(
        body["note"].as_str().unwrap().contains("arxiv:bogus"),
        "{body}"
    );
}

#[tokio::test]
async fn a_failing_source_is_named_in_the_warning() {
    let app = App::new().await;
    app.on("/openalex/works", json_file("openalex_search.json"))
        .await;
    app.on("/arxiv/api/query", xml_file("arxiv_id.xml")).await;
    app.on("/epmc/search", ResponseTemplate::new(500)).await;
    let (status, body) = app
        .get(PAPERS, "/v2/search/research/papers?query=diffusion")
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(!body["results"].as_array().unwrap().is_empty());
    let warning = body["warning"].as_str().unwrap();
    assert!(warning.contains("europepmc answered HTTP 500"), "{warning}");
}

#[tokio::test]
async fn invalid_parameters_are_refused_before_any_upstream_is_asked() {
    let app = App::new().await;
    for (operation, uri, names) in [
        (PAPERS, "/v2/search/research/papers", "query"),
        (PAPERS, "/v2/search/research/papers?query=q&k=0", "k"),
        (PAPERS, "/v2/search/research/papers?query=q&k=501", "k"),
        (
            PAPERS,
            "/v2/search/research/papers?query=q&sort=newest",
            "sort",
        ),
        (
            PAPERS,
            "/v2/search/research/papers?query=q&from=May",
            "from",
        ),
        (PAPER, "/v2/search/research/papers/1?k=3", "k"),
        (PAPER, "/v2/search/research/papers/1?query=q&k=51", "k"),
        (SIMILAR, "/v2/search/research/papers/1/similar", "intent"),
        (
            SIMILAR,
            "/v2/search/research/papers/1/similar?intent=i&mode=x",
            "mode",
        ),
        (PROTEINS, "/v2/search/research/proteins", "protein"),
        (
            PROTEINS,
            "/v2/search/research/proteins?protein=A&organism=",
            "organism",
        ),
        (
            "/search/developer",
            "/v2/search/developer?query=q&k=101",
            "k",
        ),
        (
            "/search/developer",
            "/v2/search/developer?query=q&types=wiki",
            "types",
        ),
        (
            "/search/developer",
            "/v2/search/developer?query=q&passages=6",
            "passages",
        ),
        (
            "/search/gov",
            "/v2/search/gov?query=q&jurisdiction=fr",
            "jurisdiction",
        ),
        (
            "/search/gov",
            "/v2/search/gov?query=q&courtType=moot",
            "courtType",
        ),
        (
            "/search/gov",
            "/v2/search/gov?query=q&sources=news",
            "sources",
        ),
        (
            "/search/gov",
            "/v2/search/gov?query=q&limit=3",
            "unrecognized",
        ),
    ] {
        let (status, body) = app.get(operation, uri).await;
        assert_eq!(status, 400, "{uri}: {body}");
        assert_eq!(body["code"], "BAD_REQUEST", "{uri}");
        assert!(body.to_string().contains(names), "{uri}: {body}");
    }
    let (status, body) = app
        .post("/search/gov", &json!({"query": "q", "limit": 3}))
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = app.post("/search/developer", &json!({"k": 3})).await;
    assert_eq!(status, 400);
    assert_eq!(app.asked("/").await, 0, "nothing was sent upstream");
}

#[tokio::test]
async fn a_protein_is_found_ambiguous_or_not_found() {
    let app = App::new().await;
    app.uniprot().await;
    let lookup = |protein: &'static str| {
        let app = &app;
        async move {
            let uri = format!("/v2/search/research/proteins?protein={protein}");
            let (status, body) = app.get(PROTEINS, &uri).await;
            assert_eq!(status, 200, "{protein}: {body}");
            assert_eq!(body["release"], "2026_04");
            assert!(body["notice"].as_str().unwrap().contains("CC BY 4.0"));
            body
        }
    };
    let found = lookup("Q6P087").await;
    assert_eq!(found["match"], "found");
    assert_eq!(found["protein"]["accession"], "Q6P087", "{found}");
    let ambiguous = lookup("SCRIB").await;
    assert_eq!(ambiguous["match"], "ambiguous");
    assert_eq!(ambiguous["candidateCount"], 2, "{ambiguous}");
    assert!(ambiguous.get("protein").is_none());
    let none = lookup("nothing+like+it").await;
    assert_eq!(none["match"], "not_found");
    assert!(none.get("protein").is_none() && none.get("candidates").is_none());

    // The contract's 400 for an organism nobody knows.
    app.on(
        "/uniprot/taxonomy/search",
        ResponseTemplate::new(200).set_body_string("{\"results\":[]}"),
    )
    .await;
    let (status, body) = app
        .get(
            PROTEINS,
            "/v2/search/research/proteins?protein=SCRIB&organism=unicorn",
        )
        .await;
    assert_eq!(
        (status, &body["code"]),
        (400, &json!("BAD_REQUEST")),
        "{body}"
    );

    let off = App::with(|c| c.indexes.base_urls.uniprot.clear()).await;
    let (status, body) = off
        .send(
            "GET",
            "/v2/search/research/proteins?protein=Q6P087",
            None,
            None,
        )
        .await;
    assert_eq!(
        (status, &body["code"]),
        (503, &json!("SERVICE_UNAVAILABLE")),
        "{body}"
    );
}

#[tokio::test]
async fn developer_search_answers_both_verbs_alike() {
    let app = App::new().await;
    app.github().await;
    let (status, got) = app
        .get(
            "/search/developer",
            "/v2/search/developer?query=configure+retries+on+429&k=10&passages=2&types=issue,pull_request&types=readme&repos=acme/httpkit",
        )
        .await;
    assert_eq!(status, 200, "{got}");
    let (status, posted) = app
        .post(
            "/search/developer",
            &json!({"query": "configure retries on 429", "k": 10, "passages": 2,
                "types": ["issue", "pull_request", "readme"], "repos": ["acme/httpkit"]}),
        )
        .await;
    assert_eq!(status, 200, "{posted}");
    assert_eq!(got, posted);
    let ids: Vec<&str> = got["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    for want in [
        "issue:acme/httpkit#12",
        "pull_request:acme/httpkit#15",
        "readme:acme/httpkit",
    ] {
        assert!(ids.contains(&want), "{ids:?}");
    }
    assert_eq!(got["partial"], false);
    assert_eq!(got["repos"][0]["repo"], "acme/httpkit");
    assert_eq!(got["repos"][0]["indexed"], true, "{got}");
}

#[tokio::test]
async fn a_developer_search_without_its_source_is_partial_and_says_why() {
    let app = App::with(|c| c.indexes.base_urls.github.clear()).await;
    let (status, body) = app
        .get("/search/developer", "/v2/search/developer?query=retries")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["partial"], true);
    assert_eq!(body["results"], json!([]));
    assert!(
        body["warning"]
            .as_str()
            .unwrap()
            .contains("github is turned off")
    );
}

#[tokio::test]
async fn the_deprecated_github_search_is_the_repository_half() {
    let app = App::new().await;
    app.github().await;
    let (status, body) = app
        .send(
            "GET",
            "/v2/search/research/github?query=retries&k=5",
            None,
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_conforms_local("research-github", &body);
    assert_eq!(body["replacement"], "/v2/search/developer");
    let kinds: Vec<&str> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["resultType"].as_str())
        .collect();
    assert!(
        kinds.contains(&"github_history") && kinds.contains(&"repo_readme"),
        "{body}"
    );
    let issue = &body["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["pageType"] == "issue")
        .unwrap();
    assert_eq!(
        (&issue["repo"], &issue["number"]),
        (&json!("acme/httpkit"), &json!(12))
    );
    let (status, _) = app
        .send("GET", "/v2/search/research/github", None, None)
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn gov_search_returns_the_groups_asked_for() {
    let app = App::new().await;
    app.gov().await;
    let (status, plain) = app
        .get("/search/gov", "/v2/search/gov?query=food+allergen+labeling")
        .await;
    assert_eq!(status, 200, "{plain}");
    let web = plain["data"]["web"].as_array().unwrap();
    assert!(
        !web.is_empty() && plain["data"].get("gov").is_none(),
        "{plain}"
    );
    assert_eq!(web[0]["position"], 1);
    assert!(
        web[0].get("jurisdiction").is_none(),
        "web results carry no labels"
    );

    let (status, both) = app
        .get(
            "/search/gov",
            "/v2/search/gov?query=food+allergen+labeling&sources=web&sources=gov&jurisdiction=us",
        )
        .await;
    assert_eq!(status, 200, "{both}");
    let labelled = both["data"]["gov"].as_array().unwrap();
    assert_eq!(
        labelled.len(),
        both["data"]["web"].as_array().unwrap().len()
    );
    assert!(labelled.iter().all(|r| r["jurisdiction"] == "us"), "{both}");
    let (status, posted) = app
        .post(
            "/search/gov",
            &json!({"query": "food allergen labeling", "sources": ["web", "gov"],
                "jurisdiction": "us", "origin": "sdk"}),
        )
        .await;
    assert_eq!(status, 200, "{posted}");
    assert_eq!(both, posted);
}

#[tokio::test]
async fn the_indexes_need_a_key_when_the_server_has_keys() {
    fn sha256_hex(s: &str) -> String {
        Sha256::digest(s.as_bytes())
            .iter()
            .fold(String::new(), |mut out, b| {
                let _ = write!(out, "{b:02x}");
                out
            })
    }
    let app = App::with(|c| {
        c.server.api_keys = vec![ApiKeyConfig {
            principal: "alice".into(),
            key_sha256: sha256_hex("fc-alice"),
        }];
    })
    .await;
    app.gov().await;
    for uri in [
        "/v2/search/research/papers?query=q",
        "/v2/search/research/papers/1",
        "/v2/search/research/papers/1/similar?intent=i",
        "/v2/search/research/proteins?protein=A",
        "/v2/search/research/github?query=q",
        "/v2/search/developer?query=q",
        "/v2/search/gov?query=q",
    ] {
        let (status, body) = app.send("GET", uri, None, None).await;
        assert_eq!(
            (status, &body["code"]),
            (401, &json!("UNAUTHORIZED")),
            "{uri}"
        );
    }
    assert_eq!(app.asked("/").await, 0);
    let (status, _) = app
        .send(
            "GET",
            "/v2/search/gov?query=labeling",
            Some("fc-alice"),
            None,
        )
        .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn search_categories_come_from_the_indexes() {
    let app = App::new().await;
    app.github().await;
    app.gov().await;
    let search = |body: Value| {
        let app = &app;
        async move { app.send("POST", "/v2/search", None, Some(&body)).await }
    };
    let (status, body) =
        search(json!({"query": "configure retries", "categories": ["developer"]})).await;
    assert_eq!(status, 200, "{body}");
    assert_conforms("POST", "/search", 200, &body);
    let web = body["data"]["web"].as_array().unwrap();
    assert!(web.iter().all(|r| r["category"] == "developer"), "{body}");
    assert!(
        web.iter()
            .any(|r| r["url"] == "https://github.com/acme/httpkit/issues/12"),
        "{body}"
    );

    let (status, body) =
        search(json!({"query": "food allergen labeling", "categories": ["gov"], "limit": 2})).await;
    assert_eq!(status, 200, "{body}");
    let web = body["data"]["web"].as_array().unwrap();
    assert_eq!(web.len(), 2, "{body}");
    assert!(web.iter().all(|r| r["category"] == "gov"));
}

#[tokio::test]
async fn search_categories_are_refused_under_zero_data_retention() {
    let app = App::with(|c| c.search.zdr_safe = true).await;
    app.gov().await;
    let body = json!({"query": "labeling", "categories": ["gov"], "enterprise": ["zdr"]});
    let (status, answer) = app.send("POST", "/v2/search", None, Some(&body)).await;
    assert_eq!(
        (status, &answer["code"]),
        (403, &json!("FORBIDDEN")),
        "{answer}"
    );
    assert_eq!(app.asked("/").await, 0, "the query left the server");
}

/// The MCP server finds out what is served with `OPTIONS`; 501 means "not built".
#[tokio::test]
async fn the_routes_answer_a_probe() {
    let app = App::new().await;
    for uri in [
        "/v2/search/gov",
        "/v2/search/developer",
        "/v2/search/research/papers",
    ] {
        let (status, _) = app.send("OPTIONS", uri, None, None).await;
        assert_ne!(status, 501, "{uri}");
    }
}

/// A crawl of a site the operator opted in fills the developer index; nothing else does.
#[tokio::test]
async fn an_opted_in_crawl_feeds_the_developer_index() {
    use axum::response::Html;
    let page = |title: &'static str, body: &'static str| {
        axum::routing::get(move || async move {
            Html(format!(
                "<html><head><title>{title}</title></head><body><main><h1>{title}</h1>\
                 <p>{body}</p><a href=\"/docs/retries\">r</a> <a href=\"/blog/retries\">b</a>\
                 </main></body></html>"
            ))
        })
    };
    let site = FixtureServer::start(
        Router::new()
            .route("/docs/", page("Guide", "Start here."))
            .route(
                "/docs/retries",
                page("Retries", "Call with_retry to configure retries."),
            )
            .route(
                "/blog/retries",
                page("Blog", "We love to configure retries."),
            ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let app = App::with(|c| {
        c.fetch.allowed_ports.push(site.port());
        c.indexes.base_urls.github.clear();
        c.indexes.local.dir = dir.path().display().to_string();
        c.indexes.local.sources = vec![LocalSourceConfig {
            id: "site-docs".into(),
            kind: LocalSourceKind::Developer,
            hosts: vec!["127.0.0.1".into()],
            path_prefixes: vec!["/docs/".into()],
            jurisdiction: String::new(),
        }];
    })
    .await;
    let webhooks = WebhookClient::new(&app.state.config, Arc::new(SystemLookup)).unwrap();
    let (jobs, stop) = (app.state.jobs.clone(), app.state.shutdown.clone());
    let runner = tokio::spawn(async move { jobs.run(webhooks, stop).await });

    let crawl = |body: Value| {
        let app = &app;
        async move {
            let (status, started) = app.send("POST", "/v2/crawl", None, Some(&body)).await;
            assert_eq!(status, 200, "{started}");
            let uri = format!("/v2/crawl/{}", started["id"].as_str().unwrap());
            for _ in 0..400 {
                let (_, job) = app.send("GET", &uri, None, None).await;
                if job["status"] != "scraping" {
                    assert_eq!(job["status"], "completed", "{job}");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the crawl did not finish");
        }
    };
    let search = || {
        let app = &app;
        async move {
            app.state.indexes.local().unwrap().flush();
            let (status, body) = app
                .get(
                    "/search/developer",
                    "/v2/search/developer?query=configure+retries&types=doc&sources=site-docs",
                )
                .await;
            assert_eq!(status, 200, "{body}");
            let urls: Vec<String> = body["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["url"].as_str().unwrap().to_string())
                .collect();
            (urls, body)
        }
    };
    let start = site.url("/docs/").to_string();
    let scope = json!({"allowExternalLinks": false, "crawlEntireDomain": true, "limit": 10});
    let with = |extra: Value| {
        let mut body = scope.clone();
        body["url"] = json!(start);
        body["scrapeOptions"] = extra;
        body
    };

    // A crawl that opted out of the cache leaves no trace in the index either.
    crawl(with(json!({"storeInCache": false}))).await;
    assert_eq!(search().await.0, Vec::<String>::new());

    crawl(with(json!({}))).await;
    let (urls, body) = search().await;
    assert_eq!(urls[0], site.url("/docs/retries").as_str(), "{body}");
    assert!(
        urls.iter().all(|u| u.contains("/docs/")),
        "only the opted-in paths: {urls:?}"
    );
    assert_eq!(body["results"][0]["id"], format!("doc:{}", urls[0]));
    assert_eq!(
        body["sources"],
        json!([{"source": "site-docs", "indexed": true}])
    );

    app.state.shutdown.cancel();
    runner.await.unwrap();
}
