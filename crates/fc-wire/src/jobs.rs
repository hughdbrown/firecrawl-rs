//! Request DTOs for crawl, map, batch scrape, search and extract.

use std::collections::BTreeMap;
use std::time::Duration;

use fc_core::jobs::{
    BatchScrapeRequest, CrawlRequest, ExtractRequest, MapRequest, SearchRequest, SearchRetention,
    SearchSource, SitemapMode, Webhook,
};
use fc_core::scrape::{Location, ScrapeOptions};
use fc_core::tools::{ToolDetail, ToolsWanted};
use fc_core::{ErrorCode, FcError, FcResult};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::scrape::{WireLocation, WireScrapeOptions, parse_target_url};

fn decode<T: for<'de> Deserialize<'de>>(body: &Value) -> FcResult<T> {
    serde_json::from_value(body.clone())
        .map_err(|e| FcError::bad_request(format!("Bad Request: {e}")))
}

fn reject_unbuilt(fields: &[(&str, bool)]) -> FcResult<()> {
    match fields.iter().find(|(_, set)| *set) {
        Some((name, _)) => Err(FcError::not_implemented(name)),
        None => Ok(()),
    }
}

fn parse_sitemap(value: Option<&str>) -> FcResult<SitemapMode> {
    match value {
        None | Some("include") => Ok(SitemapMode::Include),
        Some("skip") => Ok(SitemapMode::Skip),
        Some("only") => Ok(SitemapMode::Only),
        Some(other) => Err(FcError::bad_request(format!(
            "unknown sitemap mode `{other}`"
        ))),
    }
}

/// Wire webhook: a URL string or `{url, headers, metadata, events}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum WireWebhook {
    Url(String),
    Spec {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        metadata: BTreeMap<String, Value>,
        #[serde(default)]
        events: Vec<String>,
    },
}

fn parse_webhook(wire: Option<WireWebhook>, allowed_events: &[&str]) -> FcResult<Option<Webhook>> {
    let Some(wire) = wire else { return Ok(None) };
    let (raw_url, headers, metadata, events) = match wire {
        WireWebhook::Url(url) => (url, BTreeMap::new(), BTreeMap::new(), Vec::new()),
        WireWebhook::Spec {
            url,
            headers,
            metadata,
            events,
        } => (url, headers, metadata, events),
    };
    let url = parse_target_url(Some(&raw_url))
        .map_err(|e| FcError::bad_request(format!("webhook.url: {}", e.message)))?;
    if let Some(bad) = events
        .iter()
        .find(|e| !allowed_events.contains(&e.as_str()))
    {
        return Err(FcError::bad_request(format!(
            "unknown webhook event `{bad}`"
        )));
    }
    Ok(Some(Webhook {
        url,
        headers,
        metadata,
        events,
    }))
}

fn location(wire: Option<WireLocation>) -> FcResult<Option<Location>> {
    match wire {
        None => Ok(None),
        Some(loc) => {
            let country = loc.country.unwrap_or_else(|| "US".into());
            if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_uppercase()) {
                return Err(FcError::bad_request(
                    "location.country must be ISO 3166-1 alpha-2",
                ));
            }
            Ok(Some(Location {
                country,
                languages: loc.languages.unwrap_or_default(),
            }))
        }
    }
}

fn positive(name: &str, value: Option<u64>) -> FcResult<Option<usize>> {
    match value {
        None => Ok(None),
        Some(0) => Err(FcError::bad_request(format!("{name} must be at least 1"))),
        Some(n) => usize::try_from(n)
            .map(Some)
            .map_err(|_| FcError::bad_request(format!("{name} is too large"))),
    }
}

