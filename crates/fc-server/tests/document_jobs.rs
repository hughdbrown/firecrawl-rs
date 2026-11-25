//! Documents inside crawl and batch-scrape jobs (PROMPT.md M7).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Html;
use axum::routing::get;
use fc_core::SystemClock;
use fc_core::config::Config;
use fc_docparse::DocumentPool;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher, WebhookClient};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{FixtureServer, as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

async fn site() -> FixtureServer {
    let pdf =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs/report.pdf"))
            .unwrap();
    FixtureServer::start(
        Router::new()
            .route(
                "/",
                get(|| async {
                    Html("<html><head><title>Home</title></head><body><main><h1>Home</h1><p>See the <a href=\"/report.pdf\">report</a>.</p></main></body></html>")
                }),
            )
            .route(
                "/report.pdf",
                get(move || async move { ([(header::CONTENT_TYPE, "application/pdf")], pdf) }),
            ),
    )
    .await
}

struct App {
    router: Router,
    admin: Router,
    stop: CancellationToken,
}

impl App {
    async fn new(config: Config, hung_parser: bool) -> Self {
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let webhooks = WebhookClient::new(&config, Arc::new(SystemLookup)).unwrap();
        let config = Arc::new(config);
        let mut scraper = Scraper::new(config.clone(), fetcher, robots, None);
        if hung_parser {
            scraper = scraper.with_documents(DocumentPool::with_worker(
                &config,
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 300".into()],
            ));
        }
        let state = AppState::new(
            config,
            scraper,
            Store::in_memory().await.unwrap(),
            Arc::new(SystemClock),
        );
        let stop = state.shutdown.clone();
        let (jobs, token) = (state.jobs.clone(), stop.clone());
        tokio::spawn(async move { jobs.run(webhooks, token).await });
        Self {
            admin: as_client(fc_server::admin_router(state.clone())),
            router: as_client(router(state)),
            stop,
        }
    }

    async fn send(&self, verb: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let req = Request::builder()
            .method(verb)
            .uri(path)
            .body(body)
            .unwrap();
        let response = self.router.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn submit(&self, path: &str, body: Value) -> String {
        let (status, body) = self.send("POST", path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        format!("{path}/{}", body["id"].as_str().unwrap())
    }

    async fn wait(&self, path: &str) -> Value {
        for _ in 0..800 {
            let (_, body) = self.send("GET", path, None).await;
            if body["status"] != "scraping" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{path} did not finish");
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn config(site: &FixtureServer) -> Config {
    let mut config = test_config(&[site.port()]);
    config.ocr.model_dir = "/nonexistent/ocr-models".into();
    config
}

fn pdf_in(data: &Value) -> &Value {
    data.as_array()
        .unwrap()
        .iter()
        .find(|d| {
            d["metadata"]["sourceURL"]
                .as_str()
                .unwrap()
                .ends_with(".pdf")
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn document_pages_and_blocks_are_kept_with_the_scrape() {
    let s = site().await;
    let app = App::new(config(&s), false).await;
    let request = json!({"url": s.url("/report.pdf").as_str(),
        "parsers": [{"type": "pdf", "pages": true, "blocks": true}]});
    let (status, scraped) = app.send("POST", "/v2/scrape", Some(request)).await;
    assert_eq!(status, StatusCode::OK, "{scraped}");
    assert_conforms("POST", "/scrape", 200, &scraped);
    let id = scraped["data"]["metadata"]["scrapeId"].as_str().unwrap();
    let (status, kept) = app.send("GET", &format!("/v2/scrape/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_conforms("GET", "/scrape/{jobId}", 200, &kept);
    assert!(!kept["data"]["pages"].as_array().unwrap().is_empty());
    assert_eq!(kept["data"]["blocks"][0]["status"], "ok");
    for field in ["pages", "blocks", "markdown"] {
        assert_eq!(kept["data"][field], scraped["data"][field], "{field}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crawl_parses_the_documents_it_finds() {
    let s = site().await;
    let app = App::new(config(&s), false).await;
    let path = app
        .submit(
            "/v2/crawl",
            json!({"url": s.url("/").as_str(), "sitemap": "skip", "scrapeOptions": {
                "parsers": [{"type": "pdf", "maxPages": 1, "pages": true, "blocks": true}]}}),
        )
        .await;
    let done = app.wait(&path).await;
    assert_conforms("GET", "/crawl/{id}", 200, &done);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["completed"], 2);
    let pdf = pdf_in(&done["data"]);
    assert!(
        pdf["markdown"]
            .as_str()
            .unwrap()
            .contains("Quarterly Report")
    );
    assert_eq!(pdf["metadata"]["numPages"], 1);
    assert_eq!(pdf["pages"].as_array().unwrap().len(), 1);
    assert_eq!(pdf["blocks"][0]["status"], "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_parses_documents_with_and_without_retention() {
    let s = site().await;
    let app = App::new(config(&s), false).await;
    for zdr in [false, true] {
        let path = app
            .submit(
                "/v2/batch/scrape",
                json!({"urls": [s.url("/report.pdf").as_str(), s.url("/").as_str()],
                       "parsers": [{"type": "pdf", "pages": true}], "zeroDataRetention": zdr}),
            )
            .await;
        let done = app.wait(&path).await;
        assert_conforms("GET", "/batch/scrape/{id}", 200, &done);
        assert_eq!(done["completed"], 2, "{done}");
        let pdf = pdf_in(&done["data"]);
        assert!(
            pdf["markdown"]
                .as_str()
                .unwrap()
                .contains("Quarterly Report")
        );
        assert!(pdf["pages"].as_array().unwrap().len() > 1);
    }
    // ZDR neither read nor wrote the cache, so both jobs fetched the file.
    assert_eq!(s.hits("/report.pdf"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_job_kills_its_parser() {
    let s = site().await;
    let app = App::new(config(&s), true).await;
    let path = app
        .submit(
            "/v2/batch/scrape",
            json!({"urls": [s.url("/report.pdf").as_str()]}),
        )
        .await;
    let started = Instant::now();
    while s.hits("/report.pdf") == 0 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // The admin listener counts the parse while it runs, and no longer once it was killed.
    let parsers = async || {
        let request = Request::get("/metrics").body(Body::empty()).unwrap();
        let response = app.admin.clone().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("ferrocrawl_media_extractions 0\n"), "{text}");
        let line = text
            .lines()
            .find(|l| l.starts_with("ferrocrawl_parser_processes "))
            .unwrap();
        line.rsplit(' ').next().unwrap().parse::<u32>().unwrap()
    };
    while parsers().await == 0 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(parsers().await, 1);
    let (status, body) = app.send("DELETE", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `pool.rs` proves that a cancelled parse kills its process; here the job must be over.
    let done = app.wait(&path).await;
    assert_eq!(done["status"], "cancelled");
    assert_eq!(parsers().await, 0);
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Model formats and model redaction read a document's text, behind a URL and uploaded alike
/// (PROMPT.md §2.6).
#[tokio::test(flavor = "multi_thread")]
async fn model_formats_work_on_documents_and_uploads() {
    let s = site().await;
    let llm = fc_llm::testing::ScriptedLlm::new()
        .when(
            "You find personally identifiable information",
            r#"{"entities": [{"text": "Quarterly Report", "type": "PERSON"}]}"#,
        )
        .when("You write faithful summaries", "Revenue grew.")
        .when("You answer questions", "By 12 percent.")
        .when(
            "Extract the product sold",
            r#"{"data": {"isProduct": true, "title": "Report", "variants": [
                {"availability": {"inStock": true}}]}, "confidence": 0.9}"#,
        )
        .when(
            "Extract the food or drink menu",
            r#"{"data": {"isMenu": true, "sections": [{"name": "Tea", "items": []}]},
                "confidence": 0.9}"#,
        )
        .when(
            "precise information-extraction",
            r#"{"data": {"growth": "12 percent"}, "confidence": 0.9}"#,
        );
    let app = support::Setup::new(config(&s), Arc::new(llm.clone()))
        .start()
        .await;
    let formats = json!(["summary", "product", "menu", {"type": "json", "prompt": "How much did revenue grow?"},
        {"type": "question", "question": "How much did revenue grow?"}]);
    let check = |body: &Value| {
        assert_eq!(body["data"]["summary"], "Revenue grew.", "{body}");
        assert_eq!(body["data"]["json"], json!({"growth": "12 percent"}));
        assert_eq!(body["data"]["answer"], "By 12 percent.");
        assert_eq!(body["data"]["product"]["title"], "Report");
        assert_eq!(body["data"]["menu"]["sections"][0]["name"], "Tea");
        // The Markdown the model read was not asked for.
        assert!(body["data"].get("markdown").is_none(), "{body}");
    };

    let url = s.url("/report.pdf").to_string();
    let (status, body) = app
        .post("/v2/scrape", json!({"url": url, "formats": formats}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/scrape", 200, &body);
    check(&body);

    let upload = async |options: Value| {
        let boundary = "x-boundary";
        let mut form = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"options\"\r\n\r\n{options}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"report.docx\"\r\n\r\n"
        )
        .into_bytes();
        form.extend(
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs/report.docx"),
            )
            .unwrap(),
        );
        form.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
        let request = Request::post("/v2/parse")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(form))
            .unwrap();
        let response = app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_conforms("POST", "/parse", 200, &body);
        body
    };
    check(&upload(json!({"formats": formats})).await);
    // Every call so far was given the document's own text.
    let asked = llm.requests();
    assert_eq!(asked.len(), 10);
    for request in &asked {
        let text = format!("{request:?}");
        assert!(text.contains("Quarterly Report"), "{text}");
    }

    // The default redaction mode asks the model, and what it names is gone.
    let body = upload(json!({"redactPII": {"entities": ["PERSON"]}})).await;
    let markdown = body["data"]["markdown"].as_str().unwrap();
    assert!(!markdown.contains("Quarterly Report"), "{markdown}");
    assert!(markdown.contains("Revenue grew"), "{markdown}");
    app.stop.cancel();
}

/// `/v2/extract` reads documents with the request's `parsers`.
#[tokio::test(flavor = "multi_thread")]
async fn extract_reads_documents_as_the_parsers_option_says() {
    let s = site().await;
    let llm = fc_llm::testing::ScriptedLlm::new().when(
        "precise information-extraction",
        r#"{"data": {"growth": "12 percent"}, "confidence": 0.9}"#,
    );
    let app = support::Setup::new(config(&s), Arc::new(llm.clone()))
        .start()
        .await;
    let url = s.url("/report.pdf").to_string();
    let extract = async |parsers: Value| {
        let body = app
            .run(
                "/v2/extract",
                json!({"urls": [url], "prompt": "growth", "scrapeOptions": {"parsers": parsers}}),
            )
            .await;
        let shown = llm.requests().pop().map(|r| format!("{r:?}"));
        (body, shown.unwrap_or_default())
    };
    for (parsers, last_page) in [
        (json!(["pdf", "image"]), true),
        (json!([{"type": "pdf", "mode": "auto"}]), true),
        (
            json!([{"type": "pdf", "mode": "fast", "maxPages": 1}]),
            false,
        ),
    ] {
        let (body, shown) = extract(parsers.clone()).await;
        assert_eq!(body["status"], "completed", "{parsers}: {body}");
        assert_eq!(body["data"], json!({"growth": "12 percent"}), "{parsers}");
        assert!(shown.contains("Revenue grew by 12 percent"), "{parsers}");
        assert_eq!(shown.contains("approx"), last_page, "{parsers}: {shown}");
    }
    // The file has text, so forcing OCR without an engine must fail rather than fall back.
    let asked = llm.requests().len();
    let (body, _) = extract(json!([{"type": "pdf", "mode": "ocr"}, {"type": "image"}])).await;
    assert_ne!(body["data"], json!({"growth": "12 percent"}), "{body}");
    assert_eq!(
        llm.requests().len(),
        asked,
        "nothing was read, so nothing was asked"
    );
    app.stop.cancel();
}
