//! Runs crawl and batch-scrape jobs over the durable work items in `fc-store`
//! (`PROMPT.md` §2.15.5).
//!
//! The engine never holds a database transaction across network work: it leases an item,
//! fetches the page, then records the outcome (state, result, discovered URLs, webhook events)
//! in one fenced transaction. Losing the job lease makes every later write fail, so a worker
//! that was cancelled or replaced stops without leaving a trace.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::jobs::{BatchScrapeRequest, CrawlRequest};
use fc_core::scrape::{ScrapeOptions, ScrapeRequest};
use fc_core::{
    ClaimedJob, Clock, EffectMarker, ErrorCode, FcError, FcResult, JobId, JobState, PrincipalId,
};
use fc_net::{RobotsCache, TargetFetcher};
use fc_store::{
    Aliased, Enqueued, Fence, NewWork, Stage, Store, StoreError, WorkItem, WorkState, WorkTx,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::frontier::{
    AliasOutcome, EnqueueOutcome, EntryState, Frontier, FrontierBudget, FrontierCounts,
    FrontierEntry, InMemoryFrontier, NewEntry,
};
use crate::identity::UrlIdentity;
use crate::plan::{CrawlPlan, RobotsGate, seed};
use crate::scope::Source;
use crate::sitemap::{SitemapBudget, SitemapFetcher};
use crate::step::{
    CrawlErrorRecord, FailureDecision, FetchedPage, PageVerdict, apply_page, classify_failure,
    plan_page, robots_blocked,
};

/// How long cancelled page work may take to stop before it is aborted. Together with the
/// runner's own work this keeps cancellation under the documented 2 s bound.
const STOP_GRACE: Duration = Duration::from_millis(1500);

/// A page as the scrape pipeline returned it.
#[derive(Debug, Clone)]
pub struct ScrapedPage {
    /// The document in wire form, as stored and returned to the caller.
    pub wire: Value,
    pub final_url: Url,
    pub redirects: Vec<Url>,
    pub status: u16,
    pub links: Vec<String>,
    pub canonical: Option<String>,
}

/// One page to scrape.
#[derive(Debug)]
pub struct PageRequest<'a> {
    pub request: &'a ScrapeRequest,
    pub principal: &'a PrincipalId,
    /// Whether the scraper must check robots.txt (crawls have checked it already).
    pub check_robots: bool,
    pub host_delay: Duration,
    pub effects: Arc<dyn EffectMarker>,
    pub cancel: &'a CancellationToken,
}

/// The scrape pipeline, as jobs use it.
#[async_trait::async_trait]
pub trait PageScraper: Send + Sync + std::fmt::Debug {
    /// Scrape one page.
    async fn scrape_page(&self, page: PageRequest<'_>) -> FcResult<ScrapedPage>;
}

/// Engine limits.
#[derive(Debug, Clone)]
pub struct RunSettings {
    /// Attempts per page.
    pub max_attempts: u32,
    /// Base of the exponential retry backoff.
    pub backoff: Duration,
    /// Upper bound of one retry delay.
    pub max_backoff: Duration,
    /// Pages one job fetches at once when the request doesn't say.
    pub concurrency: usize,
    /// Largest stored result.
    pub max_result_bytes: usize,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            concurrency: 8,
            // The documented page size is 10 MB, so one item plus the envelope must fit.
            max_result_bytes: 10 * 1024 * 1024 - 64 * 1024,
        }
    }
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// The job reached a terminal state, which is committed.
    Finished,
    /// The cancellation token fired first. The job state is unchanged.
    Interrupted,
    /// Another worker took the job over, or its owner cancelled it.
    LeaseLost,
}

/// Runs crawl and batch jobs.
#[derive(Debug, Clone)]
pub struct CrawlEngine {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    store: Store,
    clock: Arc<dyn Clock>,
    config: Arc<Config>,
    pages: Arc<dyn PageScraper>,
    fetcher: TargetFetcher,
    robots: RobotsCache,
    settings: RunSettings,
}

fn store_error(e: &StoreError) -> FcError {
    tracing::error!(error = %e, "job storage failed");
    FcError::internal("Internal Server Error")
}

/// Either the lease is gone (stop quietly) or something failed.
enum Stop {
    LeaseLost,
    Failed(FcError),
}

impl From<StoreError> for Stop {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::LeaseLost => Stop::LeaseLost,
            other => Stop::Failed(store_error(&other)),
        }
    }
}

