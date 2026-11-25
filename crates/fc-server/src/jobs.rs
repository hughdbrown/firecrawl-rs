//! Crawl and batch-scrape routes, and the executor that runs their jobs.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use fc_core::config::Config;
use fc_core::index::{IndexedPage, PageSink};
use fc_core::jobs::Webhook;
use fc_core::scrape::{Format, ScrapeOptions};
use fc_core::{
    ClaimedJob, Clock, ErrorCode, FcError, FcResult, Job, JobId, JobKind, JobState, JobStatus,
    PrincipalId, WebSearch,
};
use fc_crawl::past_urls::StoredPastUrls;
use fc_crawl::runner::{batch_work, to_work};
use fc_crawl::{
    CrawlEngine, CrawlPlan, MapLink, PageRequest, PageScraper, PastUrlStore, RunEnd, RunSettings,
    ScrapedPage,
};
use fc_jobs::{JobEnd, JobExecutor, JobRunner, RunnerSettings, WebhookDispatcher};
use fc_net::WebhookClient;
use fc_scrape::{ScrapeContext, Scraper};
use fc_store::{
    Created, Idempotency, JobLimits, JobView, NewJob, NewWork, Store, StoreError, StoredWebhook,
};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::extract::ExtractEngine;
use crate::{ApiError, AppState, internal, parse_json};

/// The documented page size.
pub(crate) const PAGE_BYTES: u64 = 10 * 1024 * 1024 - 64 * 1024;
const PAGE_ITEMS: usize = 1000;
const MAX_IDEMPOTENCY_KEY: usize = 256;

/// Job execution for the server.
#[derive(Debug, Clone)]
pub struct ServerJobs {
    runner: JobRunner,
    executor: Arc<Executor>,
    store: Store,
    clock: Arc<dyn Clock>,
    webhook_secret: String,
}

impl ServerJobs {
    pub(crate) fn new(
        config: &Arc<Config>,
        scraper: &Scraper,
        past_urls: &StoredPastUrls,
        store: &Store,
        clock: &Arc<dyn Clock>,
        index: Arc<dyn PageSink>,
    ) -> Self {
        let pages: Arc<dyn PageScraper> = Arc::new(Pages {
            scraper: scraper.clone(),
            past_urls: past_urls.clone(),
            index,
        });
        let extract = ExtractEngine::new(config, scraper, past_urls, store, clock, pages.clone());
        let engine = CrawlEngine::new(
            store.clone(),
            clock.clone(),
            config.clone(),
            pages,
            scraper.fetcher(),
            scraper.robots(),
            RunSettings::default(),
        );
        Self {
            runner: JobRunner::new(
                store.clone(),
                clock.clone(),
                RunnerSettings::from_config(config),
            ),
            executor: Arc::new(Executor {
                engine,
                extract,
                store: store.clone(),
            }),
            store: store.clone(),
            clock: clock.clone(),
            webhook_secret: config.storage.webhook_secret.clone(),
        }
    }

    /// Use `search` for extract's `enableWebSearch`. Only the first call has an effect.
    pub fn set_web_search(&self, search: Arc<dyn WebSearch>) {
        self.executor.extract.set_web_search(search);
    }

    pub(crate) fn extract(&self) -> &ExtractEngine {
        &self.executor.extract
    }

    /// Cancel a job of any kind on behalf of its owner. Returns false when it is unknown,
    /// foreign or already finished.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn cancel(&self, id: JobId, principal: &PrincipalId) -> FcResult<bool> {
        self.runner.cancel(id, principal).await.map_err(|e| {
            tracing::error!(error = %e, "cancelling a job");
            FcError::internal("Internal Server Error")
        })
    }

    /// Run jobs and deliver webhooks until `shutdown` fires. Returns once running jobs have
    /// stopped and been handed back to the queue.
    pub async fn run(&self, webhooks: WebhookClient, shutdown: CancellationToken) {
        let dispatcher = WebhookDispatcher::new(
            self.store.clone(),
            self.clock.clone(),
            webhooks,
            &self.webhook_secret,
        );
        tokio::join!(
            self.runner.run(self.executor.clone(), shutdown.clone()),
            dispatcher.run(shutdown),
        );
    }
}

/// The scrape pipeline behind the [`PageScraper`] seam.
#[derive(Debug)]
struct Pages {
    scraper: Scraper,
    past_urls: StoredPastUrls,
    /// The local index: pages of the sites the operator opted in are offered to it.
    index: Arc<dyn PageSink>,
}

