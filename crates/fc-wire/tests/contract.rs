//! Wire responses validated against the pinned Firecrawl v2 contract.

use fc_core::scrape::{ActionResults, AttributeResult, Document, Metadata};
use fc_core::{ErrorCode, FcError};
use fc_testkit::assert_conforms;
use fc_wire::{error_body, scrape_response};

fn full_document() -> Document {
    Document {
        markdown: Some("# Title".into()),
        html: Some("<h1>Title</h1>".into()),
        raw_html: Some("<html><h1>Title</h1></html>".into()),
        links: Some(vec!["https://example.com/a".into()]),
        images: Some(vec!["https://example.com/i.png".into()]),
        attributes: Some(vec![AttributeResult {
            selector: "a".into(),
            attribute: "href".into(),
            values: vec!["/a".into()],
        }]),
        screenshot: Some("https://files.example/x.png".into()),
        summary: Some("A page.".into()),
        actions: Some(ActionResults {
            screenshots: vec!["https://files.example/a.png".into()],
            scrapes: vec![("https://example.com".into(), "<html/>".into())],
            javascript_returns: vec![serde_json::json!(42)],
            pdfs: vec![],
        }),
        metadata: Metadata {
            title: Some("Title".into()),
            source_url: "https://example.com".into(),
            url: "https://example.com/".into(),
            status_code: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            ..Metadata::default()
        },
        ..Document::default()
    }
}

#[test]
fn scrape_response_conforms_to_contract() {
    assert_conforms("POST", "/scrape", 200, &scrape_response(&full_document()));
}

#[test]
fn error_bodies_conform_to_contract() {
    for (code, status) in [
        (ErrorCode::BadRequest, 400),
        (ErrorCode::PromptInjectionDetected, 403),
        (ErrorCode::NoCachedData, 404),
        (ErrorCode::RateLimited, 429),
        (ErrorCode::Internal, 500),
    ] {
        let body = error_body(&FcError::new(code, "message"));
        assert_conforms("POST", "/scrape", status, &body);
    }
}
