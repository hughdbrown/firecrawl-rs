//! `POST /v2/extract` and `GET /v2/extract/{id}`: durable extraction jobs.
//!
//! A job resolves its URLs (wildcards through map discovery, plus web search when asked), reads
//! each page through the ordinary scrape pipeline, and runs one schema-aware extraction over all
//! of them.
//!
//! # Durability
//!
//! The resolved URLs are work items. They stay *leased* until the result is committed, and the
//! result, the items, the terminal state and the webhook event commit in one transaction. So a
//! job interrupted by a restart runs again from its stored URL list and still produces exactly
//! one result; a page whose browser actions may already have run is not repeated. No transaction
//! is open during a fetch or a model call.
//!
//! # Scope
//!
//! What is fetched follows from the caller's URLs and search query alone. Model output is only
//! ever returned as data.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use fc_core::config::Config;
use fc_core::jobs::{ExtractRequest, MapRequest, SitemapMode};
use fc_core::scrape::{Format, ScrapeOptions, ScrapeRequest};
use fc_core::{
    ClaimedJob, Clock, ErrorCode, FcError, FcResult, JobKind, JobState, JobStatus, PrincipalId,
    WebSearch,
};
use fc_crawl::past_urls::StoredPastUrls;
use fc_crawl::runner::DurableMarker;
use fc_crawl::{Mapper, PageRequest, PageScraper};
use fc_jobs::JobEnd;
use fc_llm::{CompiledSchema, ExtractSpec, LlmRuntime, LlmSettings, SourceDoc, UsageMeter};
use fc_scrape::Scraper;
use fc_store::{Enqueued, Fence, NewWork, Stage, Store, StoreError, WorkItem, WorkState};
use futures::StreamExt as _;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::jobs::{
    PAGE_BYTES, Submission, check_job_options, check_webhook, find, idempotency, read_body,
    rfc3339, submit,
};
use crate::{ApiError, AppState, internal};

/// Pages one job reads at once.
const CONCURRENCY: usize = 4;
/// Attempts per page, and the delay before the second one.
const PAGE_ATTEMPTS: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(500);
/// Candidates considered per wildcard before the page budget applies.
const MAX_CANDIDATES: usize = 5000;
const MAP_DEADLINE: Duration = Duration::from_secs(120);

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/extract", post(start))
        .route("/v2/extract/{id}", get(status))
}

/// One entry of `urls`.
#[derive(Debug, Clone)]
struct Target {
    /// The page itself, or where discovery starts for a wildcard.
    url: Url,
    /// Matches the path and query of pages the wildcard covers.
    wildcard: Option<Regex>,
}

/// Parse a URL or a glob (`https://example.com/blog/*`). `*` matches any text, and is only
/// allowed in the path and query.
fn parse_target(raw: &str) -> FcResult<Target> {
    let invalid = || {
        FcError::new(
            ErrorCode::InvalidUrl,
            "Invalid URL in urls. URLs must be http(s) URLs; `*` may only appear in the path",
        )
    };
    let url = fc_wire::scrape::parse_target_url(Some(raw))?;
    if url.host_str().is_none_or(|host| host.contains('*')) {
        return Err(invalid());
    }
    let glob = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let Some(star) = glob.find('*') else {
        return Ok(Target {
            url,
            wildcard: None,
        });
    };
    let mut pattern: String = glob
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    if let Some(base) = pattern.strip_suffix("/.*") {
        // `/blog/*` covers `/blog` as well.
        pattern = format!("{base}(?:/.*)?");
    }
    let wildcard = Regex::new(&format!("^{pattern}$")).map_err(|_| invalid())?;
    let mut start = url;
    start.set_query(None);
    start.set_fragment(None);
    let fixed = &glob[..star];
    let directory = fixed.rfind('/').map_or("/", |slash| &fixed[..=slash]);
    start.set_path(directory);
    Ok(Target {
        url: start,
        wildcard: Some(wildcard),
    })
}

fn matches(wildcard: &Regex, url: &Url) -> bool {
    match url.query() {
        Some(query) => wildcard.is_match(&format!("{}?{query}", url.path())),
        None => wildcard.is_match(url.path()),
    }
}