#[derive(Debug, Deserialize)]
struct WireCrawl {
    url: Option<String>,
    prompt: Option<String>,
    #[serde(rename = "includePaths", default)]
    include_paths: Vec<String>,
    #[serde(rename = "excludePaths", default)]
    exclude_paths: Vec<String>,
    #[serde(rename = "maxDiscoveryDepth")]
    max_discovery_depth: Option<u32>,
    sitemap: Option<String>,
    #[serde(rename = "ignoreQueryParameters")]
    ignore_query_parameters: Option<bool>,
    #[serde(rename = "regexOnFullURL")]
    regex_on_full_url: Option<bool>,
    limit: Option<u64>,
    #[serde(rename = "crawlEntireDomain")]
    crawl_entire_domain: Option<bool>,
    #[serde(rename = "allowExternalLinks")]
    allow_external_links: Option<bool>,
    #[serde(rename = "allowSubdomains")]
    allow_subdomains: Option<bool>,
    #[serde(rename = "ignoreRobotsTxt")]
    ignore_robots_txt: Option<bool>,
    #[serde(rename = "robotsUserAgent")]
    robots_user_agent: Option<String>,
    delay: Option<f64>,
    #[serde(rename = "maxConcurrency")]
    max_concurrency: Option<u64>,
    webhook: Option<WireWebhook>,
    #[serde(rename = "scrapeOptions")]
    scrape_options: Option<WireScrapeOptions>,
    #[serde(rename = "zeroDataRetention")]
    zero_data_retention: Option<bool>,
}

/// Crawl webhook events (`crawl.*` on the wire; `events` uses the short names).
pub const CRAWL_EVENTS: &[&str] = &["started", "page", "completed", "failed"];

/// Parse `POST /v2/crawl`.
pub fn parse_crawl_request(body: &Value) -> FcResult<CrawlRequest> {
    let w: WireCrawl = decode(body)?;
    let url = parse_target_url(w.url.as_deref())?;
    for pattern in w.include_paths.iter().chain(&w.exclude_paths) {
        if pattern.len() > 2000 {
            return Err(FcError::bad_request(
                "path patterns must be at most 2000 characters",
            ));
        }
    }
    let delay = match w.delay {
        // `Duration::from_secs_f64` panics on out-of-range values, so use the fallible
        // constructor: a huge finite delay is a 400, never a process crash.
        Some(d) if d.is_finite() && d >= 0.0 => Some(
            Duration::try_from_secs_f64(d)
                .map_err(|_| FcError::bad_request("delay is out of range"))?,
        ),
        Some(_) => return Err(FcError::bad_request("delay must be a non-negative number")),
        None => None,
    };
    let zdr = w.zero_data_retention.unwrap_or(false);
    let mut scrape_options = w.scrape_options.unwrap_or_default().into_domain()?;
    scrape_options.zero_data_retention |= zdr;
    Ok(CrawlRequest {
        url,
        prompt: w.prompt.filter(|p| !p.trim().is_empty()),
        include_paths: w.include_paths,
        exclude_paths: w.exclude_paths,
        max_discovery_depth: w.max_discovery_depth,
        sitemap: parse_sitemap(w.sitemap.as_deref())?,
        ignore_query_parameters: w.ignore_query_parameters.unwrap_or(false),
        regex_on_full_url: w.regex_on_full_url.unwrap_or(false),
        limit: positive("limit", w.limit)?.unwrap_or(10_000),
        crawl_entire_domain: w.crawl_entire_domain.unwrap_or(false),
        allow_external_links: w.allow_external_links.unwrap_or(false),
        allow_subdomains: w.allow_subdomains.unwrap_or(false),
        ignore_robots_txt: w.ignore_robots_txt.unwrap_or(false),
        robots_user_agent: w.robots_user_agent,
        delay,
        max_concurrency: positive("maxConcurrency", w.max_concurrency)?,
        webhook: parse_webhook(w.webhook, CRAWL_EVENTS)?,
        scrape_options,
        zero_data_retention: zdr,
    })
}

#[derive(Debug, Deserialize)]
struct WireMap {
    url: Option<String>,
    search: Option<String>,
    sitemap: Option<String>,
    #[serde(rename = "includeSubdomains")]
    include_subdomains: Option<bool>,
    #[serde(rename = "ignoreQueryParameters")]
    ignore_query_parameters: Option<bool>,
    #[serde(rename = "ignoreCache")]
    ignore_cache: Option<bool>,
    limit: Option<u64>,
    timeout: Option<u64>,
    location: Option<WireLocation>,
    #[serde(rename = "threatProtection")]
    threat_protection: Option<Value>,
    #[serde(rename = "auditMetadata")]
    audit_metadata: Option<Value>,
}

