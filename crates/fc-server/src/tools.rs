//! The tool registry on the API: provider calls on `POST /v2/scrape` (`alexandria`), tool
//! discovery for scrape and search (`data.tools`), and the composite capabilities that are
//! emulated on web search and scrape.

use std::time::Duration;

use axum::response::{IntoResponse, Response};
use fc_core::jobs::{SearchRequest, SearchRetention, SearchSource};
use fc_core::scrape::{ScrapeOptions, ScrapeRequest};
use fc_core::tools::{ToolCall, ToolDetail};
use fc_core::{ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_store::ToolRequest;
use fc_tools::{Done, Failure};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Map, Value, json};

use crate::{ApiError, AppState, internal};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Characters of a scraped posting that a composite returns.
const MAX_DESCRIPTION: usize = 20_000;

/// Tools need the registry on and a request that may leave records behind.
pub(crate) fn allowed(state: &AppState, zero_data_retention: bool) -> FcResult<()> {
    if !state.tools.enabled() {
        return Err(FcError::new(
            ErrorCode::Forbidden,
            "Alexandria tools are turned off on this server (tools.enabled)",
        ));
    }
    if zero_data_retention {
        return Err(FcError::new(
            ErrorCode::Forbidden,
            "Alexandria tools are not available with zero data retention",
        ));
    }
    Ok(())
}

/// `domainTools` of a URL scrape: checked and taken out of the body before it is parsed.
pub(crate) fn scrape_tools(state: &AppState, body: &mut Value) -> FcResult<Option<ToolDetail>> {
    let wanted = fc_wire::take_domain_tools(body)?;
    if wanted.is_some() {
        allowed(
            state,
            body.get("zeroDataRetention") == Some(&Value::Bool(true)),
        )?;
    }
    Ok(wanted)
}

/// `data.tools` of a search: by the query, and by the websites of its web results.
pub(crate) fn search_tools(
    state: &AppState,
    request: &SearchRequest,
    data: &Map<String, Value>,
) -> Option<Value> {
    let wanted = request.tools.filter(|t| t.semantic || t.domain)?;
    let urls: Vec<String> = data
        .get("web")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|hit| hit.get("url").and_then(Value::as_str).map(str::to_string))
        .collect();
    let query = wanted.semantic.then_some(request.query.as_str());
    let urls = if wanted.domain { &urls[..] } else { &[] };
    Some(json!(state.tools.discover(
        query,
        urls,
        request.limit,
        wanted.detail
    )))
}

fn refusal(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({ "success": false, "code": code, "error": message });
    (status, axum::Json(body)).into_response()
}

/// The caller's idempotency key: 1 to 128 of letters, digits, `.`, `_`, `:` and `-`.
fn request_id(headers: &HeaderMap) -> FcResult<Option<String>> {
    let Some(value) = headers.get("x-request-id") else {
        return Ok(None);
    };
    match value.to_str() {
        Ok(id)
            if (1..=128).contains(&id.len())
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-')
                }) =>
        {
            Ok(Some(id.to_string()))
        }
        _ => Err(FcError::bad_request(
            "x-request-id must be 1 to 128 characters of letters, digits, `.`, `_`, `:`, `-`",
        )),
    }
}

