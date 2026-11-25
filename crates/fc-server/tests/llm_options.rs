//! Every LLM-backed scrape option, in each place that accepts scrape options (PROMPT.md M11).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::get;
use fc_browser::{FakeBackend, FakePage};
use fc_llm::testing::ScriptedLlm;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};
use support::{App, Setup};

const PII: &str = "You find personally identifiable information";

/// One item per entity bucket, and how it appears in the page.
const ITEMS: [(&str, &str); 6] = [
    ("PERSON", "Ada Lovelace"),
    ("EMAIL", "ada@example.com"),
    ("PHONE", "+44 20 7946 0958"),
    ("LOCATION", "12 Analytical Way"),
    ("FINANCIAL", "4111 1111 1111 1111"),
    ("SECRET", "AKIAIOSFODNN7EXAMPLE"),
];
/// The buckets patterns find without a model.
const PATTERNS: [&str; 4] = ["EMAIL", "PHONE", "FINANCIAL", "SECRET"];

const PAPER: [&str; 11] = [
    "A0", "A1", "A2", "A3", "A4", "A5", "A6", "Letter", "Legal", "Tabloid", "Ledger",
];

async fn site() -> FixtureServer {
    let version = Arc::new(AtomicUsize::new(0));
    FixtureServer::start(
        Router::new()
            .route(
                "/pii",
                get(|| async {
                    let items: String = ITEMS
                        .iter()
                        .map(|(name, text)| format!("<p>{name} is {text}.</p>"))
                        .collect();
                    Html(format!(
                        "<html><body><main><h1>People</h1>{items}</main></body></html>"
                    ))
                }),
            )
            .route(
                "/versioned",
                get(move || {
                    let n = version.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Html(format!(
                            "<html><body><main><h1>Shop</h1><p>Version v{n} of the page.</p>\
                             <p>Subscribe to our newsletter!</p></main></body></html>"
                        ))
                    }
                }),
            ),
    )
    .await
}

fn llm() -> ScriptedLlm {
    let entities: Vec<Value> = ITEMS
        .iter()
        .map(|(kind, text)| json!({"text": text, "type": kind}))
        .collect();
    ScriptedLlm::new()
        .when(PII, json!({"entities": entities}).to_string())
        .when("You clean web pages", r#"{"remove": [3]}"#)
        .when("You write faithful summaries", "A shop.")
        .when("You answer questions", "Version one.")
        .when(
            "Extract the product sold",
            r#"{"data": {"isProduct": true, "title": "Thing", "variants": [
                {"availability": {"inStock": true}}]}, "confidence": 0.9}"#,
        )
        .when(
            "Extract the food or drink menu",
            r#"{"data": {"isMenu": true, "sections": [
                {"name": "Tea", "items": [{"name": "Green"}]}]}, "confidence": 0.9}"#,
        )
        .when(
            "precise information-extraction",
            r#"{"data": {"version": "v1"}, "confidence": 0.9}"#,
        )
}

async fn app(site: &FixtureServer) -> App {
    Setup::new(test_config(&[site.port()]), Arc::new(llm()))
        .start()
        .await
}

/// The Markdown a job or scrape returned for `options`.
async fn markdown(app: &App, how: &str, url: &str, options: Value) -> String {
    let mut body = options.clone();
    match how {
        "scrape" => {
            body["url"] = json!(url);
            let (status, body) = app.post("/v2/scrape", body).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["data"]["markdown"].as_str().unwrap().to_string()
        }
        "batch" => {
            body["urls"] = json!([url]);
            let body = app.run("/v2/batch/scrape", body).await;
            body["data"][0]["markdown"].as_str().unwrap().to_string()
        }
        _ => {
            let body = json!({"url": url, "sitemap": "skip", "limit": 1, "scrapeOptions": options});
            let body = app.run("/v2/crawl", body).await;
            body["data"][0]["markdown"].as_str().unwrap().to_string()
        }
    }
}