/// Parse `POST /v2/map`.
pub fn parse_map_request(body: &Value) -> FcResult<MapRequest> {
    let w: WireMap = decode(body)?;
    reject_unbuilt(&[
        ("threatProtection", w.threat_protection.is_some()),
        ("auditMetadata", w.audit_metadata.is_some()),
    ])?;
    let url = parse_target_url(w.url.as_deref())?;
    let limit = positive("limit", w.limit)?.unwrap_or(5000);
    if limit > 100_000 {
        return Err(FcError::bad_request("limit must be at most 100000"));
    }
    Ok(MapRequest {
        url,
        search: w.search.filter(|s| !s.trim().is_empty()),
        sitemap: parse_sitemap(w.sitemap.as_deref())?,
        include_subdomains: w.include_subdomains.unwrap_or(true),
        ignore_query_parameters: w.ignore_query_parameters.unwrap_or(true),
        ignore_cache: w.ignore_cache.unwrap_or(false),
        limit,
        timeout: w.timeout.map(Duration::from_millis),
        location: location(w.location)?,
    })
}

#[derive(Debug, Deserialize)]
struct WireBatch {
    #[serde(default)]
    urls: Vec<String>,
    webhook: Option<WireWebhook>,
    #[serde(rename = "maxConcurrency")]
    max_concurrency: Option<u64>,
    #[serde(rename = "ignoreInvalidURLs")]
    ignore_invalid_urls: Option<bool>,
    #[serde(flatten)]
    options: WireScrapeOptions,
}

/// Batch scrape webhook events.
pub const BATCH_EVENTS: &[&str] = &["started", "page", "completed", "failed"];

/// Parse `POST /v2/batch/scrape`.
pub fn parse_batch_scrape_request(body: &Value) -> FcResult<BatchScrapeRequest> {
    let w: WireBatch = decode(body)?;
    if w.urls.is_empty() {
        return Err(FcError::bad_request("urls must contain at least one URL"));
    }
    let ignore_invalid = w.ignore_invalid_urls.unwrap_or(true);
    let mut urls = Vec::with_capacity(w.urls.len());
    let mut invalid_urls = Vec::new();
    for raw in &w.urls {
        match parse_target_url(Some(raw)) {
            Ok(url) => urls.push(url),
            Err(err) if !ignore_invalid => return Err(err),
            Err(_) => invalid_urls.push(raw.clone()),
        }
    }
    if urls.is_empty() {
        return Err(FcError::bad_request("no valid URLs in urls"));
    }
    Ok(BatchScrapeRequest {
        urls,
        invalid_urls,
        max_concurrency: positive("maxConcurrency", w.max_concurrency)?,
        webhook: parse_webhook(w.webhook, BATCH_EVENTS)?,
        options: w.options.into_domain()?,
    })
}

#[derive(Debug, Deserialize)]
struct WireSearch {
    query: Option<String>,
    limit: Option<u64>,
    sources: Option<Vec<Value>>,
    categories: Option<Vec<Value>>,
    #[serde(rename = "includeDomains", default)]
    include_domains: Vec<String>,
    #[serde(rename = "excludeDomains", default)]
    exclude_domains: Vec<String>,
    tbs: Option<String>,
    location: Option<String>,
    country: Option<String>,
    safe: Option<bool>,
    timeout: Option<u64>,
    #[serde(rename = "ignoreInvalidURLs")]
    ignore_invalid_urls: Option<bool>,
    highlights: Option<bool>,
    #[serde(rename = "scrapeOptions")]
    scrape_options: Option<Value>,
    #[serde(rename = "domainTools")]
    domain_tools: Option<bool>,
    enterprise: Option<Vec<String>>,
    #[serde(rename = "threatProtection")]
    threat_protection: Option<Value>,
    #[serde(rename = "toolDetail")]
    tool_detail: Option<String>,
}

/// Scraping is requested by a `scrapeOptions` object with content: the default is `{}`, and
/// clients send `formats: []` for "none".
fn search_scrape_options(value: Option<Value>) -> FcResult<Option<ScrapeOptions>> {
    let map = match &value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(FcError::bad_request("scrapeOptions must be an object")),
    };
    let no_formats = map
        .get("formats")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let options = decode::<WireScrapeOptions>(&Value::Object(map.clone()))?.into_domain()?;
    if options.wants("changeTracking") {
        return Err(FcError::bad_request(
            "scrapeOptions.formats: changeTracking is not available on search",
        ));
    }
    if options.lockdown {
        return Err(FcError::bad_request(
            "scrapeOptions.lockdown is not available on search",
        ));
    }
    Ok((!map.is_empty() && !no_formats).then_some(options))
}