impl From<FcError> for Stop {
    fn from(e: FcError) -> Self {
        Stop::Failed(e)
    }
}

/// The durable [`Frontier`]: one fenced transaction. It is only used inside one transaction, so
/// every call made for a page commits together.
struct TxFrontier<'a> {
    tx: &'a mut WorkTx,
    budget: FrontierBudget,
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Start => "start",
        Source::Sitemap => "sitemap",
        Source::Link => "link",
        Source::Redirect => "redirect",
    }
}

fn source_of(name: &str) -> Source {
    match name {
        "start" => Source::Start,
        "sitemap" => Source::Sitemap,
        "redirect" => Source::Redirect,
        _ => Source::Link,
    }
}

/// A frontier entry as a storable work item.
#[must_use]
pub fn to_work(entry: &NewEntry) -> NewWork {
    NewWork {
        dedup_key: entry.identity.dedup_key.clone(),
        requested_url: entry.identity.requested_url.to_string(),
        fetch_url: entry.identity.fetch_url.to_string(),
        depth: entry.depth,
        source: source_name(entry.source).into(),
        external: entry.external,
        discovered_from: entry.discovered_from.clone(),
    }
}

/// Work items for a batch. Every URL is scraped, including repeats.
#[must_use]
pub fn batch_work(urls: &[Url]) -> Vec<NewWork> {
    urls.iter()
        .enumerate()
        .map(|(index, url)| NewWork {
            dedup_key: format!("{index} {url}"),
            requested_url: url.to_string(),
            fetch_url: url.to_string(),
            depth: 0,
            source: "start".into(),
            external: false,
            discovered_from: None,
        })
        .collect()
}

fn to_entry(item: WorkItem) -> FcResult<FrontierEntry> {
    let parse = |raw: &str| {
        Url::parse(raw).map_err(|e| FcError::internal(format!("stored work item URL: {e}")))
    };
    Ok(FrontierEntry {
        seq: item.seq,
        identity: UrlIdentity {
            requested_url: parse(&item.work.requested_url)?,
            fetch_url: parse(&item.work.fetch_url)?,
            dedup_key: item.work.dedup_key,
        },
        depth: item.work.depth,
        source: source_of(&item.work.source),
        external: item.work.external,
        discovered_from: item.work.discovered_from,
        state: EntryState::Leased,
        attempts: item.attempts,
    })
}

#[async_trait::async_trait]
impl Frontier for TxFrontier<'_> {
    async fn enqueue_if_new(&mut self, entry: NewEntry) -> FcResult<EnqueueOutcome> {
        let added = self
            .tx
            .enqueue(&to_work(&entry), self.budget.limit, self.budget.max_urls)
            .await
            .map_err(|e| store_error(&e))?;
        Ok(match added {
            Enqueued::Added(seq) => EnqueueOutcome::Added { seq },
            Enqueued::Duplicate => EnqueueOutcome::Duplicate,
            Enqueued::LimitReached => EnqueueOutcome::LimitReached,
            Enqueued::Full => EnqueueOutcome::FrontierFull,
        })
    }

    async fn record_alias(&mut self, dedup_key: &str, owner_key: &str) -> FcResult<AliasOutcome> {
        let recorded = self
            .tx
            .alias(dedup_key, owner_key, self.budget.max_urls)
            .await
            .map_err(|e| store_error(&e))?;
        Ok(match recorded {
            Aliased::Recorded => AliasOutcome::Recorded,
            Aliased::Existing => AliasOutcome::Existing,
            Aliased::KnownElsewhere => AliasOutcome::KnownElsewhere,
            Aliased::Full => AliasOutcome::FrontierFull,
        })
    }

    async fn lease(&mut self) -> FcResult<Option<FrontierEntry>> {
        Err(FcError::internal("leases are taken by the job runner"))
    }

    async fn complete(&mut self, dedup_key: &str) -> FcResult<()> {
        self.tx
            .settle(dedup_key, WorkState::Done, None)
            .await
            .map_err(|e| store_error(&e))
    }

    async fn fail(&mut self, dedup_key: &str) -> FcResult<()> {
        self.tx
            .settle(dedup_key, WorkState::Failed, None)
            .await
            .map_err(|e| store_error(&e))
    }

    async fn release(&mut self, dedup_key: &str) -> FcResult<()> {
        self.tx
            .settle(dedup_key, WorkState::Pending, None)
            .await
            .map_err(|e| store_error(&e))
    }

    async fn requeue_leased(&mut self) -> FcResult<usize> {
        Err(FcError::internal("recovery is done by the job runner"))
    }

    async fn counts(&self) -> FcResult<FrontierCounts> {
        Err(FcError::internal("counts are read by the job runner"))
    }
}

