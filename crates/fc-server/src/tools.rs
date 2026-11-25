//! The tool registry on the API: provider calls on `POST /v2/scrape` (`alexandria`), tool
//! discovery for scrape and search (`data.tools`), and the composite capabilities that are
//! emulated on web search, scrape and JSON extraction.

use std::time::Duration;

use axum::response::{IntoResponse, Response};
use fc_core::jobs::{SearchRequest, SearchRetention, SearchSource};
use fc_core::scrape::{Document, JsonSpec, ScrapeOptions, ScrapeRequest};
use fc_core::tools::{ToolCall, ToolDetail};
use fc_core::{ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_llm::{LlmRuntime, SourceDoc, UsageMeter};
use fc_store::ToolRequest;
use fc_tools::{Done, Failure};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::{ApiError, AppState, internal};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Characters of a scraped posting that a composite returns.
const MAX_DESCRIPTION: usize = 20_000;
/// Result pages of one composite call that are read with the model.
const MAX_READ: usize = 5;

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
    // Reading pages stops early enough for a call to answer with what it has by then.
    let read_until = Instant::now() + timeout - timeout / 10;
    let calls = request.calls.iter().map(|call| async move {
        match tokio::time::timeout(timeout, one(state, principal, call, read_until)).await {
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

async fn one(
    state: &AppState,
    principal: &PrincipalId,
    call: &ToolCall,
    read_until: Instant,
) -> Value {
    let reader = Reader {
        state,
        principal,
        llm: state.scraper.llm(),
        until: read_until,
    };
    let composite = match (call.provider.as_str(), call.capability.as_str()) {
        ("firecrawl", "search/auto") => find_entities(&reader, &call.options).await,
        ("firecrawl", "enrich/auto") => enrich(&reader, &call.options).await,
        ("firecrawl", "jobs/auto") => jobs(&reader, &call.options).await,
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
            format!("`{key}` is not available in this emulation on public web search."),
        )),
        None => Ok(()),
    }
}

/// What the model looks for on a page.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Person,
    Company,
    Job,
}

impl Kind {
    fn parse(entity: &str) -> Option<Self> {
        match entity {
            "person" => Some(Self::Person),
            "company" => Some(Self::Company),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Company => "company",
            Self::Job => "job posting",
        }
    }

    /// No contact field, and no free text about a person or company that could carry one.
    fn schema(self) -> Value {
        let text = json!({ "type": "string" });
        let properties = match self {
            Self::Person => json!({
                "name": text, "title": text, "company": text, "location": text,
            }),
            Self::Company => json!({
                "name": text, "domain": text, "industry": text, "headquarters": text,
                "founded_year": { "type": "integer" }, "headcount": text,
            }),
            Self::Job => json!({
                "title": text, "company": text, "location": text,
                "remote": { "type": "boolean" }, "employment_type": text, "salary": text,
                "posted_date": text, "open": { "type": "boolean" }, "summary": text,
            }),
        };
        let mut schema = json!({
            "type": "object", "properties": properties, "additionalProperties": false,
        });
        schema["properties"]["is_match"] = json!({ "type": "boolean" });
        schema
    }
}

/// Reads public pages for a composite. The page is fetched under the same policy as any scrape;
/// what the model returns is data and is never fetched.
struct Reader<'a> {
    state: &'a AppState,
    principal: &'a PrincipalId,
    /// Without a model, rows are search results only.
    llm: Option<&'a LlmRuntime>,
    until: Instant,
}