fn search_retention(values: &[String]) -> FcResult<SearchRetention> {
    let mut retention = SearchRetention::Standard;
    for value in values {
        match value.as_str() {
            "zdr" => retention = SearchRetention::Zero,
            "anon" if retention == SearchRetention::Standard => {
                retention = SearchRetention::Anonymized;
            }
            // `default` is what the MCP server sends for "neither".
            "anon" | "default" => {}
            _ => {
                return Err(FcError::bad_request(format!(
                    "unknown enterprise option `{value}`"
                )));
            }
        }
    }
    Ok(retention)
}

/// Parse `POST /v2/search`.
pub fn parse_search_request(body: &Value) -> FcResult<SearchRequest> {
    let w: WireSearch = decode(body)?;
    reject_unbuilt(&[("threatProtection", w.threat_protection.is_some())])?;
    let query = w
        .query
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| FcError::bad_request("query is required"))?;
    if query.chars().count() > 500 {
        return Err(FcError::bad_request("query must be at most 500 characters"));
    }
    let limit = w.limit.unwrap_or(10);
    if !(1..=100).contains(&limit) {
        return Err(FcError::bad_request("limit must be between 1 and 100"));
    }
    let mut sources = Vec::new();
    // The `alexandria` source returns tools (`data.tools`), not results.
    let (mut semantic, mut skills) = (false, false);
    for value in w.sources.unwrap_or_default() {
        let (kind, map) = match &value {
            Value::String(s) => (s.as_str(), None),
            Value::Object(m) => (m.get("type").and_then(Value::as_str).unwrap_or(""), Some(m)),
            _ => {
                return Err(FcError::bad_request(
                    "sources entries must be strings or objects",
                ));
            }
        };
        let field = |k: &str| {
            map.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let source = match kind {
            "web" => SearchSource::Web {
                tbs: field("tbs"),
                location: field("location"),
            },
            "news" => SearchSource::News,
            "images" => SearchSource::Images,
            "alexandria" | "exchange" => {
                semantic = true;
                continue;
            }
            // Not in the pinned OpenAPI document; the pinned SDKs send it.
            "skills" => {
                skills = true;
                continue;
            }
            other => return Err(FcError::bad_request(format!("unknown source `{other}`"))),
        };
        // A repeated source could carry options of its own, which would then be dropped.
        if sources
            .iter()
            .any(|s| std::mem::discriminant(s) == std::mem::discriminant(&source))
        {
            return Err(FcError::bad_request(format!("source `{kind}` is repeated")));
        }
        sources.push(source);
    }
    if sources.is_empty() && !semantic && !skills {
        sources.push(SearchSource::Web {
            tbs: None,
            location: None,
        });
    }
    let mut categories = Vec::new();
    for value in w.categories.unwrap_or_default() {
        let name = match &value {
            Value::String(s) => s.clone(),
            Value::Object(m) => m
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        if name == "github" {
            return Err(FcError::new(
                ErrorCode::CategoryRemoved,
                "the `github` category was removed; use `developer`, or includeDomains: [\"github.com\"]",
            ));
        }
        if !matches!(name.as_str(), "developer" | "gov" | "research" | "pdf") {
            return Err(FcError::bad_request(format!("unknown category `{name}`")));
        }
        if !categories.contains(&name) {
            categories.push(name);
        }
    }
    if categories.len() > 1 && categories.iter().any(|c| c == "developer" || c == "gov") {
        return Err(FcError::bad_request(
            "`developer` and `gov` must be the only entry in categories",
        ));
    }
    if !w.include_domains.is_empty() && !w.exclude_domains.is_empty() {
        return Err(FcError::bad_request(
            "includeDomains cannot be used with excludeDomains",
        ));
    }
    if categories.iter().any(|c| c == "developer" || c == "gov")
        && !sources
            .iter()
            .any(|s| matches!(s, SearchSource::Web { .. }))
    {
        return Err(FcError::bad_request(
            "`developer` and `gov` return web results; include the `web` source",
        ));
    }
    let scrape_options = search_scrape_options(w.scrape_options)?;
    let retention = search_retention(&w.enterprise.unwrap_or_default())?;
    let country = w
        .country
        .unwrap_or_else(|| "US".into())
        .to_ascii_uppercase();
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(FcError::bad_request(
            "country must be an ISO 3166-1 alpha-2 code, such as `US`",
        ));
    }
    if w.timeout == Some(0) {
        return Err(FcError::bad_request("timeout must be positive"));
    }
    let detail = match w.tool_detail.as_deref() {
        None => ToolDetail::Compact,
        Some(d) => ToolDetail::parse(d).ok_or_else(|| {
            FcError::bad_request("toolDetail must be `compact`, `summary` or `full`")
        })?,
    };
    // Domain matching is on with the `alexandria` source unless turned off.
    let domain = w.domain_tools.unwrap_or(semantic);
    let tools = (semantic || domain || skills).then_some(ToolsWanted {
        semantic,
        domain,
        skills,
        detail,
    });
    Ok(SearchRequest {
        query,
        limit: usize::try_from(limit).unwrap_or(10),
        sources,
        categories,
        include_domains: w.include_domains,
        exclude_domains: w.exclude_domains,
        tbs: w.tbs,
        location: w.location,
        country,
        safe: w.safe,
        timeout: Duration::from_millis(w.timeout.unwrap_or(60_000)),
        ignore_invalid_urls: w.ignore_invalid_urls.unwrap_or(false),
        highlights: w.highlights.unwrap_or(true),
        scrape_options,
        retention,
        tools,
    })
}