#[async_trait::async_trait]
impl PageScraper for Pages {
    async fn scrape_page(&self, page: PageRequest<'_>) -> FcResult<ScrapedPage> {
        let context = ScrapeContext {
            check_robots: page.check_robots,
            host_delay: page.host_delay,
            effects: Some(page.effects.clone()),
            retain: false,
        };
        let doc = self
            .scraper
            .scrape_in(page.request, page.principal, &context, page.cancel)
            .await?;
        // As for a direct scrape: the URL inventory never holds ZDR or sensitive requests.
        let options = &page.request.options;
        if !options.zero_data_retention
            && options.effective_store_in_cache()
            && (200..300).contains(&doc.metadata.status_code)
        {
            self.past_urls
                .record(
                    page.principal,
                    &[MapLink {
                        url: doc.metadata.url.clone(),
                        title: doc.metadata.title.clone(),
                        description: doc.metadata.description.clone(),
                    }],
                )
                .await?;
            if let Some(markdown) = &doc.markdown
                && self.index.wants(&doc.metadata.url)
            {
                let indexed = IndexedPage {
                    url: &doc.metadata.url,
                    title: doc.metadata.title.as_deref(),
                    markdown,
                };
                self.index.offer(page.principal, indexed);
            }
        }
        Ok(ScrapedPage {
            wire: fc_wire::document_to_wire(&doc),
            final_url: Url::parse(&doc.metadata.url).unwrap_or_else(|_| page.request.url.clone()),
            redirects: doc.discovery.redirects,
            status: doc.metadata.status_code,
            links: doc.discovery.links,
            canonical: doc.discovery.canonical,
        })
    }
}

/// Runs a claimed job by its kind.
#[derive(Debug)]
struct Executor {
    engine: CrawlEngine,
    extract: ExtractEngine,
    store: Store,
}

