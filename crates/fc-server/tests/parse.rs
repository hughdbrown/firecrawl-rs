//! `POST /v2/parse` and `GET /v2/parse/formats` (PROMPT.md §2.6, M7).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use base64::Engine as _;
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::{JobId, PrincipalId, SystemClock};
use fc_docparse::DocumentPool;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const BOUNDARY: &str = "ferrocrawl-test-boundary";

fn corpus(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/docs")
            .join(name),
    )
    .unwrap()
}

fn config() -> Config {
    let mut config = test_config(&[]);
    config.ocr.model_dir = "/nonexistent/ocr-models".into();
    config
}

async fn app_with(config: Config, hung_parser: bool) -> (Router, AppState) {
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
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
    (as_client(router(state.clone())), state)
}

async fn app(config: Config) -> (Router, AppState) {
    app_with(config, false).await
}

enum Part<'a> {
    File(&'a str, &'a str, &'a [u8]),
    Options(&'a str),
    Other(&'a str, &'a str),
}

fn form(parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        match part {
            Part::File(name, kind, bytes) => {
                body.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\
                         Content-Type: {kind}\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(bytes);
            }
            Part::Options(json) => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"options\"\r\n\r\n{json}")
                    .as_bytes(),
            ),
            Part::Other(name, value) => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}")
                    .as_bytes(),
            ),
        }
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

