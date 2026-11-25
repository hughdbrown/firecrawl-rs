//! Domain `Document` → wire JSON with exact upstream field names.

use fc_core::scrape::{ActionResults, ChangeTrackingResult, Document, Metadata};
use serde_json::{Map, Value, json};

fn put_opt_str(map: &mut Map<String, Value>, key: &str, value: Option<&String>) {
    if let Some(v) = value {
        map.insert(key.to_string(), Value::String(v.clone()));
    }
}

fn metadata_to_wire(meta: &Metadata) -> Value {
    let mut m = Map::new();
    // Pass-through meta tags first so explicit fields below always win on collisions.
    for (key, value) in &meta.extra {
        m.insert(key.clone(), value.clone());
    }
    put_opt_str(&mut m, "title", meta.title.as_ref());
    put_opt_str(&mut m, "description", meta.description.as_ref());
    put_opt_str(&mut m, "language", meta.language.as_ref());
    put_opt_str(&mut m, "keywords", meta.keywords.as_ref());
    put_opt_str(&mut m, "favicon", meta.favicon.as_ref());
    // An uploaded file (`/parse`) has no URL.
    for (key, url) in [("sourceURL", &meta.source_url), ("url", &meta.url)] {
        if !url.is_empty() {
            m.insert(key.into(), Value::String(url.clone()));
        }
    }
    m.insert("statusCode".into(), json!(meta.status_code));
    put_opt_str(&mut m, "contentType", meta.content_type.as_ref());
    if let Some(n) = meta.num_pages {
        m.insert("numPages".into(), json!(n));
    }
    // The contract types `provider` as an object (`{id, creditsCost, steps}`), set when a
    // third-party data provider served the URL; ferrocrawl reports its engine in `id`.
    if let Some(provider) = &meta.provider {
        m.insert("provider".into(), json!({ "id": provider }));
    }
    if let Some(state) = meta.cache_state {
        m.insert("cacheState".into(), Value::String(state.into()));
    }
    put_opt_str(&mut m, "cachedAt", meta.cached_at.as_ref());
    put_opt_str(&mut m, "scrapeId", meta.scrape_id.as_ref());
    if let Some(proxy) = meta.proxy_used {
        m.insert("proxyUsed".into(), Value::String(proxy.into()));
    }
    m.insert("creditsUsed".into(), json!(0));
    if let Some(tokens) = meta.tokens_used {
        m.insert("tokensUsed".into(), json!(tokens));
    }
    m.insert(
        "error".into(),
        meta.error
            .as_ref()
            .map_or(Value::Null, |e| Value::String(e.clone())),
    );
    Value::Object(m)
}

fn actions_to_wire(actions: &ActionResults) -> Value {
    json!({
        "screenshots": actions.screenshots,
        "scrapes": actions
            .scrapes
            .iter()
            .map(|(url, html)| json!({ "url": url, "html": html }))
            .collect::<Vec<_>>(),
        "javascriptReturns": actions
            .javascript_returns
            .iter()
            .map(|v| json!({ "type": json_type_name(v), "value": v }))
            .collect::<Vec<_>>(),
        "pdfs": actions.pdfs,
    })
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "undefined",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    }
}

fn change_tracking_to_wire(ct: &ChangeTrackingResult) -> Value {
    let mut m = Map::new();
    m.insert(
        "previousScrapeAt".into(),
        ct.previous_scrape_at
            .as_ref()
            .map_or(Value::Null, |s| Value::String(s.clone())),
    );
    m.insert(
        "changeStatus".into(),
        Value::String(ct.change_status.into()),
    );
    m.insert("visibility".into(), Value::String(ct.visibility.into()));
    if let Some(diff) = &ct.diff {
        m.insert("diff".into(), diff.clone());
    }
    if let Some(j) = &ct.json {
        m.insert("json".into(), j.clone());
    }
    Value::Object(m)
}