/// Run the provider calls of a scrape body. With an `x-request-id`, a finished request is
/// replayed instead of run again.
pub(crate) async fn run(
    state: &AppState,
    principal: &PrincipalId,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Response, ApiError> {
    let request = fc_wire::parse_tool_request(body)?;
    allowed(state, false)?;
    let id = request_id(headers)?;
    let timeout = request.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let answer = |response: Value| {
        let mut response = axum::Json(response).into_response();
        if let Some(id) = id.as_deref().and_then(|id| HeaderValue::from_str(id).ok()) {
            response.headers_mut().insert("x-request-id", id);
        }
        response
    };
    if let Some(id) = &id {
        let now = state.clock.now_utc();
        let retention = Duration::from_secs(state.config.storage.job_retention_hours * 3600);
        // The run is over at `timeout`; a claim still open a little later is from a dead run.
        let claim = state
            .store
            .begin_tool_request(
                principal,
                id,
                &body.to_string(),
                now,
                now + timeout + Duration::from_secs(5),
                now + retention,
            )
            .await
            .map_err(|e| internal("claiming a request ID", &e))?;
        match claim {
            ToolRequest::Started => {}
            ToolRequest::Completed(response) => return Ok(answer(response)),
            ToolRequest::Different => {
                return Ok(refusal(
                    StatusCode::CONFLICT,
                    "duplicate_request",
                    "This x-request-id was used for a request with a different body",
                ));
            }
            ToolRequest::InFlight => {
                return Ok(refusal(
                    StatusCode::CONFLICT,
                    "request_in_flight",
                    "The request with this x-request-id is still running",
                ));
            }
        }
    }
    let calls = request.calls.iter().map(|call| async move {
        match tokio::time::timeout(timeout, one(state, principal, call)).await {
            Ok(result) => result,
            Err(_) => Failure::new("timeout", "The call did not finish in time.").result(call),
        }
    });
    let results = futures::future::join_all(calls).await;
    let response = json!({
        "success": true, "scrape_id": JobId::new().to_string(),
        "data": { "alexandria": results, "creditsCost": 0 },
    });
    if let Some(id) = &id {
        state
            .store
            .finish_tool_request(principal, id, &response)
            .await
            .map_err(|e| internal("recording a tool response", &e))?;
    }
    Ok(answer(response))
}

async fn one(state: &AppState, principal: &PrincipalId, call: &ToolCall) -> Value {
    let composite = match (call.provider.as_str(), call.capability.as_str()) {
        ("firecrawl", "search/auto") => find_entities(state, principal, &call.options).await,
        ("firecrawl", "enrich/auto") => enrich(state, principal, &call.options).await,
        ("firecrawl", "jobs/auto") => jobs(state, principal, &call.options).await,
        _ => return state.tools.call(principal, call).await,
    };
    match composite {
        Ok(data) => fc_tools::success(call, &Done::local(data)),
        Err(failure) => failure.result(call),
    }
}

// --- composites: people, companies and job postings from the public web ------------------------

type Options = Map<String, Value>;

fn only(o: &Options, known: &[&str]) -> Result<(), Failure> {
    match o.keys().find(|k| !known.contains(&k.as_str())) {
        Some(unknown) => Err(Failure::options(format!("Unknown option `{unknown}`."))),
        None => Ok(()),
    }
}

fn word<'a>(o: &'a Options, key: &str) -> Option<&'a str> {
    o.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn words(o: &Options, key: &str) -> Vec<String> {
    let items = o.get(key).and_then(Value::as_array).into_iter().flatten();
    items
        .filter_map(Value::as_str)
        .map(|s| s.trim().replace('_', " "))
        .filter(|s| !s.is_empty())
        .collect()
}

fn limit(o: &Options) -> Result<usize, Failure> {
    match o.get("limit") {
        None | Some(Value::Null) => Ok(10),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=100).contains(n))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| Failure::options("Option `limit` must be 1 to 100.")),
    }
}

/// What the emulation can't do, so that it never pretends to.
fn refuse(o: &Options, keys: &[&str]) -> Result<(), Failure> {
    match keys
        .iter()
        .find(|k| !matches!(o.get(**k), None | Some(Value::Null | Value::Bool(false))))
    {
        Some(key) => Err(Failure::new(
            "unsupported_option",
            format!(
                "`{key}` needs a commercial database and is not available in this emulation on public web search."
            ),
        )),
        None => Ok(()),
    }
}

