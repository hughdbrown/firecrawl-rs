//! LLM-backed scrape formats and options (PROMPT.md M11), driven with scripted models against the
//! fixture server.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use fc_browser::{FakeBackend, FakePage};
use fc_core::config::Config;
use fc_core::scrape::{Document, ScrapeRequest};
use fc_core::{ErrorCode, FcError, FcResult, PrincipalId};
use fc_llm::testing::ScriptedLlm;
use fc_llm::{
    ApprovalLedger, ChatRequest, ChatResponse, LlmClient, LlmError, LlmRuntime, ZdrApprovals,
};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::{Scraper, StoredSourceCache};
use fc_store::Store;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// System-message markers that identify each operation.
const SUMMARY: &str = "You write faithful summaries";
const QUESTION: &str = "You answer questions about a web page";
const QUOTE: &str = "You answer questions about a web page with a quotation";
const CLASSIFIER: &str = "You are a security classifier";
const CLEANER: &str = "You clean web pages";
const PII: &str = "You find personally identifiable information";
const PRODUCT: &str = "Extract the product sold on this page";
const MENU: &str = "Extract the food or drink menu";
const EXTRACTION: &str = "Extraction request:";

const CLEAN_VERDICT: &str = r#"{"injection": false, "confidence": 0.9, "category": "none"}"#;
const INJECTED: &str =
    r#"{"injection": true, "confidence": 0.95, "category": "instruction_override"}"#;
const ADA: &str = r#"{"entities": [{"text": "Ada Lovelace", "type": "PERSON"}]}"#;

const ARTICLE: &str = "<html><head><title>Ferro Widget</title></head><body><main>\
<h1>Ferro Widget</h1><p>Made by Ada Lovelace (ada@example.com) in Sheffield.</p>\
<p>It costs $19.99 and is in stock.</p><p>Subscribe to our newsletter!</p></main></body></html>";

async fn site() -> FixtureServer {
    let version = Arc::new(AtomicUsize::new(0));
    FixtureServer::start(
        Router::new()
            .route("/page", get(|| async { Html(ARTICLE) }))
            .route(
                "/priced",
                get(move || {
                    let n = version.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Html(format!(
                            "<html><body><main><h1>Widget</h1><p>Contact ada@example.com. \
                             Price: ${n}.</p></main></body></html>"
                        ))
                    }
                }),
            ),
    )
    .await
}

struct Harness {
    scraper: Scraper,
    site: FixtureServer,
}

impl Harness {
    async fn with(llm: Arc<dyn LlmClient>, adjust: impl FnOnce(&mut Config)) -> Self {
        let site = site().await;
        let mut config = test_config(&[site.port()]);
        config.llm.enabled = true;
        config.llm.model = "m".into();
        adjust(&mut config);
        let approvals = ZdrApprovals::load(&config.llm, &ApprovalLedger::default()).approvals;
        let runtime = LlmRuntime::with_client(&config, approvals, llm);
        let scraper = base(config).await.with_llm(runtime);
        Self { scraper, site }
    }

    async fn new(llm: &ScriptedLlm) -> Self {
        Self::with(Arc::new(llm.clone()), |_| {}).await
    }

    async fn scrape(&self, path: &str, mut body: Value) -> FcResult<Document> {
        body["url"] = json!(self.site.url(path).as_str());
        self.scraper
            .scrape_as(
                &request(&body),
                &PrincipalId::new("alice"),
                &CancellationToken::new(),
            )
            .await
    }
}

async fn base(config: Config) -> Scraper {
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let cache = Arc::new(StoredSourceCache::new(
        Store::in_memory().await.unwrap(),
        100,
        100,
    ));
    Scraper::new(Arc::new(config), fetcher, robots, None)
        .with_source_cache(cache.clone())
        .with_change_history(cache)
}

fn request(body: &Value) -> ScrapeRequest {
    fc_wire::parse_scrape_request(body).unwrap()
}

/// Requests whose messages contain `marker`.
fn calls(llm: &ScriptedLlm, marker: &str) -> Vec<ChatRequest> {
    llm.requests()
        .into_iter()
        .filter(|r| r.messages.iter().any(|m| m.content.contains(marker)))
        .collect()
}