#[derive(Debug, Deserialize)]
struct WireExtract {
    #[serde(default)]
    urls: Vec<String>,
    prompt: Option<String>,
    schema: Option<Value>,
    #[serde(rename = "enableWebSearch")]
    enable_web_search: Option<bool>,
    #[serde(rename = "ignoreSitemap")]
    ignore_sitemap: Option<bool>,
    #[serde(rename = "includeSubdomains")]
    include_subdomains: Option<bool>,
    #[serde(rename = "showSources")]
    show_sources: Option<bool>,
    #[serde(rename = "ignoreInvalidURLs")]
    ignore_invalid_urls: Option<bool>,
    #[serde(rename = "scrapeOptions")]
    scrape_options: Option<WireScrapeOptions>,
    #[serde(rename = "threatProtection")]
    threat_protection: Option<Value>,
    webhook: Option<WireWebhook>,
    #[serde(rename = "zeroDataRetention")]
    zero_data_retention: Option<bool>,
    // The pinned SDKs can send these; the pinned schema doesn't name them.
    #[serde(rename = "systemPrompt")]
    system_prompt: Option<String>,
    #[serde(rename = "allowExternalLinks")]
    allow_external_links: Option<bool>,
    agent: Option<Value>,
}

/// Extract webhook events.
pub const EXTRACT_EVENTS: &[&str] = &["started", "completed", "failed"];

/// Parse `POST /v2/extract`.
pub fn parse_extract_request(body: &Value) -> FcResult<ExtractRequest> {
    let w: WireExtract = decode(body)?;
    reject_unbuilt(&[
        ("threatProtection", w.threat_protection.is_some()),
        ("allowExternalLinks", w.allow_external_links == Some(true)),
        ("agent", w.agent.is_some()),
    ])?;
    let present = |text: Option<String>| text.filter(|t| !t.trim().is_empty());
    let prompt = present(w.prompt);
    let prompt = match (present(w.system_prompt), prompt) {
        (Some(system), Some(prompt)) => Some(format!("{system}\n\n{prompt}")),
        (_, prompt) => prompt,
    };
    let mut scrape_options = w.scrape_options.unwrap_or_default().into_domain()?;
    scrape_options.zero_data_retention |= w.zero_data_retention.unwrap_or(false);
    if w.urls.is_empty() && prompt.is_none() {
        return Err(FcError::bad_request("urls or prompt is required"));
    }
    if w.schema.as_ref().is_some_and(|schema| !schema.is_object()) {
        return Err(FcError::bad_request("schema must be a JSON Schema object"));
    }
    Ok(ExtractRequest {
        urls: w.urls,
        prompt,
        schema: w.schema,
        enable_web_search: w.enable_web_search.unwrap_or(false),
        ignore_sitemap: w.ignore_sitemap.unwrap_or(false),
        include_subdomains: w.include_subdomains.unwrap_or(true),
        show_sources: w.show_sources.unwrap_or(false),
        ignore_invalid_urls: w.ignore_invalid_urls.unwrap_or(true),
        scrape_options,
        webhook: parse_webhook(w.webhook, EXTRACT_EVENTS)?,
    })
}