#[async_trait::async_trait]
impl JobExecutor for Executor {
    async fn execute(&self, job: &ClaimedJob, cancel: &CancellationToken) -> FcResult<JobEnd> {
        let body = self.store.job_request(&job.job).map_err(|e| match e {
            StoreError::KeyLost => FcError::new(
                ErrorCode::Gone,
                "the server restarted while this zero-data-retention job was running, so its \
                 data is gone",
            ),
            other => {
                tracing::error!(error = %other, "reading a job request");
                FcError::internal("Internal Server Error")
            }
        })?;
        let end = match job.job.kind {
            JobKind::Crawl => {
                let request = fc_wire::parse_crawl_request(&body)?;
                self.engine.run_crawl(job, &request, cancel).await?
            }
            JobKind::BatchScrape => {
                let request = fc_wire::parse_batch_scrape_request(&body)?;
                self.engine.run_batch(job, &request, cancel).await?
            }
            JobKind::Extract => {
                let request = fc_wire::parse_extract_request(&body)?;
                return self.extract.run(job, &request, cancel).await;
            }
            JobKind::Agent => {
                return Err(FcError::not_implemented(job.job.kind.as_str()));
            }
        };
        Ok(match end {
            RunEnd::Finished => JobEnd::Finished,
            RunEnd::Interrupted => JobEnd::Interrupted,
            RunEnd::LeaseLost => JobEnd::LeaseLost,
        })
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/crawl", post(start_crawl))
        .route("/v2/crawl/active", get(active_crawls))
        .route(
            "/v2/crawl/params-preview",
            post(crate::crawl_prompt::preview),
        )
        .route("/v2/crawl/{id}", get(crawl_status).delete(cancel_crawl))
        .route("/v2/crawl/{id}/errors", get(crawl_errors))
        .route("/v2/batch/scrape", post(start_batch))
        .route(
            "/v2/batch/scrape/{id}",
            get(batch_status).delete(cancel_batch),
        )
        .route("/v2/batch/scrape/{id}/errors", get(batch_errors))
}

/// Options a job can't honor are rejected before it is created.
pub(crate) fn check_job_options(state: &AppState, options: &ScrapeOptions) -> FcResult<()> {
    state.scraper.check_options(options)?;
    if options.zero_data_retention {
        let stores_artifacts = options
            .formats
            .iter()
            .any(|f| matches!(f, Format::Screenshot(_) | Format::Audio | Format::Video))
            || options.actions.iter().any(|a| {
                matches!(
                    a,
                    fc_core::scrape::Action::Screenshot(_)
                        | fc_core::scrape::Action::GeneratePdf { .. }
                )
            });
        if stores_artifacts {
            return Err(FcError::bad_request(
                "screenshots, PDFs and media are stored artifacts and are not available with \
                 zeroDataRetention",
            ));
        }
    }
    Ok(())
}

pub(crate) fn check_webhook(
    state: &AppState,
    hook: Option<&Webhook>,
) -> FcResult<Option<StoredWebhook>> {
    let Some(hook) = hook else { return Ok(None) };
    state.scraper.fetcher().policy().check_url(&hook.url)?;
    fc_policy::egress::check_request_headers(&hook.headers)?;
    for name in hook.headers.keys() {
        if name.eq_ignore_ascii_case("content-type")
            || name.eq_ignore_ascii_case(fc_net::webhook::SIGNATURE_HEADER)
        {
            return Err(FcError::bad_request(format!(
                "webhook header `{name}` is reserved"
            )));
        }
    }
    Ok(Some(StoredWebhook {
        url: hook.url.to_string(),
        headers: hook.headers.clone(),
        metadata: hook.metadata.clone(),
        events: hook.events.clone(),
    }))
}

pub(crate) fn idempotency(
    operation: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> FcResult<Option<Idempotency>> {
    // `x-idempotency-key` is what the SDKs send.
    let Some(value) = headers
        .get("idempotency-key")
        .or_else(|| headers.get("x-idempotency-key"))
    else {
        return Ok(None);
    };
    let key = value
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= MAX_IDEMPOTENCY_KEY)
        .ok_or_else(|| {
            FcError::bad_request(format!(
                "Idempotency-Key must be 1 to {MAX_IDEMPOTENCY_KEY} visible ASCII characters"
            ))
        })?;
    let body_hash = Sha256::digest(body)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
    Ok(Some(Idempotency {
        operation: operation.into(),
        key: key.into(),
        body_hash,
    }))
}

pub(crate) struct Submission {
    pub kind: JobKind,
    pub body: Value,
    pub zdr: bool,
    pub webhook: Option<StoredWebhook>,
    pub idempotency: Option<Idempotency>,
    pub items: Vec<NewWork>,
}

/// Commit the job, announce it and return its ID.
pub(crate) async fn submit(
    state: &AppState,
    principal: &PrincipalId,
    new: Submission,
) -> Result<JobId, ApiError> {
    let now = state.clock.now_utc();
    let job = Job {
        id: JobId::new(),
        principal: principal.clone(),
        kind: new.kind,
        state: JobState::Queued,
        request: new.body,
        total: 0,
        completed: 0,
        attempts: 0,
        created_at: now,
        updated_at: now,
        completed_at: None,
        expires_at: now + Duration::from_secs(state.config.storage.job_retention_hours * 3600),
    };
    let created = state
        .store
        .submit_job(&NewJob {
            job: &job,
            zdr: new.zdr,
            webhook: new.webhook.as_ref(),
            idempotency: new.idempotency.as_ref(),
            items: &new.items,
            limits: JobLimits {
                max_queued: state.config.budgets.max_queued_jobs,
                max_disk_bytes: state.config.budgets.max_disk_bytes,
            },
        })
        .await
        .map_err(|e| internal("creating a job", &e))?;
    let limited = |message: &str| ApiError(FcError::new(ErrorCode::ConcurrencyLimited, message));
    match created {
        Created::New => {
            state.jobs.runner.wake();
            Ok(job.id)
        }
        Created::Existing(id) => Ok(id),
        Created::Conflict => Err(ApiError(FcError::new(
            ErrorCode::Conflict,
            "this Idempotency-Key was already used with a different request body",
        ))),
        Created::QueueFull => Err(limited("the job queue is full; try again later")),
        Created::DiskFull => Err(limited(
            "the server's result storage is full; try again later",
        )),
    }
}

fn job_url(state: &AppState, path: &str, id: JobId) -> String {
    format!(
        "{}{path}/{id}",
        state.config.server.public_base_url.trim_end_matches('/')
    )
}

pub(crate) fn read_body(body: Result<Bytes, BytesRejection>) -> Result<(Value, Bytes), ApiError> {
    let raw = match &body {
        Ok(bytes) => bytes.clone(),
        Err(_) => Bytes::new(),
    };
    Ok((parse_json(body)?, raw))
}

const CRAWL: &str = "/v2/crawl";
const BATCH: &str = "/v2/batch/scrape";

async fn start_crawl(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let (mut body, raw) = read_body(body)?;
    let mut request = fc_wire::parse_crawl_request(&body)?;
    check_job_options(&state, &request.scrape_options)?;
    state
        .scraper
        .fetcher()
        .policy()
        .check_url(&request.url)
        .map_err(FcError::from)?;
    let mut plan = CrawlPlan::new(&request, &state.config)?;
    let webhook = check_webhook(&state, request.webhook.as_ref())?;
    if request.prompt.is_some() {
        // Everything else about the request is valid: now spend a model call on it. The derived
        // options are stored with the job, so a restart crawls the same scope.
        (body, request, plan) = crate::crawl_prompt::apply(&state, body, &request).await?;
    }
    // Committed with the job, so a crawl is never acknowledged without its first work item. A
    // start URL outside the request's own patterns gives an empty crawl, as documented.
    let items = plan
        .start_entry()
        .map(|entry| vec![to_work(&entry)])
        .unwrap_or_default();
    let id = submit(
        &state,
        &principal,
        Submission {
            kind: JobKind::Crawl,
            zdr: request.scrape_options.zero_data_retention,
            webhook,
            idempotency: idempotency("POST /v2/crawl", &headers, &raw)?,
            items,
            body,
        },
    )
    .await?;
    Ok(axum::Json(json!({
        "success": true,
        "id": id.to_string(),
        "url": job_url(&state, CRAWL, id),
    })))
}

async fn start_batch(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let (body, raw) = read_body(body)?;
    let request = fc_wire::parse_batch_scrape_request(&body)?;
    let max = state.config.budgets.max_batch_urls;
    if request.urls.len() > max {
        return Err(ApiError(FcError::bad_request(format!(
            "urls may contain at most {max} URLs"
        ))));
    }
    check_job_options(&state, &request.options)?;
    let webhook = check_webhook(&state, request.webhook.as_ref())?;
    let id = submit(
        &state,
        &principal,
        Submission {
            kind: JobKind::BatchScrape,
            zdr: request.options.zero_data_retention,
            webhook,
            idempotency: idempotency("POST /v2/batch/scrape", &headers, &raw)?,
            items: batch_work(&request.urls),
            body: body.clone(),
        },
    )
    .await?;
    let mut response = json!({
        "success": true,
        "id": id.to_string(),
        "url": job_url(&state, BATCH, id),
    });
    if body.get("ignoreInvalidURLs") != Some(&Value::Bool(false)) {
        response["invalidURLs"] = json!(request.invalid_urls);
    }
    Ok(axum::Json(response))
}

#[derive(Debug, Deserialize)]
struct Cursor {
    #[serde(default)]
    skip: u64,
}

pub(crate) fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn job_name(kind: JobKind) -> &'static str {
    match kind {
        JobKind::BatchScrape => "Batch scrape job",
        JobKind::Extract => "Extract job",
        _ => "Crawl job",
    }
}