/// Web results for `query`, as rows.
async fn web(
    state: &AppState,
    principal: &PrincipalId,
    query: &str,
    limit: usize,
    tbs: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let request = SearchRequest {
        query: query.chars().take(500).collect(),
        limit,
        sources: vec![SearchSource::Web {
            tbs: tbs.map(str::to_string),
            location: None,
        }],
        categories: Vec::new(),
        include_domains: Vec::new(),
        exclude_domains: Vec::new(),
        tbs: None,
        location: None,
        country: "US".into(),
        safe: None,
        timeout: DEFAULT_TIMEOUT,
        ignore_invalid_urls: true,
        highlights: false,
        scrape_options: None,
        retention: SearchRetention::Standard,
        tools: None,
    };
    let outcome = state
        .search
        .run(principal, &request, &state.shutdown)
        .await
        .map_err(|e| Failure {
            code: "search_failed",
            message: e.message,
            status: Some(e.code.http_status()),
        })?;
    let hits = outcome.data.get("web").and_then(Value::as_array);
    Ok(hits
        .into_iter()
        .flatten()
        .map(
            |hit| json!({ "name": hit["title"], "url": hit["url"], "snippet": hit["description"] }),
        )
        .collect())
}

/// `search/auto`: people or companies that match filters. The filters become search words.
async fn find_entities(
    state: &AppState,
    principal: &PrincipalId,
    o: &Options,
) -> Result<Value, Failure> {
    only(
        o,
        &[
            "entity",
            "query",
            "filters",
            "limit",
            "cursor",
            "count_only",
            "max_credits",
            "provider",
        ],
    )?;
    refuse(o, &["cursor", "count_only", "provider"])?;
    let entity = match word(o, "entity") {
        Some(e @ ("person" | "company")) => e,
        _ => {
            return Err(Failure::options(
                "Option `entity` must be `person` or `company`.",
            ));
        }
    };
    let empty = Map::new();
    let filters = match o.get("filters") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(filters)) => filters,
        Some(_) => return Err(Failure::options("Option `filters` must be an object.")),
    };
    const WORDS: &[&str] = &[
        "titles",
        "seniority",
        "functions",
        "company_domains",
        "locations",
        "industries",
        "technologies",
        "keywords",
    ];
    const RANGES: &[&str] = &["headcount", "founded_year"];
    if let Some(unknown) = filters
        .keys()
        .find(|k| !WORDS.contains(&k.as_str()) && !RANGES.contains(&k.as_str()))
    {
        return Err(Failure::options(format!("Unknown filter `{unknown}`.")));
    }
    let mut parts: Vec<String> = word(o, "query").map(str::to_string).into_iter().collect();
    for key in WORDS {
        let quoted: Vec<String> = words(filters, key)
            .iter()
            .map(|w| format!("\"{w}\""))
            .collect();
        if !quoted.is_empty() {
            parts.push(quoted.join(" OR "));
        }
    }
    if parts.is_empty() {
        return Err(Failure::options(
            "Give a query or at least one filter with words.",
        ));
    }
    parts.push(if entity == "person" {
        "people".into()
    } else {
        "company".into()
    });
    let rows = web(state, principal, &parts.join(" "), limit(o)?, None).await?;
    let unapplied: Vec<&str> = RANGES
        .iter()
        .copied()
        .filter(|k| filters.contains_key(*k))
        .collect();
    Ok(json!({
        "emulated": true, "entity": entity, "rows": rows, "next_cursor": null,
        "unapplied_filters": unapplied,
        "note": "Rows are public web search results for the filters as search words; they are \
                 not verified records.",
    }))
}