/// Records the side-effect marker of one work item.
#[derive(Debug)]
pub struct DurableMarker {
    pub store: Store,
    pub fence: Fence,
    pub seq: u64,
}

#[async_trait::async_trait]
impl EffectMarker for DurableMarker {
    async fn mark(&self) -> FcResult<()> {
        self.store
            .mark_effects(&self.fence, self.seq)
            .await
            .map_err(|e| match e {
                StoreError::LeaseLost => {
                    FcError::new(ErrorCode::Conflict, "the job is no longer running")
                }
                other => store_error(&other),
            })
    }
}

/// Shrink `doc` below `cap` by dropping its largest fields, naming them in `warning`
/// (§2.15.5: oversized items are reduced before they enter the result sequence).
pub fn cap_document(doc: &mut Value, cap: usize) {
    let size = |v: &Value| serde_json::to_string(v).map_or(0, |s| s.len());
    let mut dropped: Vec<String> = Vec::new();
    while size(doc) > cap {
        let Some(object) = doc.as_object_mut() else {
            return;
        };
        let largest = object
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "metadata" | "warning"))
            .map(|(name, value)| (size(value), name.clone()))
            .max();
        let Some((_, name)) = largest else { return };
        object.remove(&name);
        dropped.push(name);
        let note = format!(
            "This page exceeds the result size limit, so these fields were omitted: {}",
            dropped.join(", ")
        );
        object.insert("warning".into(), json!(note));
    }
}

/// Retry delay with exponential backoff and full jitter.
fn backoff(settings: &RunSettings, attempts: u32) -> Duration {
    let ceiling = settings
        .backoff
        .saturating_mul(2u32.saturating_pow(attempts.saturating_sub(1).min(16)))
        .min(settings.max_backoff);
    ceiling.mul_f64(rand::random::<f64>())
}

/// What a job scrapes.
#[derive(Debug)]
enum Kind {
    Crawl {
        /// Replaced once, when the start URL redirects.
        plan: Mutex<Arc<CrawlPlan>>,
        gate: RobotsGate,
    },
    Batch,
}

/// One running job.
#[derive(Debug)]
struct Run {
    inner: Arc<Inner>,
    fence: Fence,
    principal: PrincipalId,
    job_id: JobId,
    options: ScrapeOptions,
    kind: Kind,
}

impl CrawlEngine {
    /// Build an engine.
    #[must_use]
    pub fn new(
        store: Store,
        clock: Arc<dyn Clock>,
        config: Arc<Config>,
        pages: Arc<dyn PageScraper>,
        fetcher: TargetFetcher,
        robots: RobotsCache,
        settings: RunSettings,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                clock,
                config,
                pages,
                fetcher,
                robots,
                settings,
            }),
        }
    }

    /// Run (or resume) a crawl job.
    ///
    /// # Errors
    /// Failures of the job as a whole; the caller records them. Page failures are recorded as
    /// job errors instead.
    pub async fn run_crawl(
        &self,
        claimed: &ClaimedJob,
        request: &CrawlRequest,
        cancel: &CancellationToken,
    ) -> FcResult<RunEnd> {
        let plan = CrawlPlan::new(request, &self.inner.config)?;
        let gate = RobotsGate::new(
            self.inner.robots.clone(),
            &plan.robots,
            self.inner.fetcher.user_agent(),
        );
        let pacing = plan.pacing;
        let run = self.run_of(
            claimed,
            request.scrape_options.clone(),
            Kind::Crawl {
                plan: Mutex::new(Arc::new(plan)),
                gate,
            },
        );
        let concurrency = pacing.concurrency(self.inner.settings.concurrency);
        finish(run.drive(concurrency, pacing.delay, cancel).await)
    }

    /// Run (or resume) a batch-scrape job.
    ///
    /// # Errors
    /// As [`CrawlEngine::run_crawl`].
    pub async fn run_batch(
        &self,
        claimed: &ClaimedJob,
        request: &BatchScrapeRequest,
        cancel: &CancellationToken,
    ) -> FcResult<RunEnd> {
        let ceiling = self.inner.settings.concurrency;
        let concurrency = request.max_concurrency.unwrap_or(ceiling).clamp(1, ceiling);
        let run = self.run_of(claimed, request.options.clone(), Kind::Batch);
        finish(run.drive(concurrency, Duration::ZERO, cancel).await)
    }

    fn run_of(&self, claimed: &ClaimedJob, options: ScrapeOptions, kind: Kind) -> Arc<Run> {
        Arc::new(Run {
            inner: self.inner.clone(),
            fence: Fence::from(claimed.lease()),
            principal: claimed.job.principal.clone(),
            job_id: claimed.job.id,
            options,
            kind,
        })
    }
}