pub(crate) async fn find(
    state: &AppState,
    principal: &PrincipalId,
    kind: JobKind,
    id: &str,
) -> Result<JobView, ApiError> {
    let id: JobId = id.parse().map_err(|_| {
        ApiError(FcError::bad_request(
            "Invalid job ID format. Job ID must be a valid UUID.",
        ))
    })?;
    state
        .store
        .job_view(id, principal, kind, state.clock.now_utc())
        .await
        .map_err(|e| internal("loading a job", &e))?
        .ok_or_else(|| ApiError(FcError::not_found(job_name(kind))))
}

async fn status(
    state: &AppState,
    principal: &PrincipalId,
    kind: JobKind,
    path: &str,
    id: &str,
    skip: u64,
) -> Result<axum::Json<Value>, ApiError> {
    // The view is read before the results, so a page is never reported complete while a result
    // it doesn't know about exists.
    let view = find(state, principal, kind, id).await?;
    let now = state.clock.now_utc();
    let gone = || {
        ApiError(
            FcError::new(
                ErrorCode::Gone,
                "these zero-data-retention results are no longer available",
            )
            .with_details(json!({ "reason": "zdr_expired" })),
        )
    };
    let page = match state
        .store
        .read_results(&view, skip, PAGE_ITEMS, PAGE_BYTES, now)
        .await
    {
        Ok(page) if page.gone => return Err(gone()),
        Ok(page) => page,
        Err(StoreError::KeyLost) => return Err(gone()),
        Err(e) => return Err(internal("reading job results", &e)),
    };
    let status = JobStatus::from(view.job.state);
    let ended = view.job.completed_at.unwrap_or(now);
    let mut body = json!({
        "success": true,
        "status": status.as_str(),
        // Documented: completed plus in flight; failed pages are not counted.
        "total": view.completed + view.in_flight,
        "completed": view.completed,
        "creditsUsed": view.completed,
        "expiresAt": rfc3339(view.job.expires_at),
        "createdAt": rfc3339(view.job.created_at),
        "duration": (ended - view.job.created_at).as_seconds_f64().max(0.0),
        "data": page.items,
    });
    if let Some(at) = view.job.completed_at {
        body["completedAt"] = json!(rfc3339(at));
    }
    if page.more || status != JobStatus::Completed {
        body["next"] = json!(format!(
            "{}?skip={}",
            job_url(state, path, view.job.id),
            page.next
        ));
    }
    if let Some(error) = &view.error {
        body["error"] = json!(error);
        body["code"] = json!(view.error_code);
    }
    Ok(axum::Json(body))
}

