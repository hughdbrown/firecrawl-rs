//! Documents and images through the scrape pipeline (PROMPT.md M7).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Path as UrlPath;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use fc_core::config::Config;
use fc_core::scrape::{Document, ScrapeRequest};
use fc_core::{ErrorCode, FcResult, PrincipalId, SystemClock};
use fc_docparse::DocumentPool;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::{Scraper, StoredSourceCache};
use fc_store::Store;
use fc_testkit::{FixtureServer, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn corpus(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/docs")
            .join(name),
    )
    .unwrap()
}

/// A one-page PDF with an email address in its text.
fn pdf_with_email() -> Vec<u8> {
    use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
    let [catalog, tree, page, font, content] = [1, 2, 3, 4, 5].map(Ref::new);
    let mut pdf = Pdf::new();
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).kids([page]).count(1);
    let mut p = pdf.page(page);
    p.media_box(Rect::new(0.0, 0.0, 400.0, 200.0))
        .parent(tree)
        .contents(content);
    p.resources().fonts().pair(Name(b"F1"), font);
    p.finish();
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(20.0, 100.0);
    c.show(Str(b"Write to ops@example.com about the invoice."));
    c.end_text();
    pdf.stream(content, &c.finish());
    pdf.finish()
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("pdf") => "application/pdf",
        Some("csv") => "text/csv",
        Some("png") => "image/png",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("epub") => "application/epub+zip",
        Some("rtf") => "application/rtf",
        Some("html") => "text/html",
        // Deliberately unhelpful, as many servers are.
        _ => "application/octet-stream",
    }
}

