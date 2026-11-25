//! Wire responses validated against the pinned Firecrawl v2 contract.

use fc_core::scrape::{ActionResults, AttributeResult, ChangeTrackingResult, Document, Metadata};
use fc_core::{ErrorCode, FcError};
use fc_testkit::assert_conforms;
use fc_wire::{error_body, scrape_response};

fn full_document() -> Document {
    Document {
        markdown: Some("# Title".into()),
        html: Some("<h1>Title</h1>".into()),
        raw_html: Some("<html><h1>Title</h1></html>".into()),
        raw_base64: Some("aVR1bGU=".into()),
        audio: Some("https://files.example/a.mp3".into()),
        video: Some("https://files.example/v.mp4".into()),
        answer: Some("A natural-language answer.".into()),
        highlights: Some("Relevant source text.".into()),
        json: Some(serde_json::json!({"title": "Title"})),
        branding: Some(serde_json::json!({
            "colorScheme": "light",
            "logo": "https://files.example/logo.png"
        })),
        product: Some(serde_json::json!({
            "title": "Widget",
            "url": "https://example.com/widget",
            "variants": []
        })),
        menu: Some(serde_json::json!({"isMenu": true, "sections": []})),
        blocks: Some(serde_json::json!([
            {"pageNumber": 1, "width": 800.0, "height": 600.0, "status": "ok", "items": []}
        ])),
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
        pages: Some(vec![(1, "# Page 1".into())]),
        change_tracking: Some(ChangeTrackingResult {
            previous_scrape_at: None,
            change_status: "changed",
            visibility: "visible",
            diff: Some(serde_json::Value::String("- old\n+ new".into())),
            json: None,
        }),
        warnings: vec!["Extraction was approximate.".into()],
        discovery: fc_core::scrape::Discovery::default(),
        metadata: Metadata {
            title: Some("Title".into()),
            source_url: "https://example.com".into(),
            url: "https://example.com/".into(),
            status_code: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            provider: Some("ferrocrawl-http".into()),
            ..Metadata::default()
        },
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

// ---------------------------------------------------------------------------------------------
// M1 contract-example tests: every upstream example, run through our parsers and the schema shim.
// ---------------------------------------------------------------------------------------------

use fc_testkit::Contract;
use serde_json::Value;

type Parser = fn(&Value) -> fc_core::FcResult<()>;

fn parser_for(method: &str, path: &str) -> Option<Parser> {
    Some(match (method, path) {
        // As the server does: provider calls and `domainTools` are taken first.
        ("post", "/scrape") => |v| {
            if v.get("alexandria").is_some() {
                return fc_wire::parse_tool_request(v).map(|_| ());
            }
            let mut body = v.clone();
            fc_wire::take_domain_tools(&mut body)?;
            fc_wire::parse_scrape_request(&body).map(|_| ())
        },
        ("post", "/crawl") => |v| fc_wire::parse_crawl_request(v).map(|_| ()),
        ("post", "/map") => |v| fc_wire::parse_map_request(v).map(|_| ()),
        ("post", "/batch/scrape") => |v| fc_wire::parse_batch_scrape_request(v).map(|_| ()),
        ("post", "/search") => |v| fc_wire::parse_search_request(v).map(|_| ()),
        ("post", "/extract") => |v| fc_wire::parse_extract_request(v).map(|_| ()),
        ("post", "/interact" | "/browser") => |v| fc_wire::parse_session_request(v).map(|_| ()),
        ("post", path) if path.starts_with("/scrape/") && path.ends_with("/interact") => {
            |v| fc_wire::parse_interact_request(v).map(|_| ())
        }
        ("post", path)
            if (path.starts_with("/interact/") || path.starts_with("/browser/"))
                && path.ends_with("/execute") =>
        {
            |v| fc_wire::parse_execute_request(v).map(|_| ())
        }
        _ => return None,
    })
}

/// `example` / `examples.*.value` values under a media-type object.
fn media_examples(media: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(ex) = media.get("example") {
        out.push(ex.clone());
    }
    if let Some(map) = media.get("examples").and_then(Value::as_object) {
        out.extend(map.values().filter_map(|e| e.get("value").cloned()));
    }
    if let Some(ex) = media.get("schema").and_then(|s| s.get("example")) {
        out.push(ex.clone());
    }
    out
}

fn operations() -> Vec<(String, String, Value)> {
    let spec = Contract::v2().spec();
    let mut ops = Vec::new();
    for (path, item) in spec["paths"].as_object().into_iter().flatten() {
        for (method, op) in item.as_object().into_iter().flatten() {
            if matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                ops.push((method.clone(), path.clone(), op.clone()));
            }
        }
    }
    ops
}

#[test]
fn spec_request_examples_parse() {
    let mut checked = 0;
    let mut templates = 0;
    let mut failures = Vec::new();
    for (method, path, op) in operations() {
        let Some(parse) = parser_for(&method, &path) else {
            continue;
        };
        let Some(content) = op.pointer("/requestBody/content/application~1json") else {
            continue;
        };
        for example in media_examples(content) {
            if is_template(&example) {
                templates += 1;
                continue;
            }
            checked += 1;
            if let Err(err) = parse(&example) {
                // Examples that exercise not-yet-built features must say so explicitly.
                if err.code != ErrorCode::FeatureNotImplemented {
                    failures.push(format!("{method} {path}: {} for {example}", err.message));
                }
            }
        }
    }
    assert!(
        checked > 0,
        "no upstream request examples were found (vacuous run)"
    );
    assert!(
        failures.is_empty(),
        "request examples rejected:\n{}",
        failures.join("\n")
    );
    eprintln!("checked {checked} request examples; skipped {templates} placeholder templates");
}

/// Mintlify-generated placeholder examples (`"<string>"` values) are templates, not requests.
fn is_template(example: &Value) -> bool {
    example.to_string().contains("\"<string>\"")
}

/// Upstream response examples that contradict upstream's own schema (documented in
/// docs/CONFLICTS.md). Each entry is `(METHOD path, status)`.
const KNOWN_INCONSISTENT_RESPONSE_EXAMPLES: &[(&str, u16)] = &[
    // The example omits fields its schema requires (disease, ptm, subunit, ...). CONFLICTS C-002.
    ("GET /search/research/proteins", 200),
];

#[test]
fn spec_response_examples_conform_to_their_schemas() {
    let contract = Contract::v2();
    let mut checked = 0;
    let mut failures = Vec::new();
    for (method, path, op) in operations() {
        for (status, response) in op["responses"].as_object().into_iter().flatten() {
            let Ok(code) = status.parse::<u16>() else {
                continue;
            };
            let Some(media) = response.pointer("/content/application~1json") else {
                continue;
            };
            if media.get("schema").is_none() {
                continue;
            }
            for example in media_examples(media) {
                checked += 1;
                let key = format!("{} {path}", method.to_uppercase());
                let violations = contract.violations(&method, &path, code, &example);
                let known = KNOWN_INCONSISTENT_RESPONSE_EXAMPLES.contains(&(key.as_str(), code));
                if !violations.is_empty() && !known {
                    failures.push(format!("{key} {code}: {}", violations.join("; ")));
                }
            }
        }
    }
    assert!(
        checked > 0,
        "no upstream response examples were found (vacuous run)"
    );
    assert!(
        failures.is_empty(),
        "response examples violate their schemas:\n{}",
        failures.join("\n")
    );
}

#[test]
fn shim_rejects_missing_required_fields() {
    // MapResponse.links[] requires `url`: a link object without it must fail validation.
    let body = serde_json::json!({"success": true, "links": [{"title": "no url"}]});
    let violations = Contract::v2().violations("POST", "/map", 200, &body);
    assert!(
        !violations.is_empty(),
        "missing required field was accepted"
    );
}

/// Every request body captured from the pinned official SDKs (fixtures/wire/, M0a) must parse:
/// SDK-only fields such as `origin`, `fastMode` and `deduplicateSimilarURLs` are accepted.
#[test]
fn captured_sdk_requests_parse() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/wire");
    let mut checked = 0;
    let mut unbuilt = 0;
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("fixtures/wire exists") {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let record: Value = serde_json::from_str(line).unwrap();
            let method = record["method"].as_str().unwrap().to_lowercase();
            let op_path = record["path"]
                .as_str()
                .unwrap()
                .trim_start_matches("/v2")
                .to_string();
            let Some(parse) = parser_for(&method, &op_path) else {
                continue;
            };
            checked += 1;
            match parse(&record["body"]) {
                Ok(()) => {}
                // Requests for not-yet-built features (e.g. Alexandria) must say so explicitly.
                Err(err) if err.code == ErrorCode::FeatureNotImplemented => unbuilt += 1,
                Err(err) => failures.push(format!(
                    "{}: {method} {op_path}: {}",
                    path.display(),
                    err.message
                )),
            }
        }
    }
    assert!(
        checked >= 20,
        "only {checked} captured requests matched a parser (vacuous run?)"
    );
    assert!(
        failures.is_empty(),
        "captured SDK requests rejected:\n{}",
        failures.join("\n")
    );
    eprintln!("parsed {checked} captured requests; {unbuilt} explicitly FEATURE_NOT_IMPLEMENTED");
}