async fn errors(
    state: &AppState,
    principal: &PrincipalId,
    kind: JobKind,
    id: &str,
) -> Result<axum::Json<Value>, ApiError> {
    let view = find(state, principal, kind, id).await?;
    let all = state
        .store
        .job_errors(&view)
        .await
        .map_err(|e| internal("reading job errors", &e))?;
    let robots = ErrorCode::RobotsBlocked.as_str();
    let (blocked, failed): (Vec<_>, Vec<_>) = all.into_iter().partition(|e| e.code == robots);
    Ok(axum::Json(json!({
        "errors": failed
            .iter()
            .map(|e| json!({
                "id": e.id,
                "timestamp": rfc3339(e.at),
                "url": e.url,
                "code": e.code,
                "error": e.error,
            }))
            .collect::<Vec<_>>(),
        "robotsBlocked": blocked.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
    })))
}

async fn cancel(
    state: &AppState,
    principal: &PrincipalId,
    kind: JobKind,
    id: &str,
) -> Result<axum::Json<Value>, ApiError> {
    let view = find(state, principal, kind, id).await?;
    let cancelled = state
        .jobs
        .runner
        .cancel(view.job.id, principal)
        .await
        .map_err(|e| internal("cancelling a job", &e))?;
    if !cancelled {
        // It may have ended since it was loaded. Cancelling twice is fine; cancelling a
        // finished job is the 409 the SDKs expect.
        let now = find(state, principal, kind, id).await?;
        if now.job.state != JobState::Cancelled {
            return Err(ApiError(FcError::new(
                ErrorCode::Conflict,
                format!("{} is already finished", job_name(kind)),
            )));
        }
    }
    Ok(axum::Json(
        json!({ "success": true, "status": "cancelled" }),
    ))
}

async fn crawl_status(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    Query(cursor): Query<Cursor>,
) -> Result<axum::Json<Value>, ApiError> {
    status(&state, &principal, JobKind::Crawl, CRAWL, &id, cursor.skip).await
}

async fn batch_status(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    Query(cursor): Query<Cursor>,
) -> Result<axum::Json<Value>, ApiError> {
    status(
        &state,
        &principal,
        JobKind::BatchScrape,
        BATCH,
        &id,
        cursor.skip,
    )
    .await
}

async fn crawl_errors(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    errors(&state, &principal, JobKind::Crawl, &id).await
}

async fn batch_errors(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    errors(&state, &principal, JobKind::BatchScrape, &id).await
}

async fn cancel_crawl(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    cancel(&state, &principal, JobKind::Crawl, &id).await
}

async fn cancel_batch(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    cancel(&state, &principal, JobKind::BatchScrape, &id).await
}

async fn active_crawls(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
) -> Result<axum::Json<Value>, ApiError> {
    let jobs = state
        .store
        .active_jobs(&principal, JobKind::Crawl, state.clock.now_utc())
        .await
        .map_err(|e| internal("listing crawls", &e))?;
    let crawls: Vec<Value> = jobs
        .iter()
        .filter_map(|job| {
            // A ZDR job from before a restart can't be described any more.
            let request = state.store.job_request(job).ok()?;
            let mut options = request.as_object().cloned().unwrap_or_default();
            let url = options.remove("url").unwrap_or_default();
            // Destinations and credentials are not crawler options.
            for name in ["webhook", "origin", "integration"] {
                options.remove(name);
            }
            Some(json!({
                "id": job.id.to_string(),
                "teamId": principal.as_str(),
                "url": url,
                "status": JobStatus::from(job.state).as_str(),
                "options": options,
            }))
        })
        .collect();
    // The pinned schema declares `crawls` but lists `data` as required (CONFLICTS C-019).
    Ok(axum::Json(
        json!({ "success": true, "crawls": crawls, "data": crawls }),
    ))
}