fn text(request: &ChatRequest) -> String {
    request
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn all_formats(llm: ScriptedLlm) -> ScriptedLlm {
    llm.when(SUMMARY, "A forged opener.")
        .when(QUESTION, "It costs $19.99.")
        .when(
            PRODUCT,
            r#"{"data": {"isProduct": true, "title": "Ferro Widget", "variants": [{"sku": "fw",
                "price": {"amount": 19.99, "currency": "USD"},
                "availability": {"inStock": true}}]}, "confidence": 0.9}"#,
        )
        .when(
            MENU,
            r#"{"data": {"isMenu": true, "merchant": {"name": "Cafe"}, "sections": [
                {"name": "Drinks", "items": [{"name": "Tea"}]}]}, "confidence": 0.9}"#,
        )
        .when(
            EXTRACTION,
            r#"{"data": {"price": 19.99}, "confidence": 0.9}"#,
        )
}

#[tokio::test]
async fn every_llm_format_is_produced_and_conforms() {
    let llm = all_formats(ScriptedLlm::new());
    let h = Harness::new(&llm).await;
    let schema = json!({"type": "object", "required": ["price"],
                        "properties": {"price": {"type": "number"}}});
    let doc = h
        .scrape(
            "/page",
            json!({"formats": ["summary", "product", "menu",
                {"type": "question", "question": "How much?"},
                {"type": "json", "prompt": "the price", "schema": schema}]}),
        )
        .await
        .unwrap();
    assert_eq!(doc.summary.as_deref(), Some("A forged opener."));
    assert_eq!(doc.answer.as_deref(), Some("It costs $19.99."));
    assert_eq!(doc.json, Some(json!({"price": 19.99})));
    let product = doc.product.as_ref().unwrap();
    assert_eq!(product["title"], "Ferro Widget");
    assert_eq!(product["url"], h.site.url("/page").as_str());
    assert_eq!(doc.menu.as_ref().unwrap()["sections"][0]["name"], "Drinks");
    assert_eq!(doc.markdown, None, "Markdown wasn't requested");
    assert!(doc.metadata.tokens_used.unwrap() > 0);
    let wire = fc_wire::scrape_response(&doc);
    assert_conforms("POST", "/scrape", 200, &wire);
    assert!(wire["data"]["metadata"]["tokensUsed"].as_u64().unwrap() > 0);
    // Page content only ever appears as delimited user data.
    for call in llm.requests() {
        assert!(!call.messages[0].content.contains("Sheffield"));
        assert!(text(&call).contains("<<<UNTRUSTED_CONTENT_BEGIN "));
    }
    // A request without model features makes no calls and reports no tokens.
    let before = llm.requests().len();
    let doc = h.scrape("/page", json!({})).await.unwrap();
    assert!(doc.markdown.unwrap().contains("Sheffield"));
    assert_eq!(doc.metadata.tokens_used, None);
    assert_eq!(llm.requests().len(), before);
}

/// The `query` format (docs, CLI `--query`, MCP `queryOptions`) answers like `question`.
#[tokio::test]
async fn the_query_format_answers_freely_or_with_a_checked_quote() {
    let llm = ScriptedLlm::new().when(QUESTION, "About twenty dollars.");
    let h = Harness::new(&llm).await;
    let doc = h
        .scrape(
            "/page",
            json!({"formats": [{"type": "query", "prompt": "How much?"}]}),
        )
        .await
        .unwrap();
    assert_eq!(doc.answer.as_deref(), Some("About twenty dollars."));
    assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    assert!(calls(&llm, QUOTE).is_empty());
    assert_conforms("POST", "/scrape", 200, &fc_wire::scrape_response(&doc));

    let quote = |reply: &'static str| async move {
        let llm = ScriptedLlm::new().when(QUOTE, reply);
        let h = Harness::new(&llm).await;
        let format = json!({"type": "query", "prompt": "How much?", "mode": "directQuote"});
        let doc = h.scrape("/page", json!({"formats": [format]})).await;
        assert_eq!(calls(&llm, QUOTE).len(), 1, "the quoting rules were used");
        doc.unwrap()
    };
    let doc = quote("It costs $19.99 and is in stock.").await;
    assert_eq!(
        doc.answer.as_deref(),
        Some("It costs $19.99 and is in stock.")
    );
    assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    // A paraphrase is returned, but never passed off as a quote.
    let doc = quote("About twenty dollars.").await;
    assert!(doc.warnings[0].contains("not an exact quote"));
}