impl Reader<'_> {
    /// How this answer's rows were read.
    fn extraction(&self) -> &'static str {
        if self.llm.is_some() {
            "model"
        } else {
            "not_configured"
        }
    }

    async fn bounded<T>(&self, work: impl Future<Output = FcResult<T>>) -> FcResult<T> {
        tokio::time::timeout_at(self.until, work)
            .await
            .unwrap_or_else(|_| {
                Err(FcError::new(
                    ErrorCode::RequestTimeout,
                    "The page was not read in time.",
                ))
            })
    }

    async fn page(&self, url: &str) -> FcResult<Document> {
        let request = ScrapeRequest {
            url: fc_wire::scrape::parse_target_url(Some(url))?,
            options: ScrapeOptions::default(),
        };
        self.bounded(
            self.state
                .scraper
                .scrape_as(&request, self.principal, &self.state.shutdown),
        )
        .await
    }

    /// The facts `markdown` states about the one `kind` it is about. `None` when it is not
    /// about `subject`, or about no `kind` at all.
    async fn facts(
        &self,
        llm: &LlmRuntime,
        kind: Kind,
        subject: Option<&str>,
        url: &str,
        markdown: &str,
    ) -> FcResult<Option<Value>> {
        let name = kind.name();
        let about = subject.map_or_else(
            || format!("one {name}"),
            |s| format!("the {name} identified by {s}"),
        );
        let spec = JsonSpec {
            schema: Some(kind.schema()),
            prompt: Some(format!(
                "What does this page state about {about}? Set is_match to true only if the page \
                 is mainly about {about}; a list or directory is not a match."
            )),
        };
        let page = SourceDoc {
            url: Some(url),
            content: markdown,
        };
        let client = llm.client(&UsageMeter::new());
        let settings = llm.settings();
        let found = self
            .bounded(async {
                fc_llm::json_format(client.as_ref(), page, &spec, &settings)
                    .await
                    .map_err(FcError::from)
            })
            .await?;
        let Value::Object(mut facts) = found.data else {
            return Ok(None);
        };
        let matched = facts.remove("is_match") == Some(Value::Bool(true));
        Ok((matched && !facts.is_empty()).then_some(Value::Object(facts)))
    }

    /// The facts on the page at `url`. `None` as for [`Reader::facts`].
    async fn read(
        &self,
        llm: &LlmRuntime,
        kind: Kind,
        subject: Option<&str>,
        url: &str,
    ) -> FcResult<Option<Value>> {
        let doc = self.page(url).await?;
        if !(200..300).contains(&doc.metadata.status_code) {
            return Err(FcError::new(
                ErrorCode::BadGateway,
                format!("the page answered with HTTP {}", doc.metadata.status_code),
            ));
        }
        let markdown = doc.markdown.unwrap_or_default();
        self.facts(llm, kind, subject, url, &markdown).await
    }

    /// Add `details` (or `details_error`) to the first rows. Every other row stays what the
    /// search returned.
    async fn detail(&self, rows: &mut [Value], kind: Kind) {
        let Some(llm) = self.llm else { return };
        let work = rows.iter_mut().take(MAX_READ).map(|row| async move {
            let url = row["url"].as_str().unwrap_or_default().to_string();
            put(row, self.read(llm, kind, None, &url).await);
        });
        futures::future::join_all(work).await;
    }
}

/// Record what reading a row's page gave.
fn put(row: &mut Value, read: FcResult<Option<Value>>) {
    match read {
        Ok(facts) => row["details"] = facts.unwrap_or(Value::Null),
        Err(e) => row["details_error"] = json!(e.message),
    }
}