/// What a job is asked to read, with the entries that aren't URLs.
fn targets(urls: &[String]) -> (Vec<Target>, Vec<String>, Option<FcError>) {
    let (mut valid, mut invalid, mut first_error) = (Vec::new(), Vec::new(), None);
    for raw in urls {
        match parse_target(raw) {
            Ok(target) => valid.push(target),
            Err(error) => {
                invalid.push(raw.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    (valid, invalid, first_error)
}

/// The options pages are read with: the caller's, but always and only Markdown. Privacy options
/// (`redactPII`, `checkPromptInjection`) are kept, so the model sees what they let through.
fn page_options(request: &ExtractRequest) -> ScrapeOptions {
    ScrapeOptions {
        formats: vec![Format::Markdown],
        ..request.scrape_options.clone()
    }
}

async fn start(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let (body, raw) = read_body(body)?;
    let request = fc_wire::parse_extract_request(&body)?;
    let engine = state.jobs.extract();
    let llm = engine.llm()?;
    if let Some(schema) = &request.schema {
        CompiledSchema::compile(schema, &llm.settings().ref_policy).map_err(FcError::from)?;
    }
    if request.scrape_options.zero_data_retention {
        llm.require_zdr(&llm.endpoint()).map_err(FcError::from)?;
    }
    check_job_options(&state, &page_options(&request))?;
    let max = state.config.budgets.max_extract_urls;
    if request.urls.len() > max {
        return Err(ApiError(FcError::bad_request(format!(
            "urls may contain at most {max} URLs"
        ))));
    }
    let (valid, invalid, error) = targets(&request.urls);
    if let Some(error) = error.filter(|_| !request.ignore_invalid_urls) {
        return Err(ApiError(error));
    }
    if request.enable_web_search {
        if request.prompt.is_none() {
            return Err(ApiError(FcError::bad_request(
                "enableWebSearch needs a prompt to search for",
            )));
        }
        engine.web_search()?;
        if request.scrape_options.zero_data_retention && !state.config.search.zdr_safe {
            // The same rule as `/v2/search` with `enterprise: ["zdr"]`: the prompt is the query.
            return Err(ApiError(FcError::new(
                ErrorCode::Forbidden,
                "enableWebSearch with zeroDataRetention is not enabled on this server; the \
                 operator must vouch for the search provider with `search.zdr_safe = true`",
            )));
        }
    } else if valid.is_empty() {
        return Err(ApiError(FcError::bad_request(
            "urls must contain at least one valid URL, unless enableWebSearch is set",
        )));
    }
    let webhook = check_webhook(&state, request.webhook.as_ref())?;
    let id = submit(
        &state,
        &principal,
        Submission {
            kind: JobKind::Extract,
            zdr: request.scrape_options.zero_data_retention,
            webhook,
            idempotency: idempotency("POST /v2/extract", &headers, &raw)?,
            items: Vec::new(),
            body,
        },
    )
    .await?;
    let mut response = json!({ "success": true, "id": id.to_string() });
    if request.ignore_invalid_urls {
        response["invalidURLs"] = json!(invalid);
    }
    Ok(axum::Json(response))
}

async fn status(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    let view = find(&state, &principal, JobKind::Extract, &id).await?;
    let gone = || {
        ApiError(
            FcError::new(
                ErrorCode::Gone,
                "the result of this zero-data-retention extraction is no longer available",
            )
            .with_details(json!({ "reason": "zdr_expired" })),
        )
    };
    let page = match state
        .store
        .read_results(&view, 0, 1, PAGE_BYTES, state.clock.now_utc())
        .await
    {
        Ok(page) if page.gone => return Err(gone()),
        Ok(page) => page,
        Err(StoreError::KeyLost) => return Err(gone()),
        Err(e) => return Err(internal("reading an extract result", &e)),
    };
    let status = match JobStatus::from(view.job.state) {
        JobStatus::Scraping => "processing",
        other => other.as_str(),
    };
    let mut body = json!({
        "success": true,
        "status": status,
        "expiresAt": rfc3339(view.job.expires_at),
    });
    if let Some(Value::Object(result)) = page.items.into_iter().next() {
        for name in ["data", "sources", "warning", "tokensUsed"] {
            if let Some(value) = result.get(name) {
                body[name] = value.clone();
            }
        }
    }
    if let Some(error) = &view.error {
        body["error"] = json!(error);
        body["code"] = json!(view.error_code);
    }
    Ok(axum::Json(body))
}

/// Sources keyed the documented way, by field name (`siteName`, nested `address.city`), rather
/// than by JSON pointer.
fn field_sources(sources: Value) -> Value {
    let Value::Object(map) = sources else {
        return sources;
    };
    map.into_iter()
        .map(|(pointer, urls)| {
            let Some(path) = pointer.strip_prefix('/') else {
                return (pointer, urls);
            };
            let name = path
                .split('/')
                .map(|part| part.replace("~1", "/").replace("~0", "~"))
                .collect::<Vec<_>>()
                .join(".");
            (name, urls)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// A page the job read.
struct Read {
    url: String,
    markdown: String,
    tokens: u64,
}

/// Why a run stopped without a result.
enum Stop {
    Interrupted,
    LeaseLost,
    Failed(FcError),
}

impl From<StoreError> for Stop {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::LeaseLost => Stop::LeaseLost,
            other => {
                tracing::error!(error = %other, "extract job storage failed");
                Stop::Failed(FcError::internal("Internal Server Error"))
            }
        }
    }
}

impl From<FcError> for Stop {
    fn from(e: FcError) -> Self {
        Stop::Failed(e)
    }
}

/// Runs extract jobs.
#[derive(Debug, Clone)]
pub(crate) struct ExtractEngine {
    config: Arc<Config>,
    store: Store,
    clock: Arc<dyn Clock>,
    pages: Arc<dyn PageScraper>,
    mapper: Mapper,
    llm: Option<LlmRuntime>,
    web_search: Arc<OnceLock<Arc<dyn WebSearch>>>,
}

impl ExtractEngine {
    pub(crate) fn new(
        config: &Arc<Config>,
        scraper: &Scraper,
        past_urls: &StoredPastUrls,
        store: &Store,
        clock: &Arc<dyn Clock>,
        pages: Arc<dyn PageScraper>,
    ) -> Self {
        Self {
            // Its own mapper, without a sitemap cache: a ZDR job must leave nothing behind.
            mapper: Mapper::new(scraper.fetcher(), scraper.robots(), config)
                .with_past_urls(Arc::new(past_urls.clone())),
            config: config.clone(),
            store: store.clone(),
            clock: clock.clone(),
            pages,
            llm: scraper.llm().cloned(),
            web_search: Arc::default(),
        }
    }

    pub(crate) fn set_web_search(&self, search: Arc<dyn WebSearch>) {
        let _ = self.web_search.set(search);
    }

    fn llm(&self) -> FcResult<&LlmRuntime> {
        self.llm.as_ref().ok_or_else(|| {
            FcError::unavailable(
                "The LLM endpoint needed by `extract`",
                "set `llm.enabled = true` and `llm.model` in ferrocrawl.toml",
            )
            .with_details(json!({ "feature": "extract" }))
        })
    }

    fn web_search(&self) -> FcResult<&Arc<dyn WebSearch>> {
        self.web_search.get().ok_or_else(|| {
            FcError::unavailable(
                "The web search provider needed by `enableWebSearch`",
                "configure [search] in ferrocrawl.toml",
            )
            .with_details(json!({ "feature": "enableWebSearch" }))
        })
    }

    /// Run (or resume) an extract job.
    ///
    /// # Errors
    /// Failures of the job as a whole; the caller records them.
    pub(crate) async fn run(
        &self,
        job: &ClaimedJob,
        request: &ExtractRequest,
        cancel: &CancellationToken,
    ) -> FcResult<JobEnd> {
        match self.drive(job, request, cancel).await {
            Ok(()) => Ok(JobEnd::Finished),
            Err(Stop::Interrupted) => Ok(JobEnd::Interrupted),
            Err(Stop::LeaseLost) => Ok(JobEnd::LeaseLost),
            // A cancelled fetch or model call reports an error of its own.
            Err(Stop::Failed(_)) if cancel.is_cancelled() => Ok(JobEnd::Interrupted),
            Err(Stop::Failed(error)) => Err(error),
        }
    }

    async fn drive(
        &self,
        job: &ClaimedJob,
        request: &ExtractRequest,
        cancel: &CancellationToken,
    ) -> Result<(), Stop> {
        let fence = Fence::from(job.lease());
        let principal = &job.job.principal;
        let llm = self.llm()?;
        if request.scrape_options.zero_data_retention {
            // Approvals may have changed since the job was accepted (a restart).
            llm.require_zdr(&llm.endpoint()).map_err(FcError::from)?;
        }
        let mut warnings = Vec::new();
        let items = self
            .resolve(&fence, principal, request, cancel, &mut warnings)
            .await?;
        let read = self
            .read(&fence, principal, request, &items, cancel, &mut warnings)
            .await?;
        if read.is_empty() {
            return Err(Stop::Failed(FcError::new(
                ErrorCode::Unprocessable,
                format!(
                    "Failed to extract data: no page could be read. {}",
                    warnings.join(" ")
                ),
            )));
        }
        let meter = UsageMeter::new();
        let client = llm.client(&meter);
        let docs: Vec<SourceDoc<'_>> = read
            .iter()
            .map(|page| SourceDoc {
                url: Some(&page.url),
                content: &page.markdown,
            })
            .collect();
        let spec = ExtractSpec {
            prompt: request.prompt.as_deref(),
            schema: request.schema.as_ref(),
            show_sources: request.show_sources,
        };
        let settings = LlmSettings {
            max_chunks: self.config.llm.max_extract_chunks,
            // The job deadline is enforced by the runner, through `cancel`.
            deadline: None,
            ..llm.settings()
        };
        let extraction = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Stop::Interrupted),
            extraction = fc_llm::extract(&client, &docs, &spec, &settings) => extraction,
        }
        .map_err(FcError::from)?;
        warnings.extend(extraction.warnings);
        let tokens = meter.snapshot().total_tokens() + read.iter().map(|p| p.tokens).sum::<u64>();
        let mut result = json!({
            // The contract types `data` as an object, also when nothing was found.
            "data": if extraction.data.is_null() { json!({}) } else { extraction.data },
            "tokensUsed": tokens,
        });
        if let Some(sources) = extraction.sources {
            result["sources"] = field_sources(sources);
        }
        if !warnings.is_empty() {
            result["warning"] = json!(warnings.join(" "));
        }
        self.commit(&fence, &items, &read, result).await
    }

    /// The job's work items, all leased. Resolved once; a resumed job reuses the stored list.
    async fn resolve(
        &self,
        fence: &Fence,
        principal: &PrincipalId,
        request: &ExtractRequest,
        cancel: &CancellationToken,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<WorkItem>, Stop> {
        let now = self.clock.now_utc();
        let mut tx = self.store.work_tx(fence).await?;
        let (stage, _) = tx.progress().await?;
        if stage < Stage::Started {
            tx.set_stage(Stage::Started).await?;
            tx.emit("started", true, json!([]), None, now).await?;
        }
        for lost in tx.recover_leased().await? {
            warnings.push(format!(
                "{}: the browser actions may have run before the server stopped, so the page \
                 was not read again ({}).",
                lost.work.fetch_url,
                ErrorCode::ActionOutcomeUnknown.as_str()
            ));
        }
        tx.commit().await?;
        if stage < Stage::Seeded {
            let urls = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Stop::Interrupted),
                urls = self.discover(principal, request, cancel, warnings) => urls?,
            };
            let max = self.config.budgets.max_extract_urls;
            let mut tx = self.store.work_tx(fence).await?;
            for url in &urls {
                let item = NewWork {
                    dedup_key: url.to_string(),
                    requested_url: url.to_string(),
                    fetch_url: url.to_string(),
                    depth: 0,
                    source: "start".into(),
                    external: false,
                    discovered_from: None,
                };
                if tx.enqueue(&item, max, max).await? == Enqueued::LimitReached {
                    break;
                }
            }
            tx.set_stage(Stage::Seeded).await?;
            tx.commit().await?;
        }
        let mut tx = self.store.work_tx(fence).await?;
        let mut items = Vec::new();
        while let Some(item) = tx.lease_next(self.clock.now_utc()).await? {
            items.push(item);
        }
        tx.commit().await?;
        Ok(items)
    }

    /// The pages to read, in the order the caller gave, within `budgets.max_extract_urls`.
    async fn discover(
        &self,
        principal: &PrincipalId,
        request: &ExtractRequest,
        cancel: &CancellationToken,
        warnings: &mut Vec<String>,
    ) -> FcResult<Vec<Url>> {
        let (targets, _, _) = targets(&request.urls);
        let mut found: Vec<Url> = Vec::new();
        for target in targets {
            let Some(wildcard) = &target.wildcard else {
                found.push(target.url);
                continue;
            };
            let map = MapRequest {
                url: target.url.clone(),
                search: None,
                sitemap: if request.ignore_sitemap {
                    SitemapMode::Skip
                } else {
                    SitemapMode::Include
                },
                include_subdomains: request.include_subdomains,
                ignore_query_parameters: false,
                ignore_cache: true,
                limit: MAX_CANDIDATES,
                timeout: Some(MAP_DEADLINE),
                location: request.scrape_options.location.clone(),
            };
            let outcome = match self.mapper.map(principal, &map, cancel).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    warnings.push(format!(
                        "{} could not be searched for pages: {}.",
                        target.url, error.message
                    ));
                    continue;
                }
            };
            warnings.extend(outcome.warnings);
            found.extend(
                outcome
                    .links
                    .iter()
                    .filter_map(|link| Url::parse(&link.url).ok())
                    .filter(|url| matches(wildcard, url)),
            );
        }
        let max = self.config.budgets.max_extract_urls;
        if request.enable_web_search
            && let Some(prompt) = &request.prompt
        {
            let private = request.scrape_options.zero_data_retention;
            let search = self.web_search()?;
            let results = search.search(prompt, max.min(10), private).await?;
            found.extend(results);
        }
        let mut seen = HashSet::new();
        found.retain(|url| seen.insert(url.to_string()));
        if found.len() > max {
            warnings.push(format!(
                "{} pages matched but at most {max} are read per extraction.",
                found.len()
            ));
            found.truncate(max);
        }
        Ok(found)
    }

    async fn read(
        &self,
        fence: &Fence,
        principal: &PrincipalId,
        request: &ExtractRequest,
        items: &[WorkItem],
        cancel: &CancellationToken,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<Read>, Stop> {
        let options = page_options(request);
        let work: Vec<_> = items
            .iter()
            .map(|item| {
                let options = options.clone();
                async move {
                    (
                        item.work.fetch_url.clone(),
                        self.read_page(fence, principal, item, options, cancel)
                            .await,
                    )
                }
            })
            .collect();
        let mut results = futures::stream::iter(work).buffered(CONCURRENCY);
        let mut read = Vec::new();
        // More text than the model may examine is not worth holding in memory.
        let llm = &self.config.llm;
        let mut room = llm
            .max_extract_chunks
            .saturating_mul(llm.max_context_tokens)
            .saturating_mul(4);
        loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Stop::Interrupted),
                next = results.next() => next,
            };
            match next {
                None => return Ok(read),
                Some((_, Ok((mut page, warning)))) => {
                    if page.markdown.len() > room {
                        page.markdown
                            .truncate(page.markdown.floor_char_boundary(room));
                        warnings.push(format!(
                            "{}: only part of the page fits this extraction.",
                            page.url
                        ));
                    }
                    room -= page.markdown.len();
                    if let Some(warning) = warning {
                        warnings.push(format!("{}: {warning}", page.url));
                    }
                    read.push(page);
                }
                Some((url, Err(error))) => {
                    warnings.push(format!("{url} could not be read: {}.", error.message));
                }
            }
        }
    }

    async fn read_page(
        &self,
        fence: &Fence,
        principal: &PrincipalId,
        item: &WorkItem,
        options: ScrapeOptions,
        cancel: &CancellationToken,
    ) -> FcResult<(Read, Option<String>)> {
        let url = Url::parse(&item.work.fetch_url)
            .map_err(|e| FcError::internal(format!("stored work item URL: {e}")))?;
        let request = ScrapeRequest { url, options };
        let mut attempt = 1;
        let page = loop {
            let error = match self
                .pages
                .scrape_page(PageRequest {
                    request: &request,
                    principal,
                    check_robots: self.config.fetch.respect_robots_default,
                    host_delay: Duration::ZERO,
                    effects: Arc::new(DurableMarker {
                        store: self.store.clone(),
                        fence: fence.clone(),
                        seq: item.seq,
                    }),
                    cancel,
                })
                .await
            {
                Ok(page) if (200..300).contains(&page.status) => break page,
                Ok(page) => {
                    return Err(FcError::new(
                        ErrorCode::BadGateway,
                        format!("the page answered with HTTP {}", page.status),
                    ));
                }
                Err(error) => error,
            };
            let unrepeatable = !request.options.actions.is_empty()
                && self
                    .store
                    .effects_started(fence.job_id, item.seq)
                    .await
                    .unwrap_or(true);
            if unrepeatable || attempt >= PAGE_ATTEMPTS || !error.code.retryable() {
                return Err(error);
            }
            self.clock.sleep(BACKOFF * attempt).await;
            attempt += 1;
        };
        let mut wire = page.wire;
        Ok((
            Read {
                url: page.final_url.to_string(),
                markdown: match wire["markdown"].take() {
                    Value::String(text) => text,
                    _ => String::new(),
                },
                tokens: wire["metadata"]["tokensUsed"].as_u64().unwrap_or(0),
            },
            wire["warning"].as_str().map(str::to_string),
        ))
    }

    /// Commit the result, the work items, the terminal state and the webhook event together.
    async fn commit(
        &self,
        fence: &Fence,
        items: &[WorkItem],
        read: &[Read],
        result: Value,
    ) -> Result<(), Stop> {
        let now = self.clock.now_utc();
        let storage = &self.config.storage;
        let mut event = json!({
            "success": true,
            "data": result["data"],
            "extractId": fence.job_id.to_string(),
            // A cost in dollars upstream; a self-hosted model has none.
            "llmUsage": 0,
            "totalUrlsScraped": read.len(),
            "tokensUsed": result["tokensUsed"],
        });
        if let Some(sources) = result.get("sources") {
            event["sources"] = sources.clone();
        }
        let mut tx = self.store.work_tx(fence).await?;
        for item in items {
            tx.settle(&item.work.dedup_key, WorkState::Done, None)
                .await?;
        }
        tx.put_result(
            0,
            "",
            &result,
            now,
            Duration::from_secs(storage.zdr_result_ttl_secs),
        )
        .await?;
        tx.finish(
            JobState::Succeeded,
            None,
            now,
            Duration::from_secs(storage.job_retention_hours.saturating_mul(3600)),
        )
        .await?;
        tx.emit("completed", true, json!([event]), None, now)
            .await?;
        Ok(tx.commit().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_keyed_by_field_name() {
        assert_eq!(
            field_sources(json!({"/name": ["u"], "/a/city": ["v"], "/x~1y": [], "": ["w"]})),
            json!({"name": ["u"], "a.city": ["v"], "x/y": [], "": ["w"]})
        );
    }

    #[test]
    fn globs_become_a_start_page_and_a_pattern() {
        let t = parse_target("https://a.example/blog/*").unwrap();
        assert_eq!(t.url.as_str(), "https://a.example/blog/");
        let covers = |url: &str| matches(t.wildcard.as_ref().unwrap(), &Url::parse(url).unwrap());
        assert!(covers("https://a.example/blog"));
        assert!(covers("https://a.example/blog/x/y?z=1"));
        assert!(!covers("https://a.example/blogroll"));
        assert!(!covers("https://a.example/"));

        let t = parse_target("https://a.example/*").unwrap();
        assert_eq!(t.url.as_str(), "https://a.example/");
        assert!(matches(
            t.wildcard.as_ref().unwrap(),
            &Url::parse("https://a.example/").unwrap()
        ));

        let t = parse_target("https://a.example/p/item-*/spec").unwrap();
        assert_eq!(t.url.as_str(), "https://a.example/p/");
        let pattern = t.wildcard.unwrap();
        assert!(matches(
            &pattern,
            &Url::parse("https://a.example/p/item-7/spec").unwrap()
        ));
        assert!(!matches(
            &pattern,
            &Url::parse("https://a.example/p/item-7").unwrap()
        ));

        let t = parse_target("https://a.example/exact?q=1").unwrap();
        assert!(t.wildcard.is_none());
        assert_eq!(t.url.as_str(), "https://a.example/exact?q=1");
        // A dot is a dot, not a pattern.
        let t = parse_target("https://a.example/a.b/*").unwrap();
        assert!(!matches(
            t.wildcard.as_ref().unwrap(),
            &Url::parse("https://a.example/aXb/c").unwrap()
        ));
        for bad in [
            "https://*.example.com/",
            "ftp://a.example/*",
            "",
            "https://*/",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
    }
}