/// Render a document. Only requested/produced fields are present, plus `metadata`.
#[must_use]
pub fn document_to_wire(doc: &Document) -> Value {
    let mut m = Map::new();
    put_opt_str(&mut m, "markdown", doc.markdown.as_ref());
    put_opt_str(&mut m, "summary", doc.summary.as_ref());
    put_opt_str(&mut m, "html", doc.html.as_ref());
    put_opt_str(&mut m, "rawHtml", doc.raw_html.as_ref());
    put_opt_str(&mut m, "rawBase64", doc.raw_base64.as_ref());
    put_opt_str(&mut m, "screenshot", doc.screenshot.as_ref());
    put_opt_str(&mut m, "audio", doc.audio.as_ref());
    put_opt_str(&mut m, "video", doc.video.as_ref());
    put_opt_str(&mut m, "answer", doc.answer.as_ref());
    put_opt_str(&mut m, "highlights", doc.highlights.as_ref());
    if let Some(links) = &doc.links {
        m.insert("links".into(), json!(links));
    }
    if let Some(images) = &doc.images {
        m.insert("images".into(), json!(images));
    }
    if let Some(attrs) = &doc.attributes {
        m.insert(
            "attributes".into(),
            Value::Array(
                attrs
                    .iter()
                    .map(|a| json!({"selector": a.selector, "attribute": a.attribute, "values": a.values}))
                    .collect(),
            ),
        );
    }
    if let Some(actions) = &doc.actions {
        m.insert("actions".into(), actions_to_wire(actions));
    }
    for (key, value) in [
        ("json", &doc.json),
        ("branding", &doc.branding),
        ("product", &doc.product),
        ("menu", &doc.menu),
        ("blocks", &doc.blocks),
    ] {
        if let Some(v) = value {
            m.insert(key.into(), v.clone());
        }
    }
    if let Some(pages) = &doc.pages {
        m.insert(
            "pages".into(),
            Value::Array(
                pages
                    .iter()
                    .map(|(n, md)| json!({"pageNumber": n, "markdown": md}))
                    .collect(),
            ),
        );
    }
    if let Some(ct) = &doc.change_tracking {
        m.insert("changeTracking".into(), change_tracking_to_wire(ct));
    }
    m.insert("metadata".into(), metadata_to_wire(&doc.metadata));
    if !doc.warnings.is_empty() {
        m.insert("warning".into(), Value::String(doc.warnings.join(" ")));
    }
    Value::Object(m)
}

/// `POST /v2/scrape` success body.
#[must_use]
pub fn scrape_response(doc: &Document) -> Value {
    json!({ "success": true, "data": document_to_wire(doc) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Document {
        Document {
            markdown: Some("# Hi".into()),
            links: Some(vec!["https://example.com/a".into()]),
            metadata: Metadata {
                title: Some("Hi".into()),
                source_url: "https://example.com".into(),
                url: "https://example.com/".into(),
                status_code: 200,
                content_type: Some("text/html".into()),
                ..Metadata::default()
            },
            ..Document::default()
        }
    }

    #[test]
    fn exact_bytes_of_minimal_document() {
        let text = serde_json::to_string(&scrape_response(&sample())).unwrap();
        assert_eq!(
            text,
            concat!(
                r##"{"success":true,"data":{"markdown":"# Hi","links":["https://example.com/a"],"##,
                r#""metadata":{"title":"Hi","sourceURL":"https://example.com","url":"https://example.com/","#,
                r#""statusCode":200,"contentType":"text/html","creditsUsed":0,"error":null}}}"#
            )
        );
    }

    #[test]
    fn acronym_keys_are_exact() {
        let wire = document_to_wire(&sample());
        assert!(wire["metadata"].get("sourceURL").is_some());
        assert!(wire["metadata"].get("sourceUrl").is_none());
    }

    #[test]
    fn warnings_join_into_warning() {
        let mut doc = sample();
        doc.warn("a.");
        doc.warn("b.");
        assert_eq!(document_to_wire(&doc)["warning"], "a. b.");
    }

    #[test]
    fn provider_serializes_as_the_contract_object_shape() {
        let mut doc = sample();
        doc.metadata.provider = Some("ferrocrawl-http".into());
        assert_eq!(
            document_to_wire(&doc)["metadata"]["provider"],
            json!({"id": "ferrocrawl-http"})
        );
        // Omitted entirely when no provider served the URL.
        assert!(
            document_to_wire(&sample())["metadata"]
                .get("provider")
                .is_none()
        );
    }

    #[test]
    fn change_tracking_keys_are_exact() {
        let doc = Document {
            change_tracking: Some(ChangeTrackingResult {
                previous_scrape_at: None,
                change_status: "changed",
                visibility: "visible",
                diff: Some(Value::String("- old\n+ new".into())),
                json: None,
            }),
            ..sample()
        };
        let ct = &document_to_wire(&doc)["changeTracking"];
        let mut keys: Vec<_> = ct.as_object().unwrap().keys().collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["changeStatus", "diff", "previousScrapeAt", "visibility"]
        );
        assert_eq!(ct["previousScrapeAt"], Value::Null);
        assert_eq!(ct["diff"], json!("- old\n+ new"));
    }
}