#[tokio::test]
async fn every_redaction_option_works_in_scrapes_batches_and_crawls() {
    let site = site().await;
    let app = app(&site).await;
    let url = site.url("/pii").to_string();
    for how in ["scrape", "batch", "crawl"] {
        for (kind, text) in ITEMS {
            // One entity at a time: that item goes, the others stay.
            let md = markdown(
                &app,
                how,
                &url,
                json!({"redactPII": {"mode": "accurate", "entities": [kind]}}),
            )
            .await;
            assert!(md.contains(&format!("{kind} is <{kind}>")), "{how}: {md}");
            for (other, kept) in ITEMS.iter().filter(|(other, _)| *other != kind) {
                assert!(md.contains(kept), "{how} {kind} touched {other}: {md}");
            }
            assert!(!md.contains(text), "{how}: {md}");
        }
        for (style, expected) in [
            ("tag", "PERSON is <PERSON>."),
            ("mask", "PERSON is ************."),
            ("remove", "PERSON is ."),
        ] {
            let md = markdown(
                &app,
                how,
                &url,
                json!({"redactPII": {"mode": "aggressive", "replaceStyle": style}}),
            )
            .await;
            assert!(md.contains(expected), "{how} {style}: {md}");
            for (_, text) in ITEMS {
                assert!(!md.contains(text), "{how} {style}: {md}");
            }
        }
        let md = markdown(&app, how, &url, json!({"redactPII": {"mode": "fast"}})).await;
        for (kind, text) in ITEMS {
            assert_eq!(
                !md.contains(text),
                PATTERNS.contains(&kind),
                "{how} {kind}: {md}"
            );
        }
    }
    app.shut_down().await;
}

#[tokio::test]
async fn every_llm_format_works_in_jobs_and_stored_scrapes() {
    let site = site().await;
    let app = app(&site).await;
    let url = site.url("/versioned").to_string();
    let options = json!({
        "formats": ["markdown", "summary", "product", "menu",
            {"type": "question", "question": "Which version?"},
            {"type": "json", "prompt": "the version"},
            {"type": "changeTracking", "modes": ["git-diff", "json"], "prompt": "the version"}],
        "onlyCleanContent": true,
    });
    let check = |doc: &Value, how: &str| {
        assert_eq!(doc["summary"], "A shop.", "{how}: {doc}");
        assert_eq!(doc["answer"], "Version one.", "{how}");
        assert_eq!(doc["product"]["title"], "Thing", "{how}");
        assert_eq!(doc["menu"]["sections"][0]["name"], "Tea", "{how}");
        assert_eq!(doc["json"], json!({"version": "v1"}), "{how}");
        assert!(!doc["markdown"].as_str().unwrap().contains("newsletter"));
    };
    let mut scrape = options.clone();
    scrape["url"] = json!(url);
    let (status, body) = app.post("/v2/scrape", scrape).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/scrape", 200, &body);
    check(&body["data"], "scrape");
    assert_eq!(body["data"]["changeTracking"]["changeStatus"], "new");
    let id = body["data"]["metadata"]["scrapeId"].as_str().unwrap();
    let (_, stored) = app.get(&format!("/v2/scrape/{id}")).await;
    assert_conforms("GET", "/scrape/{jobId}", 200, &stored);
    check(&stored["data"], "stored scrape");

    let mut batch = options.clone();
    batch["urls"] = json!([url]);
    let changed = |doc: &Value, how: &str| {
        let ct = &doc["changeTracking"];
        assert_eq!(ct["changeStatus"], "changed", "{how}");
        assert!(
            ct["diff"].as_str().unwrap().contains("+Version v"),
            "{how}: {ct}"
        );
        assert_eq!(
            ct["json"]["version"],
            json!({"previous": "v1", "current": "v1"}),
            "{how}"
        );
    };
    let body = app.run("/v2/batch/scrape", batch).await;
    assert_conforms("GET", "/batch/scrape/{id}", 200, &body);
    check(&body["data"][0], "batch");
    changed(&body["data"][0], "batch");
    let body = app
        .run(
            "/v2/crawl",
            json!({"url": url, "sitemap": "skip", "limit": 1, "scrapeOptions": options}),
        )
        .await;
    assert_conforms("GET", "/crawl/{id}", 200, &body);
    check(&body["data"][0], "crawl");
    changed(&body["data"][0], "crawl");
    app.shut_down().await;
}