#[tokio::test]
async fn without_a_model_each_feature_is_rejected_by_name_before_any_fetch() {
    let site = site().await;
    let scraper = base(test_config(&[site.port()])).await;
    for (body, feature) in [
        (json!({"formats": ["summary"]}), "formats.summary"),
        (json!({"formats": ["product"]}), "formats.product"),
        (json!({"formats": ["menu"]}), "formats.menu"),
        (
            json!({"formats": [{"type": "json", "prompt": "p"}]}),
            "formats.json",
        ),
        (
            json!({"formats": [{"type": "question", "question": "q"}]}),
            "formats.question",
        ),
        (
            json!({"formats": [{"type": "query", "prompt": "q"}]}),
            "formats.query",
        ),
        (
            json!({"formats": ["markdown", {"type": "changeTracking", "modes": ["json"],
                                           "prompt": "p"}]}),
            "formats.changeTracking modes.json",
        ),
        (json!({"onlyCleanContent": true}), "onlyCleanContent"),
        (
            json!({"checkPromptInjection": true}),
            "checkPromptInjection",
        ),
        (
            json!({"redactPII": true}),
            "redactPII mode accurate/aggressive",
        ),
        (
            json!({"redactPII": {"mode": "aggressive"}}),
            "redactPII mode accurate/aggressive",
        ),
    ] {
        let mut body = body;
        body["url"] = json!(site.url("/page").as_str());
        let err = scraper
            .scrape(&request(&body), &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ServiceUnavailable, "{body}");
        assert_eq!(err.details.unwrap()["feature"], feature, "{body}");
    }
    assert_eq!(site.hits("/page"), 0);
}

#[tokio::test]
async fn invalid_schemas_and_questions_are_rejected_before_any_fetch() {
    let llm = ScriptedLlm::new();
    let h = Harness::new(&llm).await;
    for (body, code) in [
        (
            json!({"formats": [{"type": "json", "schema": {"type": "nonsense"}}]}),
            ErrorCode::Unprocessable,
        ),
        (
            json!({"formats": [{"type": "json",
                                "schema": {"$ref": "http://evil.example/schema.json"}}]}),
            ErrorCode::Unprocessable,
        ),
        (
            json!({"formats": [{"type": "question", "question": "q".repeat(10_001)}]}),
            ErrorCode::BadRequest,
        ),
        (
            json!({"formats": [{"type": "question", "question": " "}]}),
            ErrorCode::BadRequest,
        ),
        (
            json!({"formats": [{"type": "query", "prompt": " "}]}),
            ErrorCode::BadRequest,
        ),
        (
            json!({"formats": [{"type": "query", "prompt": "q"},
                               {"type": "question", "question": "q"}]}),
            ErrorCode::BadRequest,
        ),
        (
            json!({"formats": ["markdown", {"type": "changeTracking", "modes": ["json"]}]}),
            ErrorCode::BadRequest,
        ),
        (
            json!({"formats": ["markdown", {"type": "changeTracking", "modes": ["json"],
                                           "schema": {"type": 7}}]}),
            ErrorCode::Unprocessable,
        ),
    ] {
        let err = h.scrape("/page", body.clone()).await.unwrap_err();
        assert_eq!(err.code, code, "{body}: {err}");
    }
    assert_eq!(h.site.hits("/page"), 0);
    assert!(llm.requests().is_empty());
}