fn finish(result: Result<RunEnd, Stop>) -> FcResult<RunEnd> {
    match result {
        Ok(end) => Ok(end),
        Err(Stop::LeaseLost) => Ok(RunEnd::LeaseLost),
        Err(Stop::Failed(e)) => Err(e),
    }
}

impl Run {
    fn now(&self) -> OffsetDateTime {
        self.inner.clock.now_utc()
    }

    async fn tx(&self) -> Result<WorkTx, StoreError> {
        self.inner.store.work_tx(&self.fence).await
    }

    fn retention(&self) -> Duration {
        Duration::from_secs(
            self.inner
                .config
                .storage
                .job_retention_hours
                .saturating_mul(3600),
        )
    }

    fn plan(&self) -> Option<Arc<CrawlPlan>> {
        match &self.kind {
            Kind::Crawl { plan, .. } => {
                Some(plan.lock().unwrap_or_else(PoisonError::into_inner).clone())
            }
            Kind::Batch => None,
        }
    }

    fn rebase(&self, start: &Url) {
        if let Kind::Crawl { plan, .. } = &self.kind {
            let mut plan = plan.lock().unwrap_or_else(PoisonError::into_inner);
            *plan = Arc::new(plan.rebased(start));
        }
    }

    async fn drive(
        self: Arc<Self>,
        concurrency: usize,
        delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<RunEnd, Stop> {
        if !self.prepare(cancel).await? {
            return Ok(RunEnd::Interrupted);
        }
        let mut tasks: JoinSet<Result<bool, Stop>> = JoinSet::new();
        let stop = cancel.child_token();
        let outcome = self
            .clone()
            .pump(&mut tasks, concurrency, delay, &stop)
            .await;
        // Whatever happened, no page work survives this function.
        // Tasks get a moment to stop on their own (a browser page has to be closed).
        stop.cancel();
        let _ = tokio::time::timeout(STOP_GRACE, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        tasks.shutdown().await;
        outcome
    }

    /// Emit `started`, recover items a dead worker left leased, and seed a new crawl.
    /// Returns false when cancelled.
    async fn prepare(&self, cancel: &CancellationToken) -> Result<bool, Stop> {
        let now = self.now();
        let mut tx = self.tx().await?;
        let (stage, rebase) = tx.progress().await?;
        if stage < Stage::Started {
            tx.set_stage(Stage::Started).await?;
            tx.emit("started", true, json!([]), None, now).await?;
        }
        for lost in tx.recover_leased().await? {
            let error = "The browser actions may have run before the server stopped; \
                         they were not repeated";
            self.record_failure(
                &mut tx,
                &CrawlErrorRecord {
                    url: lost.work.fetch_url,
                    code: ErrorCode::ActionOutcomeUnknown.as_str().into(),
                    error: error.into(),
                },
            )
            .await?;
        }
        tx.commit().await?;
        if let Some(url) = rebase.as_deref().and_then(|raw| Url::parse(raw).ok()) {
            self.rebase(&url);
        }
        if let (Kind::Crawl { gate, .. }, Some(plan), true) =
            (&self.kind, self.plan(), stage < Stage::Seeded)
        {
            // Discover into memory first: sitemap fetches must not hold a transaction.
            let mut found = InMemoryFrontier::new(plan.budget);
            let sitemaps = SitemapFetcher::new(
                self.inner.fetcher.clone(),
                SitemapBudget::from_config(&self.inner.config),
            );
            let seeded = tokio::select! {
                () = cancel.cancelled() => return Ok(false),
                seeded = seed(&plan, gate, &sitemaps, &mut found, cancel) => seeded?,
            };
            let mut tx = self.tx().await?;
            for entry in seeded.enqueued {
                tx.enqueue(&to_work(&entry), plan.budget.limit, plan.budget.max_urls)
                    .await?;
            }
            tx.set_stage(Stage::Seeded).await?;
            tx.commit().await?;
        }
        Ok(true)
    }

    async fn pump(
        self: Arc<Self>,
        tasks: &mut JoinSet<Result<bool, Stop>>,
        concurrency: usize,
        delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<RunEnd, Stop> {
        loop {
            if cancel.is_cancelled() {
                return Ok(RunEnd::Interrupted);
            }
            let mut next_due = None;
            // Until a crawl's start page settles, `lease_next` offers nothing else.
            while tasks.len() < concurrency {
                let mut tx = self.tx().await?;
                let Some(item) = tx.lease_next(self.now()).await? else {
                    next_due = tx.next_due().await?;
                    break;
                };
                tx.commit().await?;
                let entry = to_entry(item)?;
                let (run, cancel) = (self.clone(), cancel.clone());
                tasks.spawn(async move { run.page(entry, delay, &cancel).await });
            }
            if tasks.is_empty() {
                let Some(due) = next_due else {
                    return self.complete().await;
                };
                let wait = Duration::try_from(due - self.now()).unwrap_or_default();
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = self.inner.clock.sleep(wait.max(Duration::from_millis(5))) => {}
                }
                continue;
            }
            let wait = next_due
                .and_then(|due| Duration::try_from(due - self.now()).ok())
                .map(|wait| wait.max(Duration::from_millis(5)));
            tokio::select! {
                () = cancel.cancelled() => return Ok(RunEnd::Interrupted),
                () = async {
                    match wait {
                        Some(wait) => self.inner.clock.sleep(wait).await,
                        None => std::future::pending().await,
                    }
                } => {}
                joined = tasks.join_next() => match joined {
                    Some(Ok(Ok(true))) | None => {}
                    // The job hit its byte budget and is already finished.
                    Some(Ok(Ok(false))) => return Ok(RunEnd::Finished),
                    Some(Ok(Err(stop))) => return Err(stop),
                    Some(Err(e)) => {
                        tracing::error!(error = %e, "a page task panicked");
                        return Err(Stop::Failed(FcError::internal("Internal Server Error")));
                    }
                },
            }
        }
    }

    async fn complete(&self) -> Result<RunEnd, Stop> {
        let now = self.now();
        let mut tx = self.tx().await?;
        tx.finish(JobState::Succeeded, None, now, self.retention())
            .await?;
        tx.emit("completed", true, json!([]), None, now).await?;
        tx.commit().await?;
        Ok(RunEnd::Finished)
    }

    /// Process one leased item. Returns false when the job is finished early.
    async fn page(
        &self,
        entry: FrontierEntry,
        delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<bool, Stop> {
        let url = entry.identity.fetch_url.clone();
        let mut host_delay = delay;
        if let Kind::Crawl { gate, .. } = &self.kind {
            let check = tokio::select! {
                () = cancel.cancelled() => return Ok(true),
                check = gate.check(&url) => check,
            };
            if !check.allowed {
                self.fail(&entry, robots_blocked(&entry)).await?;
                return Ok(true);
            }
            host_delay = host_delay.max(check.crawl_delay.unwrap_or_default());
        }
        let request = ScrapeRequest {
            url,
            options: self.options.clone(),
        };
        let scraped = self
            .inner
            .pages
            .scrape_page(PageRequest {
                request: &request,
                principal: &self.principal,
                check_robots: matches!(self.kind, Kind::Batch)
                    && self.inner.config.fetch.respect_robots_default,
                host_delay,
                effects: Arc::new(DurableMarker {
                    store: self.inner.store.clone(),
                    fence: self.fence.clone(),
                    seq: entry.seq,
                }),
                cancel,
            })
            .await;
        if cancel.is_cancelled() {
            // The item stays leased; a later claim of the job recovers it.
            return Ok(true);
        }
        match scraped {
            Ok(page) => self.accept(&entry, page).await,
            Err(error) => {
                self.page_error(&entry, &error).await?;
                Ok(true)
            }
        }
    }

    async fn page_error(&self, entry: &FrontierEntry, error: &FcError) -> Result<(), Stop> {
        let mut decision = classify_failure(entry, error, self.inner.settings.max_attempts);
        let retryable = classify_failure(entry, error, u32::MAX).retry;
        if retryable
            && self
                .inner
                .store
                .effects_started(self.job_id, entry.seq)
                .await?
        {
            decision.retry = false;
            decision.record.code = ErrorCode::ActionOutcomeUnknown.as_str().into();
            decision.record.error = format!(
                "The browser actions may have run, so the page was not retried ({})",
                error.message
            );
        }
        self.fail(entry, decision).await
    }

    async fn fail(&self, entry: &FrontierEntry, decision: FailureDecision) -> Result<(), Stop> {
        let mut tx = self.tx().await?;
        let key = &entry.identity.dedup_key;
        if decision.retry {
            let at = self.now() + backoff(&self.inner.settings, entry.attempts);
            tx.settle(key, WorkState::Pending, Some(at)).await?;
        } else {
            tx.settle(key, WorkState::Failed, None).await?;
            self.record_failure(&mut tx, &decision.record).await?;
        }
        Ok(tx.commit().await?)
    }

    async fn record_failure(
        &self,
        tx: &mut WorkTx,
        record: &CrawlErrorRecord,
    ) -> Result<(), StoreError> {
        let now = self.now();
        tx.put_error(&record.url, &record.code, &record.error, now)
            .await?;
        tx.emit("page", false, json!([]), Some(&record.error), now)
            .await
    }

    async fn accept(&self, entry: &FrontierEntry, page: ScrapedPage) -> Result<bool, Stop> {
        let now = self.now();
        let mut tx = self.tx().await?;
        let mut rebase = None;
        let mut accepted = true;
        if let Some(plan) = self.plan() {
            let step = plan_page(
                &plan,
                &FetchedPage {
                    entry,
                    final_url: &page.final_url,
                    redirects: &page.redirects,
                    status: page.status,
                    links: &page.links,
                    canonical: page.canonical.as_deref(),
                },
            );
            let outcome = apply_page(
                &mut TxFrontier {
                    tx: &mut tx,
                    budget: plan.budget,
                },
                entry,
                step,
            )
            .await?;
            accepted = matches!(outcome.verdict, PageVerdict::Accepted { .. });
            for error in &outcome.errors {
                tx.put_error(&error.url, &error.code, &error.error, now)
                    .await?;
            }
            if let Some(url) = &outcome.rebase {
                tx.set_rebase(url.as_str()).await?;
            }
            rebase = outcome.rebase;
        } else {
            tx.settle(&entry.identity.dedup_key, WorkState::Done, None)
                .await?;
        }
        let mut within_budget = true;
        if accepted {
            let mut wire = page.wire;
            cap_document(&mut wire, self.inner.settings.max_result_bytes);
            tx.put_result(
                entry.seq,
                entry.identity.fetch_url.as_str(),
                &wire,
                now,
                Duration::from_secs(self.inner.config.storage.zdr_result_ttl_secs),
            )
            .await?;
            tx.emit("page", true, json!([wire]), None, now).await?;
            let limit = self.inner.config.budgets.max_job_bytes;
            if tx.bytes().await? > limit {
                within_budget = false;
                let message = format!("the job exceeded its result budget of {limit} bytes");
                tx.finish(
                    JobState::Failed,
                    Some(("JOB_BYTES_EXCEEDED", &message)),
                    now,
                    self.retention(),
                )
                .await?;
                tx.emit("failed", false, json!([]), Some(&message), now)
                    .await?;
            }
        }
        tx.commit().await?;
        if let Some(url) = rebase {
            self.rebase(&url);
        }
        Ok(within_budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_documents_lose_their_largest_fields_and_say_so() {
        let mut doc = json!({
            "markdown": "m".repeat(100),
            "rawHtml": "h".repeat(5000),
            "links": ["l"],
            "metadata": {"title": "t".repeat(200)},
        });
        cap_document(&mut doc, 1000);
        assert!(doc.get("rawHtml").is_none());
        assert_eq!(doc["markdown"], "m".repeat(100));
        assert!(doc["warning"].as_str().unwrap().contains("rawHtml"));
        assert_eq!(doc["metadata"]["title"], "t".repeat(200));
        // A document within the cap is untouched.
        let before = doc.clone();
        cap_document(&mut doc, 1000);
        assert_eq!(doc, before);
    }

    #[test]
    fn backoff_grows_and_is_bounded() {
        let settings = RunSettings::default();
        for attempts in 0..40 {
            assert!(backoff(&settings, attempts) <= settings.max_backoff);
        }
        assert!(backoff(&settings, 1) <= settings.backoff);
    }

    #[test]
    fn batches_keep_repeated_urls() {
        let url = Url::parse("https://a.example/").unwrap();
        let items = batch_work(&[url.clone(), url]);
        assert_ne!(items[0].dedup_key, items[1].dedup_key);
        assert_eq!(items[0].fetch_url, items[1].fetch_url);
    }
}