#[tokio::test]
async fn scrape_options_apply_to_extracted_pages() {
    let site = site().await;
    let url = site.url("/pii").to_string();
    let scripted = llm();
    let html = "<html><body><main><p>Rendered for Ada Lovelace.</p></main></body></html>";
    let mut setup = Setup::new(test_config(&[site.port()]), Arc::new(scripted.clone()));
    let pages = (0..=PAPER.len())
        .map(|_| FakePage::with_html(html))
        .collect();
    let backend = Arc::new(FakeBackend::new(pages));
    setup.browser = Some(backend.clone());
    let app = setup.start().await;
    let extract = async |options: Value| {
        let body = app
            .run(
                "/v2/extract",
                json!({"urls": [url], "prompt": "p", "scrapeOptions": options}),
            )
            .await;
        assert_eq!(body["status"], "completed", "{body}");
        let request = scripted.requests().pop().unwrap();
        request
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<String>()
    };
    // Redaction happens before the model extracts anything.
    for (kind, text) in ITEMS {
        let prompt = extract(json!({"redactPII": {"entities": [kind]}})).await;
        assert!(!prompt.contains(text) && prompt.contains(&format!("<{kind}>")));
    }
    for (style, expected) in [
        ("tag", "<PERSON>"),
        ("mask", "****"),
        ("remove", "PERSON is ."),
    ] {
        for mode in ["accurate", "aggressive"] {
            let prompt = extract(json!({"redactPII": {"mode": mode, "replaceStyle": style}})).await;
            assert!(
                prompt.contains(expected) && !prompt.contains("Ada"),
                "{prompt}"
            );
        }
    }
    let prompt = extract(json!({"redactPII": {"mode": "fast"}})).await;
    assert!(prompt.contains("Ada") && prompt.contains("<EMAIL>"));
    for proxy in ["basic", "enhanced", "auto"] {
        extract(json!({"proxy": proxy})).await;
    }
    // Pages are always read as Markdown: other formats cost nothing and return nothing.
    for format in [
        json!("markdown"),
        json!("html"),
        json!("rawHtml"),
        json!("rawBase64"),
        json!("links"),
        json!("images"),
        json!("screenshot"),
        json!("summary"),
        json!("branding"),
        json!("product"),
        json!("menu"),
        json!("audio"),
        json!("video"),
        json!({"type": "attributes", "selectors": [{"selector": "p", "attribute": "id"}]}),
        json!({"type": "json", "prompt": "x"}),
        json!({"type": "question", "question": "x"}),
        json!({"type": "highlights", "query": "x"}),
        json!({"type": "changeTracking", "modes": ["git-diff", "json"]}),
    ] {
        let before = scripted.requests().len();
        extract(json!({"formats": [format]})).await;
        assert_eq!(scripted.requests().len(), before + 1, "{format}");
    }
    assert!(
        backend.opened.lock().unwrap().is_empty(),
        "no format needs a browser here"
    );
    // Browser actions run, in order.
    let prompt = extract(json!({"actions": [
        {"type": "wait", "milliseconds": 1},
        {"type": "click", "selector": "#a"},
        {"type": "write", "text": "x"},
        {"type": "press", "key": "Enter"},
        {"type": "scroll", "direction": "down"},
        {"type": "scroll", "direction": "up"},
        {"type": "scrape"},
        {"type": "screenshot"},
        {"type": "executeJavascript", "script": "1"}
    ]}))
    .await;
    assert!(prompt.contains("Rendered for Ada Lovelace"), "{prompt}");
    assert_eq!(backend.opened.lock().unwrap().len(), 1);
    for format in PAPER {
        extract(json!({"actions": [{"type": "pdf", "format": format}]})).await;
    }
    assert_eq!(backend.opened.lock().unwrap().len(), 1 + PAPER.len());
    app.shut_down().await;
}