#[derive(Debug, Deserialize)]
struct WireCrawlPreview {
    url: Option<String>,
    prompt: Option<String>,
}

/// Parse `POST /v2/crawl/params-preview`.
pub fn parse_crawl_preview_request(body: &Value) -> FcResult<(Url, String)> {
    let w: WireCrawlPreview = decode(body)?;
    let url = parse_target_url(w.url.as_deref())?;
    let prompt = w
        .prompt
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| FcError::bad_request("prompt is required"))?;
    Ok((url, prompt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::ErrorCode;
    use serde_json::json;

    #[test]
    fn crawl_defaults_follow_contract() {
        let c = parse_crawl_request(&json!({"url": "https://example.com/docs"})).unwrap();
        assert_eq!(c.limit, 10_000);
        assert_eq!(c.sitemap, SitemapMode::Include);
        assert!(!c.allow_external_links && !c.allow_subdomains && !c.crawl_entire_domain);
        assert!(!c.ignore_robots_txt && !c.regex_on_full_url && !c.ignore_query_parameters);
    }

    #[test]
    fn crawl_parses_webhook_forms_and_rejects_bad_events() {
        let c = parse_crawl_request(&json!({"url": "a.com", "webhook": "https://hook.example/x"}))
            .unwrap();
        assert_eq!(c.webhook.unwrap().url.as_str(), "https://hook.example/x");
        let c = parse_crawl_request(&json!({"url": "a.com", "regexOnFullURL": true,
            "webhook": {"url": "https://h.example", "events": ["page"], "metadata": {"k": 1}}}))
        .unwrap();
        assert!(c.regex_on_full_url);
        assert_eq!(c.webhook.unwrap().events, vec!["page".to_string()]);
        let bad = parse_crawl_request(
            &json!({"url": "a.com", "webhook": {"url": "https://h.example", "events": ["nope"]}}),
        );
        assert_eq!(bad.unwrap_err().code, ErrorCode::BadRequest);
    }

    #[test]
    fn crawl_delay_out_of_range_is_a_bad_request() {
        // `Duration::from_secs_f64` panics on huge values; the parser must 400 instead.
        let err = parse_crawl_request(&json!({"url": "a.com", "delay": 1e20})).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("delay"));
        assert_eq!(
            parse_crawl_request(&json!({"url": "a.com", "delay": -1.0}))
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        let c = parse_crawl_request(&json!({"url": "a.com", "delay": 1.5})).unwrap();
        assert_eq!(c.delay, Some(Duration::from_millis(1500)));
    }

    #[test]
    fn map_defaults_follow_contract() {
        let m = parse_map_request(&json!({"url": "example.com"})).unwrap();
        assert_eq!(m.limit, 5000);
        assert!(m.include_subdomains && m.ignore_query_parameters && !m.ignore_cache);
        assert!(parse_map_request(&json!({"url": "a.com", "limit": 100001})).is_err());
    }

    #[test]
    fn map_audit_metadata_is_rejected_as_unbuilt() {
        // SIEM attribution must never be silently dropped (PROMPT.md §2.15.2).
        let err = parse_map_request(&json!({
            "url": "a.com", "auditMetadata": {"username": "alice"}
        }))
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotImplemented);
        assert!(err.message.contains("auditMetadata"));
    }

    #[test]
    fn batch_ignores_invalid_urls_by_default() {
        let b =
            parse_batch_scrape_request(&json!({"urls": ["https://a.example", "ftp://x"]})).unwrap();
        assert_eq!(b.urls.len(), 1);
        assert_eq!(b.invalid_urls, vec!["ftp://x".to_string()]);
        let strict =
            parse_batch_scrape_request(&json!({"urls": ["ftp://x"], "ignoreInvalidURLs": false}));
        assert_eq!(strict.unwrap_err().code, ErrorCode::InvalidUrl);
    }

    #[test]
    fn search_defaults_and_sources() {
        let s = parse_search_request(&json!({"query": "rust"})).unwrap();
        assert_eq!(s.limit, 10);
        assert_eq!(
            s.sources,
            vec![SearchSource::Web {
                tbs: None,
                location: None
            }]
        );
        assert!(s.highlights);
        let s = parse_search_request(
            &json!({"query": "q", "sources": ["news", {"type": "images"}],
            "categories": [{"type": "pdf"}, "research"]}),
        )
        .unwrap();
        assert_eq!(s.sources.len(), 2);
        assert_eq!(
            s.categories,
            vec!["pdf".to_string(), "research".to_string()]
        );
    }

    #[test]
    fn search_rejects_conflicting_categories_and_domains() {
        // `developer` and `gov` must be the only entry in the categories array.
        let dev = parse_search_request(&json!({"query": "q", "categories": ["developer", "pdf"]}));
        assert_eq!(dev.unwrap_err().code, ErrorCode::BadRequest);
        let gov = parse_search_request(
            &json!({"query": "q", "categories": [{"type": "gov"}, {"type": "research"}]}),
        );
        assert_eq!(gov.unwrap_err().code, ErrorCode::BadRequest);
        // includeDomains cannot be used with excludeDomains.
        let domains = parse_search_request(
            &json!({"query": "q", "includeDomains": ["a.com"], "excludeDomains": ["b.com"]}),
        );
        assert_eq!(domains.unwrap_err().code, ErrorCode::BadRequest);
        // Single-category and single-domain-list requests keep parsing.
        assert!(parse_search_request(&json!({"query": "q", "categories": ["developer"]})).is_ok());
        assert!(parse_search_request(&json!({"query": "q", "includeDomains": ["a.com"]})).is_ok());
        assert!(parse_search_request(&json!({"query": "q", "excludeDomains": ["b.com"]})).is_ok());
    }

    #[test]
    fn search_scraping_is_requested_by_non_empty_options() {
        let scrapes = |options: Value| {
            parse_search_request(&json!({"query": "q", "scrapeOptions": options}))
                .unwrap()
                .scrape_options
                .is_some()
        };
        assert!(!scrapes(json!({})) && !scrapes(json!({"formats": []})) && !scrapes(Value::Null));
        assert!(scrapes(json!({"formats": ["markdown"]})));
        assert!(scrapes(json!({"onlyMainContent": false})));
        for options in [
            json!({"formats": ["markdown", "changeTracking"]}),
            json!({"formats": ["markdown"], "lockdown": true}),
            json!("markdown"),
        ] {
            let err = parse_search_request(&json!({"query": "q", "scrapeOptions": options}));
            assert_eq!(err.unwrap_err().code, ErrorCode::BadRequest, "{options}");
        }
    }

    #[test]
    fn search_limits_and_unions_are_validated() {
        for body in [
            json!({"query": "x".repeat(501)}),
            json!({"query": " "}),
            json!({"query": "q", "limit": 0}),
            json!({"query": "q", "limit": 101}),
            json!({"query": "q", "timeout": 0}),
            json!({"query": "q", "country": "USA"}),
            json!({"query": "q", "categories": ["developer"], "sources": ["news"]}),
            json!({"query": "q", "sources": ["web", {"type": "web", "tbs": "qdr:d"}]}),
            json!({"query": "q", "sources": ["videos"]}),
            json!({"query": "q", "enterprise": ["forever"]}),
        ] {
            let err = parse_search_request(&body).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadRequest, "{body}");
        }
        for categories in [json!(["github"]), json!([{"type": "github"}])] {
            let err = parse_search_request(&json!({"query": "q", "categories": categories}));
            assert_eq!(err.unwrap_err().code, ErrorCode::CategoryRemoved);
        }
        let ok = parse_search_request(&json!({"query": "é".repeat(500), "country": "de",
            "categories": ["pdf", "pdf"]}))
        .unwrap();
        assert_eq!((ok.country.as_str(), ok.categories.len()), ("DE", 1));
    }

    #[test]
    fn search_retention_is_the_strictest_requested() {
        let of = |values: Value| {
            parse_search_request(&json!({"query": "q", "enterprise": values}))
                .unwrap()
                .retention
        };
        assert_eq!(of(json!([])), SearchRetention::Standard);
        assert_eq!(of(json!(["default"])), SearchRetention::Standard);
        assert_eq!(of(json!(["anon"])), SearchRetention::Anonymized);
        assert_eq!(of(json!(["zdr"])), SearchRetention::Zero);
        assert_eq!(of(json!(["zdr", "anon"])), SearchRetention::Zero);
        assert_eq!(of(json!(["anon", "zdr", "default"])), SearchRetention::Zero);
    }

    #[test]
    fn search_tool_discovery() {
        let tools = |body: Value| parse_search_request(&body).map(|r| (r.sources.len(), r.tools));
        let wanted = |semantic, domain, detail| {
            Some(ToolsWanted {
                semantic,
                domain,
                skills: false,
                detail,
            })
        };
        assert_eq!(tools(json!({"query": "q"})).unwrap(), (1, None));
        // The source alone searches nothing else, and domain matching comes with it.
        assert_eq!(
            tools(json!({"query": "q", "sources": ["alexandria"]})).unwrap(),
            (0, wanted(true, true, ToolDetail::Compact))
        );
        assert_eq!(
            tools(
                json!({"query": "q", "sources": [{"type": "alexandria"}, "web"],
                "domainTools": false, "toolDetail": "full"})
            )
            .unwrap(),
            (1, wanted(true, false, ToolDetail::Full))
        );
        assert_eq!(
            tools(json!({"query": "q", "domainTools": true, "toolDetail": "summary"})).unwrap(),
            (1, wanted(false, true, ToolDetail::Summary))
        );
        let skills = tools(json!({"query": "q", "sources": ["skills"]})).unwrap();
        assert_eq!(skills.0, 0);
        assert!(
            skills
                .1
                .is_some_and(|t| t.skills && !t.semantic && !t.domain)
        );
        // A detail level without discovery asks for nothing.
        assert_eq!(
            tools(json!({"query": "q", "toolDetail": "full"})).unwrap(),
            (1, None)
        );
        let err = tools(json!({"query": "q", "toolDetail": "all"})).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
    }

    #[test]
    fn extract_requires_urls_or_prompt() {
        assert!(parse_extract_request(&json!({})).is_err());
        // A whitespace-only prompt is not extractable and must not satisfy the requirement.
        assert_eq!(
            parse_extract_request(&json!({"prompt": "  "}))
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        let e = parse_extract_request(&json!({"urls": ["https://a.example/*"], "prompt": "p"}))
            .unwrap();
        assert!(e.include_subdomains && e.ignore_invalid_urls && !e.show_sources);
        assert!(e.webhook.is_none() && !e.scrape_options.zero_data_retention);
        // SDK-only fields: honored, or rejected by name; never silently dropped.
        let e = parse_extract_request(&json!({
            "urls": ["https://a.example/"], "prompt": "p", "systemPrompt": "Be terse.",
            "allowExternalLinks": false, "schema": null, "zeroDataRetention": true,
            "webhook": {"url": "https://hook.example/", "events": ["completed"]}
        }))
        .unwrap();
        assert_eq!(e.prompt.as_deref(), Some("Be terse.\n\np"));
        assert!(e.schema.is_none() && e.scrape_options.zero_data_retention);
        assert_eq!(e.webhook.unwrap().events, ["completed"]);
        for (field, value) in [
            ("agent", json!({"model": "FIRE-1"})),
            ("allowExternalLinks", json!(true)),
            ("threatProtection", json!({})),
        ] {
            let err = parse_extract_request(&json!({"urls": ["https://a.example/"], field: value}))
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::FeatureNotImplemented, "{field}");
        }
        assert!(
            parse_extract_request(&json!({"urls": ["https://a.example/"],
                "webhook": {"url": "https://hook.example/", "events": ["page"]}}))
            .is_err()
        );
        // A blank prompt alongside URLs is treated as absent, like in crawl.
        let e = parse_extract_request(&json!({"urls": ["https://a.example/*"], "prompt": " "}))
            .unwrap();
        assert_eq!(e.prompt, None);
    }
}