#[tokio::test]
async fn a_detected_injection_is_a_403_before_any_other_model_call() {
    let llm = all_formats(ScriptedLlm::new().when(CLASSIFIER, INJECTED));
    let h = Harness::new(&llm).await;
    let err = h
        .scrape(
            "/page",
            json!({"formats": ["summary", {"type": "json", "prompt": "p"}],
                   "checkPromptInjection": true}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PromptInjectionDetected);
    assert_eq!(err.code.http_status(), 403);
    assert_eq!(calls(&llm, CLASSIFIER).len(), 1);
    assert_eq!(llm.requests().len(), 1, "no LLM format ran");
}

#[tokio::test]
async fn an_incomplete_injection_scan_is_a_warning() {
    let llm = all_formats(ScriptedLlm::new().when_fail(
        CLASSIFIER,
        LlmError::Http {
            status: 400,
            message: "no".into(),
        },
    ));
    let h = Harness::new(&llm).await;
    let doc = h
        .scrape(
            "/page",
            json!({"formats": ["markdown", "rawHtml"], "checkPromptInjection": true}),
        )
        .await
        .unwrap();
    assert!(doc.markdown.is_some());
    assert_eq!(doc.warnings.len(), 2, "{:?}", doc.warnings);
    assert!(
        doc.warnings[1].contains("rawHtml"),
        "output the scan does not read is named: {:?}",
        doc.warnings
    );
}

#[tokio::test]
async fn the_injection_check_is_re_applied_on_a_cache_hit() {
    let llm = all_formats(ScriptedLlm::new().reply(CLEAN_VERDICT).reply(INJECTED));
    let h = Harness::new(&llm).await;
    let plain = h.scrape("/page", json!({})).await.unwrap();
    assert_eq!(plain.metadata.cache_state, Some("miss"));
    assert!(llm.requests().is_empty());
    let checked = h
        .scrape("/page", json!({"checkPromptInjection": true}))
        .await
        .unwrap();
    assert_eq!(checked.metadata.cache_state, Some("hit"));
    assert_eq!(checked.warnings, Vec::<String>::new());
    let err = h
        .scrape("/page", json!({"checkPromptInjection": true}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PromptInjectionDetected);
    assert_eq!(h.site.hits("/page"), 1, "both checks ran on cache hits");
    assert_eq!(calls(&llm, CLASSIFIER).len(), 2);
    // `lockdown` and `minAge` serve from the cache only, and are checked too.
    for extra in [json!({"lockdown": true}), json!({"minAge": 0})] {
        llm.push_reply(INJECTED);
        let mut body = json!({"checkPromptInjection": true});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let err = h.scrape("/page", body).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::PromptInjectionDetected, "{extra}");
    }
}

#[tokio::test]
async fn only_clean_content_removes_boilerplate_and_skips_with_a_warning() {
    let llm = ScriptedLlm::new().when(CLEANER, r#"{"remove": [4]}"#);
    let h = Harness::new(&llm).await;
    let doc = h
        .scrape("/page", json!({"onlyCleanContent": true}))
        .await
        .unwrap();
    let md = doc.markdown.unwrap();
    assert!(md.contains("$19.99") && !md.contains("newsletter"), "{md}");
    assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
    // Too much removed: the pass is skipped, the original kept.
    let llm = ScriptedLlm::new().when(CLEANER, r#"{"remove": [1, 2, 3]}"#);
    let h = Harness::new(&llm).await;
    let doc = h
        .scrape("/page", json!({"onlyCleanContent": true}))
        .await
        .unwrap();
    assert!(doc.markdown.unwrap().contains("newsletter"));
    assert!(doc.warnings[0].starts_with(fc_llm::CLEAN_SKIPPED_WARNING));
}

#[tokio::test]
async fn model_redaction_covers_every_derived_output_and_cache_hits() {
    let llm = all_formats(ScriptedLlm::new().when(PII, ADA));
    let h = Harness::new(&llm).await;
    let plain = h.scrape("/page", json!({})).await.unwrap();
    assert!(plain.markdown.unwrap().contains("Ada Lovelace"));

    let doc = h
        .scrape(
            "/page",
            json!({"formats": ["markdown", "summary", {"type": "highlights", "query": "made by"}],
                   "redactPII": {"mode": "aggressive"}}),
        )
        .await
        .unwrap();
    let md = doc.markdown.unwrap();
    assert!(md.contains("<PERSON>") && md.contains("<EMAIL>"), "{md}");
    for text in [&md, doc.highlights.as_ref().unwrap()] {
        assert!(!text.contains("Ada") && !text.contains("ada@"), "{text}");
    }
    // The summary was written from redacted text.
    let prompt = text(&calls(&llm, SUMMARY)[0]);
    assert!(
        prompt.contains("<PERSON>") && !prompt.contains("Ada Lovelace"),
        "{prompt}"
    );

    // `accurate` is model-only, with an entity filter; a hit re-applies it.
    let doc = h
        .scrape(
            "/page",
            json!({"redactPII": {"entities": ["PERSON"], "replaceStyle": "mask"}}),
        )
        .await
        .unwrap();
    assert_eq!(doc.metadata.cache_state, Some("hit"));
    let md = doc.markdown.unwrap();
    assert!(
        md.contains("************") && md.contains("ada@example.com"),
        "{md}"
    );
}

#[tokio::test]
async fn redaction_fails_closed() {
    let llm = ScriptedLlm::new().when(PII, "not json");
    let h = Harness::new(&llm).await;
    h.scrape("/page", json!({})).await.unwrap();
    let err = h
        .scrape("/page", json!({"redactPII": true}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unprocessable);
    assert!(!err.message.contains("Ada"));
    // `fast` can't honor a model-only entity.
    let err = h
        .scrape(
            "/page",
            json!({"redactPII": {"mode": "fast", "entities": ["PERSON"]}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::FeatureNotImplemented);
}

#[tokio::test]
async fn change_tracking_json_compares_extracted_fields() {
    let llm = ScriptedLlm::new();
    let h = Harness::new(&llm).await;
    let body = json!({"formats": ["markdown", {"type": "changeTracking",
        "modes": ["json", "git-diff"], "prompt": "Get the price.",
        "schema": {"type": "object", "properties": {"price": {"type": "string"}}}}],
        "redactPII": {"mode": "fast"}});
    let first = h.scrape("/priced", body.clone()).await.unwrap();
    assert_eq!(first.change_tracking.unwrap().change_status, "new");
    assert!(llm.requests().is_empty(), "nothing to compare yet");

    // A failed comparison is an error, and does not swallow the change.
    llm.push_reply("nonsense");
    let failing = h.scrape("/priced", body.clone()).await;
    assert!(failing.is_err());

    let llm2 = ScriptedLlm::new()
        .when(
            "Price: \\$0",
            r#"{"data": {"price": "$0"}, "confidence": 1}"#,
        )
        .when(
            "Price: \\$2",
            r#"{"data": {"price": "$2"}, "confidence": 1}"#,
        );
    let scraper = h.scraper.clone().with_llm(LlmRuntime::with_client(
        &Config::default(),
        ZdrApprovals::default(),
        Arc::new(llm2.clone()),
    ));
    let h = Harness {
        scraper,
        site: h.site,
    };
    let doc = h.scrape("/priced", body).await.unwrap();
    let ct = doc.change_tracking.clone().unwrap();
    assert_eq!(ct.change_status, "changed");
    assert_eq!(
        ct.json,
        Some(json!({"price": {"previous": "$0", "current": "$2"}}))
    );
    // Neither the model nor the diff saw what redaction removed.
    let diff = ct.diff.as_ref().unwrap().as_str().unwrap();
    assert!(diff.contains("<EMAIL>") && !diff.contains("ada@"), "{diff}");
    assert!(!llm2.transcript().contains("ada@example.com"));
    assert!(llm2.transcript().contains("Get the price."));
    assert_conforms("POST", "/scrape", 200, &fc_wire::scrape_response(&doc));
}

#[tokio::test]
async fn zdr_requests_need_an_approved_endpoint() {
    let formats = json!({"formats": ["summary"], "zeroDataRetention": true});
    let llm = all_formats(ScriptedLlm::new());
    let h = Harness::new(&llm).await;
    let err = h.scrape("/page", formats.clone()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
    assert_eq!(err.details.unwrap()["code"], "zdr_endpoint_not_approved");
    assert_eq!(h.site.hits("/page"), 0, "rejected before any fetch");
    assert!(llm.requests().is_empty());

    let h = Harness::with(Arc::new(llm.clone()), |c| c.llm.zdr_safe = true).await;
    let doc = h.scrape("/page", formats).await.unwrap();
    assert!(doc.summary.is_some());
    // Documented: never available under ZDR.
    let err = h
        .scrape(
            "/page",
            json!({"onlyCleanContent": true, "zeroDataRetention": true}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
}

/// A model that never answers; `active` counts calls in flight.
#[derive(Debug, Default)]
struct Stuck {
    peak: AtomicUsize,
    active: AtomicUsize,
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl LlmClient for Stuck {
    async fn chat(&self, _: ChatRequest) -> Result<ChatResponse, LlmError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let _guard = InFlight(&self.active);
        std::future::pending().await
    }
    fn model(&self) -> &str {
        "stuck"
    }
}

#[tokio::test]
async fn cancelling_a_request_stops_its_model_calls() {
    let llm = Arc::new(Stuck::default());
    let h = Harness::with(llm.clone(), |_| {}).await;
    let cancel = CancellationToken::new();
    let body = json!({"url": h.site.url("/page").as_str(), "formats": ["summary", "product"]});
    let (scraper, token) = (h.scraper.clone(), cancel.clone());
    let task = tokio::spawn(async move { scraper.scrape(&request(&body), &token).await });
    while llm.active.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.cancel();
    let err: FcError = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(llm.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_inference_deadline_covers_the_whole_request() {
    let llm = Arc::new(Stuck::default());
    let h = Harness::with(llm.clone(), |c| c.llm.deadline_secs = 1).await;
    let started = std::time::Instant::now();
    let err = h
        .scrape("/page", json!({"formats": ["summary", "product", "menu"]}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::GatewayTimeout);
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert_eq!(llm.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_concurrency_budget_is_shared_by_all_requests() {
    let llm = Arc::new(Stuck::default());
    let h = Harness::with(llm.clone(), |c| {
        c.budgets.max_llm_concurrency = 1;
        c.llm.deadline_secs = 1;
    })
    .await;
    let body = || json!({"formats": ["summary"]});
    let (a, b, c) = tokio::join!(
        h.scrape("/page", body()),
        h.scrape("/page", body()),
        h.scrape("/page", body())
    );
    for result in [a, b, c] {
        assert_eq!(result.unwrap_err().code, ErrorCode::GatewayTimeout);
    }
    assert_eq!(llm.peak.load(Ordering::SeqCst), 1);
}

/// A model that records whether the browser page was already closed when it was called.
#[derive(Debug)]
struct Watching {
    log: Arc<Mutex<Vec<String>>>,
    closed: Mutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl LlmClient for Watching {
    async fn chat(&self, _: ChatRequest) -> Result<ChatResponse, LlmError> {
        let closed = self.log.lock().unwrap().iter().any(|e| e == "close");
        self.closed.lock().unwrap().push(closed);
        Ok(ChatResponse {
            content: "a summary".into(),
            ..ChatResponse::default()
        })
    }
    fn model(&self) -> &str {
        "watching"
    }
}

#[tokio::test]
async fn no_browser_page_is_open_during_model_calls() {
    let page = FakePage::with_html(ARTICLE);
    let llm = Arc::new(Watching {
        log: page.log.clone(),
        closed: Mutex::default(),
    });
    let mut h = Harness::with(llm.clone(), |_| {}).await;
    h.scraper = h
        .scraper
        .with_browser(Arc::new(FakeBackend::new(vec![page])));
    let doc = h
        .scrape(
            "/page",
            json!({"formats": ["summary"], "x-engine": "browser"}),
        )
        .await
        .unwrap();
    assert_eq!(doc.summary.as_deref(), Some("a summary"));
    assert_eq!(*llm.closed.lock().unwrap(), [true]);
}