/// `enrich/auto`: what the public web says about named people or companies.
async fn enrich(state: &AppState, principal: &PrincipalId, o: &Options) -> Result<Value, Failure> {
    only(
        o,
        &[
            "people",
            "companies",
            "contact_fields",
            "profile",
            "verified_only",
            "max_credits",
        ],
    )?;
    let records = |key: &str| {
        o.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let (people, companies) = (records("people"), records("companies"));
    if people.is_empty() && companies.is_empty() || people.len() + companies.len() > 10 {
        return Err(Failure::options("Give 1 to 10 people and companies."));
    }
    let mut rows = Vec::new();
    for (kind, input) in people
        .iter()
        .map(|p| ("person", p))
        .chain(companies.iter().map(|c| ("company", c)))
    {
        let empty = Map::new();
        let fields = input.as_object().unwrap_or(&empty);
        const KEYS: &[&str] = &[
            "name",
            "first_name",
            "last_name",
            "company",
            "domain",
            "linkedin_url",
            "email",
            "phone",
        ];
        let query: Vec<&str> = KEYS.iter().filter_map(|k| word(fields, k)).collect();
        if query.is_empty() {
            return Err(Failure::options(format!(
                "A {kind} needs a name, domain or other identifier."
            )));
        }
        let matches = web(state, principal, &query.join(" "), 3, None).await?;
        let status = if matches.is_empty() {
            "not_found"
        } else {
            "matched"
        };
        rows.push(json!({ "kind": kind, "input": input, "status": status, "matches": matches }));
    }
    Ok(json!({
        "emulated": true, "rows": rows,
        // Contact details are not on the public web in a form that can be trusted.
        "unavailable_fields": o.get("contact_fields").cloned().unwrap_or(json!([])),
        "note": "Matches are public web search results, not verified profiles.",
    }))
}

/// `jobs/auto`: postings found by web search, or the given posting pages read in full.
async fn jobs(state: &AppState, principal: &PrincipalId, o: &Options) -> Result<Value, Failure> {
    only(
        o,
        &[
            "query",
            "location",
            "remote",
            "posted_within_days",
            "company",
            "url",
            "urls",
            "limit",
            "cursor",
            "max_credits",
            "provider",
            "group_by",
            "boards_only",
            "include_description",
        ],
    )?;
    refuse(
        o,
        &[
            "cursor",
            "provider",
            "group_by",
            "boards_only",
            "include_description",
        ],
    )?;
    let mut urls = words(o, "urls");
    urls.extend(word(o, "url").map(str::to_string));
    if !urls.is_empty() {
        if urls.len() > 10 {
            return Err(Failure::options("Give at most 10 posting URLs."));
        }
        let mut rows = Vec::new();
        for url in urls {
            rows.push(posting(state, principal, &url).await);
        }
        return Ok(json!({ "emulated": true, "rows": rows }));
    }
    let mut parts: Vec<String> = Vec::new();
    parts.extend(word(o, "company").map(|c| format!("{c} careers")));
    parts.extend(word(o, "query").map(str::to_string));
    if parts.is_empty() {
        return Err(Failure::options(
            "Give a query, a company, or posting URLs.",
        ));
    }
    parts.push("jobs".into());
    parts.extend(word(o, "location").map(str::to_string));
    if o.get("remote") == Some(&Value::Bool(true)) {
        parts.push("remote".into());
    }
    let recent = match o.get("posted_within_days") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|d| (1..=365).contains(d)) {
            Some(1) => Some("qdr:d"),
            Some(2..=7) => Some("qdr:w"),
            Some(8..=31) => Some("qdr:m"),
            Some(_) => Some("qdr:y"),
            None => {
                return Err(Failure::options(
                    "Option `posted_within_days` must be 1 to 365.",
                ));
            }
        },
    };
    let rows = web(state, principal, &parts.join(" "), limit(o)?, recent).await?;
    Ok(json!({
        "emulated": true, "rows": rows, "next_cursor": null,
        "note": "Rows are public web search results; read one with `url` to check it.",
    }))
}

/// One posting page, scraped like any other URL (same policy, same robots rules).
async fn posting(state: &AppState, principal: &PrincipalId, url: &str) -> Value {
    let scraped = match fc_wire::scrape::parse_target_url(Some(url)) {
        Ok(url) => {
            let request = ScrapeRequest {
                url,
                options: ScrapeOptions::default(),
            };
            state
                .scraper
                .scrape_as(&request, principal, &state.shutdown)
                .await
        }
        Err(e) => Err(e),
    };
    match scraped {
        Ok(doc) => {
            let found = (200..300).contains(&doc.metadata.status_code);
            let text: String = doc
                .markdown
                .unwrap_or_default()
                .chars()
                .take(MAX_DESCRIPTION)
                .collect();
            json!({
                "url": url, "status": if found { "found" } else { "gone" },
                "http_status": doc.metadata.status_code, "title": doc.metadata.title,
                "description": text,
            })
        }
        Err(e) => json!({ "url": url, "status": "error", "error": e.message }),
    }
}