async fn serve(UrlPath(name): UrlPath<String>) -> Response {
    let body = match name.as_str() {
        "email.pdf" => pdf_with_email(),
        "contacts.csv" => b"name,email\nAda,ada@example.com\n".to_vec(),
        "login.pdf" => b"<!DOCTYPE html><html><head><title>Sign in</title></head><body><main><h1>Sign in</h1><p>Please.</p></main></body></html>".to_vec(),
        "archive.zip" => b"PK\x03\x04 not really".to_vec(),
        "missing.pdf" => {
            return (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html")], "<p>gone</p>")
                .into_response();
        }
        "robots.txt" => return StatusCode::NOT_FOUND.into_response(),
        _ => corpus(&name),
    };
    ([(header::CONTENT_TYPE, content_type(&name))], body).into_response()
}

async fn site() -> FixtureServer {
    FixtureServer::start(Router::new().route("/{name}", get(serve))).await
}

fn config(site: &FixtureServer) -> Config {
    let mut config = test_config(&[site.port()]);
    config.ocr.model_dir = "/nonexistent/ocr-models".into();
    config
}

fn scraper(config: Config) -> Scraper {
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    Scraper::new(Arc::new(config), fetcher, robots, None)
}

fn request(site: &FixtureServer, name: &str, options: Value) -> ScrapeRequest {
    let mut body = options;
    body["url"] = json!(site.url(&format!("/{name}")).as_str());
    fc_wire::parse_scrape_request(&body).unwrap()
}

async fn scrape(site: &FixtureServer, name: &str, options: Value) -> FcResult<Document> {
    scraper(config(site))
        .scrape(&request(site, name, options), &CancellationToken::new())
        .await
}

#[tokio::test]
async fn every_document_kind_is_routed_by_type_signature_or_name() {
    let s = site().await;
    for (name, expected) in [
        ("report.pdf", "# Quarterly Report"),
        ("report.docx", "## Highlights"),
        ("report.doc", "See the full dataset."),
        ("report.odt", "Quarterly Report"),
        ("report.rtf", "## Highlights"),
        ("deck.pptx", "Source: finance team"),
        ("deck.ppt", "Source: finance team"),
        ("deck.odp", "## Quarterly Report"),
        ("sales.xlsx", "## Sales"),
        ("sales.xls", "## Sales"),
        ("sales.xlsb", "## Sales"),
        ("sales.ods", "| South | 950 | 15% |"),
        ("sales.csv", "| Region | Revenue | Growth |"),
        ("book.epub", "## Notes"),
    ] {
        let doc = scrape(&s, name, json!({})).await.unwrap();
        let markdown = doc.markdown.unwrap();
        assert!(markdown.contains(expected), "{name}: {markdown}");
        assert_eq!(
            doc.metadata.provider.as_deref(),
            Some("ferrocrawl-document"),
            "{name}"
        );
        assert_eq!(doc.metadata.status_code, 200);
        assert_eq!(
            doc.metadata.content_type.as_deref(),
            Some(content_type(name))
        );
        // Office and PDF files are leaves for crawl discovery.
        assert!(doc.discovery.links.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn pdf_parser_options_reach_the_document() {
    let s = site().await;
    let doc = scrape(
        &s,
        "report.pdf",
        json!({"parsers": [{"type": "pdf", "maxPages": 2, "pages": true, "blocks": true,
                            "pageMarkers": true}]}),
    )
    .await
    .unwrap();
    assert_eq!(doc.metadata.title.as_deref(), Some("Quarterly Report"));
    assert_eq!(doc.metadata.num_pages, Some(2));
    assert!(doc.metadata.extra["totalPages"].as_u64().unwrap() > 2);
    let pages = doc.pages.unwrap();
    assert_eq!(pages.iter().map(|p| p.0).collect::<Vec<_>>(), [1, 2]);
    let markdown = doc.markdown.unwrap();
    assert!(markdown.contains("\n\n---\n\n<!-- page 2 -->\n\n"));
    // Blocks are grounded: a span is exactly the block's content in the Markdown.
    let chars: Vec<char> = markdown.chars().collect();
    let blocks = doc.blocks.unwrap();
    let mut grounded = 0;
    for item in blocks
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|page| page["items"].as_array().unwrap())
    {
        if let Some(span) = item["markdownSpan"].as_array() {
            let [a, b] = [0, 1].map(|i| usize::try_from(span[i].as_u64().unwrap()).unwrap());
            let text: String = chars[a..b].iter().collect();
            assert_eq!(text, item["content"].as_str().unwrap());
            grounded += 1;
        }
    }
    assert!(grounded > 3);
    // Neither appears unless asked for.
    let plain = scrape(&s, "report.pdf", json!({})).await.unwrap();
    assert!(plain.pages.is_none() && plain.blocks.is_none());
    assert_eq!(
        Some(u64::from(plain.metadata.num_pages.unwrap())),
        plain.metadata.extra["totalPages"].as_u64()
    );
}

#[tokio::test]
async fn pdf_modes_fail_explicitly_when_text_or_ocr_is_missing() {
    let s = site().await;
    let mode = |m: &str| json!({"parsers": [{"type": "pdf", "mode": m}]});
    let fast = scrape(&s, "scanned.pdf", mode("fast")).await.unwrap_err();
    assert_eq!(fast.code, ErrorCode::Unprocessable);
    for m in ["auto", "ocr"] {
        let err = scrape(&s, "scanned.pdf", mode(m)).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ServiceUnavailable, "{m}");
        assert!(err.message.contains("doctor"), "{}", err.message);
    }
    let fast = scrape(&s, "report.pdf", mode("fast")).await.unwrap();
    assert!(fast.markdown.unwrap().contains("Quarterly Report"));
    // A mixed document keeps what it can read and says what it skipped.
    let mixed = scrape(&s, "mixed.pdf", json!({})).await.unwrap();
    assert!(mixed.markdown.unwrap().contains("Cover page"));
    assert!(mixed.warnings.iter().any(|w| w.contains("no OCR engine")));
}

#[tokio::test]
async fn parsers_turned_off_return_the_file_or_an_explicit_error() {
    let s = site().await;
    let raw = base64::engine::general_purpose::STANDARD.encode(corpus("report.pdf"));
    for parsers in [json!([]), json!(["image"])] {
        let doc = scrape(&s, "report.pdf", json!({"parsers": parsers}))
            .await
            .unwrap();
        assert_eq!(doc.raw_base64.as_deref(), Some(raw.as_str()));
        assert!(doc.markdown.is_none());
    }
    for parsers in [json!([]), json!(["pdf"])] {
        let err = scrape(&s, "text.png", json!({"parsers": parsers}))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedSite, "{parsers}");
    }
    // On, but nothing can read it.
    let err = scrape(&s, "text.png", json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ServiceUnavailable);
    // Parsers do not affect the other document types.
    let doc = scrape(&s, "report.docx", json!({"parsers": []}))
        .await
        .unwrap();
    assert!(doc.markdown.is_some());
}

#[tokio::test]
async fn raw_bytes_need_no_parser() {
    let s = site().await;
    for name in ["text.png", "scanned.pdf", "archive.zip"] {
        let doc = scrape(&s, name, json!({"formats": ["rawBase64"]}))
            .await
            .unwrap();
        assert!(doc.raw_base64.is_some() && doc.markdown.is_none(), "{name}");
    }
    let err = scrape(&s, "archive.zip", json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedSite);
}

#[tokio::test]
async fn the_other_formats_come_from_the_parsed_document() {
    let s = site().await;
    let doc = scrape(
        &s,
        "report.docx",
        json!({"formats": ["html", "rawHtml", "links", "images", "rawBase64",
                           {"type": "highlights", "query": "revenue"},
                           {"type": "attributes", "selectors": [{"selector": "a", "attribute": "href"}]}]}),
    )
    .await
    .unwrap();
    assert!(doc.html.unwrap().contains("<h"));
    assert!(doc.raw_html.unwrap().contains("<h"));
    assert!(
        doc.links
            .unwrap()
            .contains(&"https://example.test/data".to_owned())
    );
    assert!(doc.images.is_some() && doc.raw_base64.is_some());
    assert!(doc.highlights.unwrap().to_lowercase().contains("revenue"));
    assert_eq!(
        doc.attributes.unwrap()[0].values,
        ["https://example.test/data"]
    );
    assert!(doc.markdown.is_none(), "markdown was not requested");
}

#[tokio::test]
async fn a_web_page_served_as_a_document_is_still_a_web_page() {
    let s = site().await;
    let doc = scrape(&s, "login.pdf", json!({})).await.unwrap();
    assert!(doc.markdown.unwrap().contains("# Sign in"));
    let missing = scrape(&s, "missing.pdf", json!({})).await.unwrap();
    assert_eq!(missing.metadata.status_code, 404);
}

#[tokio::test]
async fn redaction_covers_markdown_pages_and_blocks() {
    let s = site().await;
    let redact = json!({"redactPII": {"mode": "fast"},
        "parsers": [{"type": "pdf", "pages": true, "blocks": true}]});
    let plain = scrape(&s, "email.pdf", json!({})).await.unwrap();
    assert!(plain.markdown.unwrap().contains("ops@example.com"));
    let doc = scrape(&s, "email.pdf", redact).await.unwrap();
    let wire = fc_wire::document_to_wire(&doc);
    assert!(!wire.to_string().contains("ops@example.com"), "{wire}");
    assert!(wire["markdown"].as_str().unwrap().contains("Write to"));
    assert!(
        wire["pages"][0]["markdown"]
            .as_str()
            .unwrap()
            .contains("Write to")
    );
    let item = &wire["blocks"][0]["items"][0];
    assert!(item["content"].as_str().unwrap().contains("Write to"));
    assert_eq!(item["markdownSpan"], Value::Null);
    let csv = scrape(&s, "contacts.csv", json!({"redactPII": {"mode": "fast"}}))
        .await
        .unwrap();
    assert!(!csv.markdown.unwrap().contains("ada@example.com"));
}

#[tokio::test]
async fn documents_are_cached_as_source_and_parsed_again_on_a_hit() {
    let s = site().await;
    let cache = Arc::new(StoredSourceCache::new(
        Store::in_memory().await.unwrap(),
        16,
        16,
    ));
    let scraper = scraper(config(&s))
        .with_clock(Arc::new(SystemClock))
        .with_source_cache(cache);
    let cancel = CancellationToken::new();
    let run = |options: Value| {
        let (scraper, req, cancel) = (
            scraper.clone(),
            request(&s, "email.pdf", options),
            cancel.clone(),
        );
        async move { scraper.scrape(&req, &cancel).await.unwrap() }
    };
    let miss = run(json!({})).await;
    assert_eq!(miss.metadata.cache_state, Some("miss"));
    let hit = run(json!({})).await;
    assert_eq!(hit.metadata.cache_state, Some("hit"));
    assert_eq!(hit.markdown, miss.markdown);
    assert_eq!(hit.metadata.num_pages, Some(1));
    assert_eq!(s.hits("/email.pdf"), 1);
    // A hit is redacted like a miss.
    let redacted = run(json!({"redactPII": {"mode": "fast"}})).await;
    assert_eq!(redacted.metadata.cache_state, Some("hit"));
    assert!(!redacted.markdown.unwrap().contains("ops@example.com"));
    // `parsers` changes the source variant.
    let off = run(json!({"parsers": []})).await;
    assert_eq!(off.metadata.cache_state, Some("miss"));
    assert_eq!(s.hits("/email.pdf"), 2);
    // ZDR neither reads nor writes the cache.
    let zdr = run(json!({"zeroDataRetention": true})).await;
    assert_eq!(zdr.metadata.cache_state, Some("miss"));
    assert_eq!(zdr.markdown, miss.markdown);
    assert_eq!(s.hits("/email.pdf"), 3);
}

#[tokio::test]
async fn budgets_bound_documents() {
    let s = site().await;
    let mut limited = config(&s);
    limited.budgets.max_pdf_pages = 1;
    let doc = scraper(limited)
        .scrape(
            &request(&s, "report.pdf", json!({})),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(doc.metadata.num_pages, Some(1));
    assert!(doc.warnings.iter().any(|w| w.contains("page budget")));
    let mut limited = config(&s);
    limited.budgets.max_document_expanded_bytes = 64;
    let err = scraper(limited)
        .scrape(
            &request(&s, "report.docx", json!({})),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PayloadTooLarge);
}

#[tokio::test]
async fn a_parser_that_hangs_is_killed_at_the_request_timeout() {
    let s = site().await;
    let cfg = config(&s);
    let pool = DocumentPool::with_worker(
        &cfg,
        "/bin/sh".into(),
        vec!["-c".into(), "sleep 300".into()],
    );
    let scraper = scraper(cfg).with_documents(pool);
    let started = std::time::Instant::now();
    let err = scraper
        .scrape_as(
            &request(&s, "report.pdf", json!({"timeout": 1500})),
            &PrincipalId::local(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestTimeout);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn waiting_does_not_send_a_document_to_the_browser() {
    let s = site().await;
    // No browser is configured, so this would fail if it needed one.
    let doc = scrape(&s, "report.pdf", json!({"waitFor": 100}))
        .await
        .unwrap();
    assert!(doc.markdown.is_some());
    let err = scrape(&s, "page.html", json!({"waitFor": 100}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BrowserEgressUnavailable);
}