/// Web results for `query`, as rows.
async fn web(
    reader: &Reader<'_>,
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
    let outcome = reader
        .state
        .search
        .run(reader.principal, &request, &reader.state.shutdown)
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
async fn find_entities(reader: &Reader<'_>, o: &Options) -> Result<Value, Failure> {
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
    let Some(kind) = word(o, "entity").and_then(Kind::parse) else {
        return Err(Failure::options(
            "Option `entity` must be `person` or `company`.",
        ));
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
    parts.push(match kind {
        Kind::Person => "people".into(),
        _ => "company".into(),
    });
    let mut rows = web(reader, &parts.join(" "), limit(o)?, None).await?;
    reader.detail(&mut rows, kind).await;
    let unapplied: Vec<&str> = RANGES
        .iter()
        .copied()
        .filter(|k| filters.contains_key(*k))
        .collect();
    Ok(json!({
        "emulated": true, "entity": kind.name(), "rows": rows, "next_cursor": null,
        "unapplied_filters": unapplied, "extraction": reader.extraction(),
        "note": "Rows are public web search results for the filters as search words; they are \
                 not verified records. `details` is what a model read on the page.",
    }))
}

/// `enrich/auto`: what the public web says about named people or companies.
async fn enrich(reader: &Reader<'_>, o: &Options) -> Result<Value, Failure> {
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
        .map(|p| (Kind::Person, p))
        .chain(companies.iter().map(|c| (Kind::Company, c)))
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
                "A {} needs a name, domain or other identifier.",
                kind.name()
            )));
        }
        let matches = web(reader, &query.join(" "), 3, None).await?;
        let status = if matches.is_empty() {
            "not_found"
        } else {
            "matched"
        };
        rows.push((
            kind,
            query.join(", "),
            json!({ "kind": kind.name(), "input": input, "status": status, "matches": matches }),
        ));
    }
    let rows = rows.into_iter().map(|(kind, subject, mut row)| async move {
        // Best result first, until one is about this person or company.
        let Some(llm) = reader.llm else { return row };
        let urls = row["matches"].as_array().into_iter().flatten();
        let urls: Vec<String> = urls
            .filter_map(|hit| hit["url"].as_str().map(str::to_string))
            .collect();
        let mut error = None;
        for url in urls {
            match reader.read(llm, kind, Some(&subject), &url).await {
                Ok(Some(facts)) => {
                    row["profile"] = facts;
                    row["profile_url"] = json!(url);
                    return row;
                }
                Ok(None) => {}
                Err(e) => error = Some(e.message),
            }
        }
        if let Some(error) = error {
            row["profile_error"] = json!(error);
        }
        row
    });
    let rows = futures::future::join_all(rows).await;
    Ok(json!({
        "emulated": true, "rows": rows, "extraction": reader.extraction(),
        // Contact details are not on the public web in a form that can be trusted.
        "unavailable_fields": o.get("contact_fields").cloned().unwrap_or(json!([])),
        "note": "Matches are public web search results, not verified profiles. `profile` is \
                 what a model read on the page at `profile_url`.",
    }))
}

/// `jobs/auto`: postings found by web search, or the given posting pages read in full.
async fn jobs(reader: &Reader<'_>, o: &Options) -> Result<Value, Failure> {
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
        let rows = urls.iter().map(|url| posting(reader, url));
        let rows = futures::future::join_all(rows).await;
        return Ok(json!({ "emulated": true, "rows": rows, "extraction": reader.extraction() }));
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
    let mut rows = web(reader, &parts.join(" "), limit(o)?, recent).await?;
    reader.detail(&mut rows, Kind::Job).await;
    Ok(json!({
        "emulated": true, "rows": rows, "next_cursor": null, "extraction": reader.extraction(),
        "note": "Rows are public web search results; read one with `url` to check it. \
                 `details` is what a model read on the page.",
    }))
}

/// One posting page, scraped like any other URL (same policy, same robots rules).
async fn posting(reader: &Reader<'_>, url: &str) -> Value {
    let doc = match reader.page(url).await {
        Ok(doc) => doc,
        Err(e) => return json!({ "url": url, "status": "error", "error": e.message }),
    };
    let found = (200..300).contains(&doc.metadata.status_code);
    let markdown = doc.markdown.unwrap_or_default();
    let text: String = markdown.chars().take(MAX_DESCRIPTION).collect();
    let mut row = json!({
        "url": url, "status": if found { "found" } else { "gone" },
        "http_status": doc.metadata.status_code, "title": doc.metadata.title,
        "description": text,
    });
    if found && let Some(llm) = reader.llm {
        put(
            &mut row,
            reader.facts(llm, Kind::Job, None, url, &markdown).await,
        );
    }
    row
}