fn upload(body: Body, key: Option<&str>) -> Request<Body> {
    let mut req = Request::builder().method("POST").uri("/v2/parse").header(
        "content-type",
        format!("multipart/form-data; boundary={BOUNDARY}"),
    );
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    req.body(body).unwrap()
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

async fn parse(app: &Router, parts: &[Part<'_>]) -> (StatusCode, Value) {
    let (status, _, body) = send(app, upload(Body::from(form(parts)), None)).await;
    (status, body)
}

#[tokio::test]
async fn an_uploaded_document_is_parsed_into_the_contract_shape() {
    let (app, _) = app(config()).await;
    let pdf = corpus("report.pdf");
    let (status, body) = parse(
        &app,
        &[
            Part::File("report.pdf", "application/pdf", &pdf),
            Part::Options(
                r#"{"formats": ["markdown", {"type": "html"}],
                    "parsers": [{"type": "pdf", "mode": "fast", "maxPages": 2, "pages": true,
                                 "blocks": true, "pageMarkers": true}],
                    "origin": "api", "integration": null}"#,
            ),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/parse", 200, &body);
    let data = &body["data"];
    let markdown = data["markdown"].as_str().unwrap();
    assert!(markdown.starts_with("# Quarterly Report"), "{markdown}");
    assert!(markdown.contains("<!-- page 2 -->"));
    assert!(data["html"].as_str().unwrap().contains("<table"));
    assert_eq!(data["pages"].as_array().unwrap().len(), 2);
    assert_eq!(data["blocks"][0]["pageNumber"], 1);
    let meta = &data["metadata"];
    assert_eq!(meta["title"], "Quarterly Report");
    assert_eq!(meta["sourceFile"], "report.pdf");
    assert_eq!(meta["contentType"], "application/pdf");
    assert_eq!(meta["numPages"], 2);
    assert!(meta["totalPages"].as_u64().unwrap() > 2);
    assert_eq!(meta["statusCode"], 200);
    // An upload has no URL to report.
    assert!(meta.get("sourceURL").is_none() && meta.get("url").is_none());
}

#[tokio::test]
async fn parts_may_come_in_any_order_and_options_are_optional() {
    let (app, _) = app(config()).await;
    let csv = corpus("sales.csv");
    let file = || Part::File("sales.csv", "application/octet-stream", &csv);
    let options = || Part::Options(r#"{"formats": ["markdown", "links", "images", "rawHtml"]}"#);
    for parts in [
        vec![file(), options()],
        vec![options(), file()],
        vec![Part::Other("note", "ignored"), options(), file()],
    ] {
        let (status, body) = parse(&app, &parts).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_conforms("POST", "/parse", 200, &body);
        let data = &body["data"];
        assert!(
            data["markdown"]
                .as_str()
                .unwrap()
                .contains("| North | 1200 | 8% |")
        );
        assert!(data["rawHtml"].as_str().unwrap().contains("<table"));
        assert!(data["links"].is_array() && data["images"].is_array());
        // The real type is detected; the client's guess is not echoed.
        assert_eq!(data["metadata"]["contentType"], "text/csv");
    }
    let (status, body) = parse(&app, &[file()]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["markdown"].is_string() && body["data"].get("links").is_none());
}

#[tokio::test]
async fn uploaded_html_goes_through_the_page_pipeline() {
    let (app, _) = app(config()).await;
    let html = b"<html><head><title>T</title></head><body><nav>Menu</nav><main><h1>Doc</h1>\
        <p class=\"keep\">Kept words here.</p><p class=\"drop\">Dropped words.</p>\
        <a href=\"https://example.test/x\">x</a>\
        <img alt=\"dot\" src=\"data:image/png;base64,AAAA\"></main></body></html>";
    let file = || Part::File("page.html", "text/html", html);
    let (_, body) = parse(
        &app,
        &[
            Part::Options(
                r#"{"formats": ["markdown", "html", "rawHtml", "links", "images",
                        {"type": "highlights", "query": "kept"},
                        {"type": "attributes", "selectors": [{"selector": "a", "attribute": "href"}]}],
                    "excludeTags": [".drop"]}"#,
            ),
            file(),
        ],
    )
    .await;
    assert_conforms("POST", "/parse", 200, &body);
    let data = &body["data"];
    let markdown = data["markdown"].as_str().unwrap();
    assert!(markdown.contains("# Doc") && markdown.contains("Kept words"));
    assert!(
        !markdown.contains("Menu") && !markdown.contains("Dropped"),
        "{markdown}"
    );
    assert!(!markdown.contains("base64"), "{markdown}");
    assert!(data["rawHtml"].as_str().unwrap().contains("<nav>"));
    assert!(!data["html"].as_str().unwrap().contains("<nav>"));
    assert_eq!(data["links"], json!(["https://example.test/x"]));
    assert!(data["images"].is_array(), "{data}");
    assert!(data["highlights"].as_str().unwrap().contains("Kept words"));
    assert_eq!(
        data["attributes"][0]["values"],
        json!(["https://example.test/x"])
    );
    assert_eq!(data["metadata"]["title"], "T");
    let (_, body) = parse(
        &app,
        &[
            Part::Options(r#"{"onlyMainContent": false, "includeTags": ["nav", ".keep"]}"#),
            file(),
        ],
    )
    .await;
    let markdown = body["data"]["markdown"].as_str().unwrap();
    assert!(markdown.contains("Menu") && markdown.contains("Kept") && !markdown.contains("# Doc"));
}

#[tokio::test]
async fn bad_requests_have_the_documented_error_shape() {
    let (app, _) = app(config()).await;
    let txt = || Part::File("a.txt", "text/plain", b"hello");
    for (parts, needle) in [
        (vec![], "file"),
        (vec![Part::Options("{}")], "file"),
        (vec![Part::File("a.txt", "text/plain", b"")], "empty"),
        (vec![txt(), txt()], "exactly one"),
        (
            vec![Part::Options("{}"), Part::Options("{}"), txt()],
            "exactly one",
        ),
        (vec![Part::Options("{nope"), txt()], "JSON"),
        (vec![Part::Options("[]"), txt()], "object"),
        (
            vec![Part::Options(r#"{"formats": ["screenshot"]}"#), txt()],
            "screenshot",
        ),
        (
            vec![Part::Options(r#"{"formats": ["audio"]}"#), txt()],
            "audio",
        ),
        (
            vec![Part::Options(r#"{"actions": [{"type": "scrape"}]}"#), txt()],
            "actions",
        ),
        (
            vec![Part::Options(r#"{"proxy": "enhanced"}"#), txt()],
            "proxy",
        ),
        (
            vec![Part::Options(r#"{"domainTools": true}"#), txt()],
            "domainTools",
        ),
        (
            vec![Part::Options(r#"{"timeout": 300001}"#), txt()],
            "timeout",
        ),
        (
            vec![Part::File(
                "a.bin",
                "application/octet-stream",
                b"\x7fELF\x01",
            )],
            "unsupported",
        ),
        (
            vec![Part::File("a.pdf", "application/pdf", b"%PDF-1.7 junk")],
            "pdf",
        ),
    ] {
        let (status, body) = parse(&app, &parts).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_conforms("POST", "/parse", 400, &body);
        assert_eq!(body["code"], "BAD_REQUEST");
        assert!(
            body["error"].as_str().unwrap().contains(needle),
            "{needle}: {body}"
        );
    }
    // Not a multipart request at all, and a truncated one.
    let json = Request::builder()
        .method("POST")
        .uri("/v2/parse")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let truncated = upload(Body::from(form(&[txt()])[..80].to_vec()), None);
    for req in [json, truncated] {
        let (status, _, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_conforms("POST", "/parse", 400, &body);
        assert!(
            body["error"].as_str().unwrap().contains("multipart"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn impossible_documents_have_documented_codes() {
    let (app, _) = app(config()).await;
    let (scan, png) = (corpus("scanned.pdf"), corpus("text.png"));
    for (parts, status, code) in [
        (
            vec![
                Part::Options(r#"{"parsers": [{"type": "pdf", "mode": "fast"}]}"#),
                Part::File("scan.pdf", "application/pdf", &scan),
            ],
            422,
            "UNPROCESSABLE_ENTITY",
        ),
        (
            vec![Part::File("scan.pdf", "application/pdf", &scan)],
            503,
            "SERVICE_UNAVAILABLE",
        ),
        (
            vec![
                // A PDF-only list does not turn image OCR off for uploads.
                Part::Options(r#"{"parsers": [{"type": "pdf"}]}"#),
                Part::File("text.png", "image/png", &png),
            ],
            503,
            "SERVICE_UNAVAILABLE",
        ),
    ] {
        let (got, body) = parse(&app, &parts).await;
        assert_eq!(got.as_u16(), status, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["success"], false);
    }
}

#[tokio::test]
async fn parsers_off_returns_the_file() {
    let (app, _) = app(config()).await;
    let pdf = corpus("report.pdf");
    let (status, body) = parse(
        &app,
        &[
            Part::Options(r#"{"parsers": []}"#),
            Part::File("report.pdf", "application/pdf", &pdf),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms("POST", "/parse", 200, &body);
    assert_eq!(
        body["data"]["rawBase64"].as_str().unwrap(),
        base64::engine::general_purpose::STANDARD.encode(&pdf)
    );
    assert!(body["data"].get("markdown").is_none());
}

#[tokio::test]
async fn size_limits_apply_while_streaming() {
    let mut small = config();
    small.budgets.max_upload_bytes = 3 * 1024 * 1024;
    // Far below the upload limit: `/v2/parse` has its own.
    small.server.max_body_bytes = 64 * 1024;
    let (app, _) = app(small).await;
    let fits = vec![b'a'; 2 * 1024 * 1024];
    for parts in [
        // Spooled to disk, and (options unknown until the end) kept in memory.
        vec![
            Part::Options("{}"),
            Part::File("a.txt", "text/plain", &fits),
        ],
        vec![
            Part::File("a.txt", "text/plain", &fits),
            Part::Options("{}"),
        ],
        vec![
            Part::Options(r#"{"zeroDataRetention": true}"#),
            Part::File("a.txt", "text/plain", &fits),
        ],
    ] {
        let (status, body) = parse(&app, &parts).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["markdown"].as_str().unwrap().len(), fits.len());
    }
    let over = vec![b'a'; 3 * 1024 * 1024 + 1];
    let way_over = vec![b'a'; 6 * 1024 * 1024];
    let long_options = format!("{{\"x\": \"{}\"}}", "a".repeat(1024 * 1024));
    for parts in [
        vec![
            Part::Options("{}"),
            Part::File("a.txt", "text/plain", &over),
        ],
        vec![Part::File("a.txt", "text/plain", &way_over)],
        vec![Part::Other("junk", std::str::from_utf8(&way_over).unwrap())],
        vec![Part::Options(&long_options)],
    ] {
        let (status, body) = parse(&app, &parts).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["code"], "PAYLOAD_TOO_LARGE");
        assert_eq!(body["success"], false);
    }
    // One byte over is stopped while it is being received, not after it was all taken in.
    let (_, body) = parse(&app, &[Part::File("a.txt", "text/plain", &over)]).await;
    assert_eq!(
        body["error"],
        "Payload Too Large: files may be at most 3145728 bytes"
    );
}

/// A body that sends `head` and then never finishes.
fn stalled(head: Vec<u8>) -> Body {
    let stream = futures::StreamExt::chain(
        futures::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(head)) }),
        futures::stream::pending(),
    );
    Body::from_stream(stream)
}

#[tokio::test]
async fn stalled_and_concurrent_uploads_are_bounded() {
    let mut cfg = config();
    cfg.budgets.max_concurrent_uploads = 1;
    cfg.fetch.timeouts_ms.queue = 200;
    cfg.fetch.timeouts_ms.body_idle = 1500;
    let (app, _) = app(cfg).await;
    let head = form(&[Part::File("a.txt", "text/plain", b"hello")])[..120].to_vec();
    let slow = {
        let app = app.clone();
        tokio::spawn(async move { send(&app, upload(stalled(head), None)).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, body) = parse(&app, &[Part::File("b.txt", "text/plain", b"x")]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_conforms("POST", "/parse", 429, &body);
    assert_eq!(body["code"], "CONCURRENCY_LIMIT_REACHED");
    let (status, _, body) = slow.await.unwrap();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert_eq!(body["code"], "SCRAPE_TIMEOUT");
    // The slot is free again.
    let (status, _) = parse(&app, &[Part::File("b.txt", "text/plain", b"x")]).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_timeout_option_bounds_parsing() {
    let (app, _) = app_with(config(), true).await;
    let started = std::time::Instant::now();
    let (status, body) = parse(
        &app,
        &[
            Part::Options(r#"{"timeout": 700}"#),
            Part::File("a.txt", "text/plain", b"hello"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert_eq!(body["code"], "SCRAPE_TIMEOUT");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn redaction_applies_to_uploads() {
    let (app, _) = app(config()).await;
    let csv = b"name,email\nAda,ada@example.com\n";
    for (options, redacted) in [
        ("{}", false),
        (
            r#"{"redactPII": {"mode": "fast", "replaceStyle": "mask"}}"#,
            true,
        ),
    ] {
        let (status, body) = parse(
            &app,
            &[Part::Options(options), Part::File("c.csv", "text/csv", csv)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let markdown = body["data"]["markdown"].as_str().unwrap();
        assert!(markdown.contains("Ada"));
        assert_eq!(
            !markdown.contains("ada@example.com"),
            redacted,
            "{markdown}"
        );
    }
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[tokio::test]
async fn results_belong_to_their_caller_and_no_content_is_stored() {
    let mut cfg = config();
    cfg.server.api_keys = ["alice", "bob"]
        .map(|p| ApiKeyConfig {
            principal: p.into(),
            key_sha256: sha256_hex(&format!("fc-{p}")),
        })
        .to_vec();
    let (app, state) = app(cfg).await;
    let body = || Body::from(form(&[Part::File("a.txt", "text/plain", b"secret words")]));
    for key in [None, Some("fc-wrong")] {
        let (status, _, body) = send(&app, upload(body(), key)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
    let (status, _, done) = send(&app, upload(body(), Some("fc-alice"))).await;
    assert_eq!(status, StatusCode::OK);
    let id = done["data"]["metadata"]["scrapeId"].as_str().unwrap();
    let job: JobId = id.parse().unwrap();
    let now = fc_core::Clock::now_utc(&SystemClock);
    let record = |who: &'static str, job: JobId| {
        let store = state.store.clone();
        async move {
            store
                .get_scrape(job, &PrincipalId::new(who), now)
                .await
                .unwrap()
        }
    };
    // The ID is owned; the content is nowhere.
    assert!(record("alice", job).await.unwrap().document.is_none());
    assert!(record("bob", job).await.is_none());
    for key in ["fc-alice", "fc-bob"] {
        let req = Request::builder()
            .uri(format!("/v2/scrape/{id}"))
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "NOT_FOUND");
    }
    // Under zero data retention even the ID is not recorded.
    let zdr = form(&[
        Part::File("a.txt", "text/plain", b"secret words"),
        Part::Options(r#"{"zeroDataRetention": true}"#),
    ]);
    let (status, _, done) = send(&app, upload(Body::from(zdr), Some("fc-alice"))).await;
    assert_eq!(status, StatusCode::OK);
    let job: JobId = done["data"]["metadata"]["scrapeId"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(record("alice", job).await.is_none());
}

#[tokio::test]
async fn formats_lists_what_can_be_parsed_right_now() {
    let get = || {
        Request::builder()
            .uri("/v2/parse/formats")
            .body(Body::empty())
            .unwrap()
    };
    let (app, _) = app(config()).await;
    let (status, headers, body) = send(&app, get()).await;
    assert_eq!(status, StatusCode::OK);
    assert_conforms("GET", "/parse/formats", 200, &body);
    assert_eq!(headers["cache-control"], "private, max-age=3600");
    let formats = body["data"]["formats"].as_array().unwrap();
    let find = |name: &str| formats.iter().find(|f| f["format"] == name).unwrap();
    assert_eq!(
        find("docx"),
        &json!({
            "format": "docx", "kind": "document", "extensions": [".docx", ".docm"],
            "mimeTypes": [
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "application/vnd.ms-word.document.macroenabled.12"
            ],
            "available": true
        })
    );
    for image in ["png", "jpg", "jp2", "tiff", "gif", "bmp", "webp", "avif"] {
        assert_eq!(find(image)["kind"], "image");
        assert_eq!(find(image)["available"], false, "{image}: no OCR here");
    }
    // Every extension the pinned operation documents is listed.
    let listed = body.to_string();
    for ext in [
        ".html", ".htm", ".xhtml", ".pdf", ".docx", ".doc", ".docm", ".odt", ".ods", ".odp",
        ".rtf", ".xlsx", ".xls", ".xlsm", ".xlsb", ".pptx", ".ppt", ".pptm", ".epub", ".csv",
    ] {
        assert!(listed.contains(&format!("\"{ext}\"")), "{ext}");
    }
    // With OCR models in place images become available.
    let dir = tempfile::tempdir().unwrap();
    for model in ["text-detection.onnx", "text-recognition.onnx"] {
        std::fs::write(dir.path().join(model), b"model").unwrap();
    }
    let mut cfg = config();
    cfg.ocr.model_dir = dir.path().display().to_string();
    let (app, _) = app_with(cfg, false).await;
    let (_, _, body) = send(&app, get()).await;
    let formats = body["data"]["formats"].as_array().unwrap();
    assert!(formats.iter().all(|f| f["available"] == true), "{body}");
}
