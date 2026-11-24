//! The job engine over the real store with a scripted scraper: retries, replay safety, the
//! byte budget and rebasing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::jobs::BatchScrapeRequest;
use fc_core::scrape::ScrapeOptions;
use fc_core::{
    ErrorCode, FcError, FcResult, Job, JobId, JobKind, JobState, PrincipalId, SystemClock,
};
use fc_crawl::runner::batch_work;
use fc_crawl::{CrawlEngine, PageRequest, PageScraper, RunEnd, RunSettings, ScrapedPage};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_store::{JobError, JobLimits, JobView, NewJob, Store};
use fc_testkit::test_config;
use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use url::Url;

/// What the scripted scraper does for a path.
#[derive(Debug, Clone, Copy)]
enum Script {
    Ok,
    /// Fail with this code every time, before any side effect.
    Fail(ErrorCode),
    /// Fail with this code the first `n` times, then succeed.
    FailFirst(u32, ErrorCode),
    /// Submit a form (side effect), then fail with this code.
    SubmitThenFail(ErrorCode),
    /// Submit a form, then hang until cancelled.
    SubmitThenHang,
}

#[derive(Debug, Default)]
struct Scripted {
    scripts: HashMap<String, Script>,
    calls: Mutex<HashMap<String, u32>>,
    submissions: AtomicU32,
}

#[async_trait::async_trait]
impl PageScraper for Scripted {
    async fn scrape_page(&self, page: PageRequest<'_>) -> FcResult<ScrapedPage> {
        let path = page.request.url.path().to_string();
        let call = {
            let mut calls = self.calls.lock().unwrap();
            let n = calls.entry(path.clone()).or_default();
            *n += 1;
            *n
        };
        let fail = |code| Err(FcError::new(code, "scripted failure"));
        match self.scripts.get(&path).copied().unwrap_or(Script::Ok) {
            Script::Ok => {}
            Script::Fail(code) => return fail(code),
            Script::FailFirst(n, code) if call <= n => return fail(code),
            Script::FailFirst(..) => {}
            Script::SubmitThenFail(code) => {
                page.effects.mark().await?;
                self.submissions.fetch_add(1, Ordering::SeqCst);
                return fail(code);
            }
            Script::SubmitThenHang => {
                page.effects.mark().await?;
                self.submissions.fetch_add(1, Ordering::SeqCst);
                page.cancel.cancelled().await;
                return fail(ErrorCode::Conflict);
            }
        }
        Ok(ScrapedPage {
            wire: json!({"markdown": "x".repeat(100), "metadata": {"url": page.request.url}}),
            final_url: page.request.url.clone(),
            redirects: vec![],
            status: 200,
            links: vec![],
            canonical: None,
        })
    }
}

struct Bench {
    store: Store,
    scraper: Arc<Scripted>,
    engine: CrawlEngine,
    job: JobId,
    request: BatchScrapeRequest,
}

impl Bench {
    async fn new(scripts: &[(&str, Script)], configure: impl FnOnce(&mut Config)) -> Self {
        let mut config = test_config(&[]);
        configure(&mut config);
        let store = Store::in_memory().await.unwrap();
        let scraper = Arc::new(Scripted {
            scripts: scripts
                .iter()
                .map(|(p, s)| ((*p).to_string(), *s))
                .collect(),
            ..Scripted::default()
        });
        let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let engine = CrawlEngine::new(
            store.clone(),
            Arc::new(SystemClock),
            Arc::new(config),
            scraper.clone(),
            fetcher,
            robots,
            RunSettings {
                backoff: Duration::from_millis(2),
                ..RunSettings::default()
            },
        );
        let urls: Vec<Url> = scripts
            .iter()
            .map(|(p, _)| Url::parse(&format!("https://site.test{p}")).unwrap())
            .collect();
        let now = OffsetDateTime::now_utc();
        let job = Job {
            id: JobId::new(),
            principal: PrincipalId::local(),
            kind: JobKind::BatchScrape,
            state: JobState::Queued,
            request: json!({}),
            total: 0,
            completed: 0,
            attempts: 0,
            created_at: now,
            updated_at: now,
            completed_at: None,
            expires_at: now + Duration::from_secs(3600),
        };
        store
            .submit_job(&NewJob {
                job: &job,
                zdr: false,
                webhook: None,
                idempotency: None,
                items: &batch_work(&urls),
                limits: JobLimits {
                    max_queued: 10,
                    max_disk_bytes: 1 << 30,
                },
            })
            .await
            .unwrap();
        Self {
            store,
            scraper,
            engine,
            job: job.id,
            request: BatchScrapeRequest {
                urls,
                invalid_urls: vec![],
                max_concurrency: None,
                webhook: None,
                options: ScrapeOptions::default(),
            },
        }
    }

    /// Claim and run the job. `lease_secs` of 0 makes it reclaimable at once.
    async fn run(&self, lease_secs: u64, cancel: &CancellationToken) -> FcResult<RunEnd> {
        let claimed = self
            .store
            .claim_job_limited("w", OffsetDateTime::now_utc(), lease_secs, 10, 10, &[])
            .await
            .unwrap()
            .expect("claimable");
        self.engine.run_batch(&claimed, &self.request, cancel).await
    }

    async fn view(&self) -> JobView {
        self.store
            .job_view(
                self.job,
                &PrincipalId::local(),
                JobKind::BatchScrape,
                OffsetDateTime::now_utc(),
            )
            .await
            .unwrap()
            .unwrap()
    }

    async fn errors(&self) -> Vec<JobError> {
        self.store.job_errors(&self.view().await).await.unwrap()
    }

    fn calls(&self, path: &str) -> u32 {
        self.scraper
            .calls
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

#[tokio::test]
async fn retryable_failures_are_retried_within_a_bound_and_others_are_not() {
    let bench = Bench::new(
        &[
            ("/ok", Script::Ok),
            ("/flaky", Script::FailFirst(2, ErrorCode::RequestTimeout)),
            ("/down", Script::Fail(ErrorCode::BadGateway)),
            ("/blocked", Script::Fail(ErrorCode::UrlBlocked)),
        ],
        |_| {},
    )
    .await;
    let end = bench.run(60, &CancellationToken::new()).await.unwrap();
    assert_eq!(end, RunEnd::Finished);
    assert_eq!(bench.calls("/ok"), 1);
    assert_eq!(bench.calls("/flaky"), 3);
    assert_eq!(bench.calls("/down"), 3);
    assert_eq!(bench.calls("/blocked"), 1);
    let view = bench.view().await;
    assert_eq!(view.job.state, JobState::Succeeded);
    assert_eq!(view.completed, 2);
    let mut codes: Vec<_> = bench.errors().await.into_iter().map(|e| e.code).collect();
    codes.sort();
    assert_eq!(codes, ["BAD_GATEWAY", "URL_BLOCKED"]);
}

#[tokio::test]
async fn a_submission_whose_outcome_is_unknown_is_never_retried() {
    let bench = Bench::new(
        &[("/form", Script::SubmitThenFail(ErrorCode::RequestTimeout))],
        |_| {},
    )
    .await;
    bench.run(60, &CancellationToken::new()).await.unwrap();
    assert_eq!(bench.scraper.submissions.load(Ordering::SeqCst), 1);
    let errors = bench.errors().await;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "ACTION_OUTCOME_UNKNOWN");
    assert!(errors[0].error.contains("may have run"));
}

#[tokio::test]
async fn a_definite_failure_after_actions_keeps_its_own_code() {
    let bench = Bench::new(
        &[("/form", Script::SubmitThenFail(ErrorCode::BadRequest))],
        |_| {},
    )
    .await;
    bench.run(60, &CancellationToken::new()).await.unwrap();
    assert_eq!(bench.errors().await[0].code, "BAD_REQUEST");
}

#[tokio::test]
async fn a_submission_interrupted_by_a_dead_worker_is_not_replayed() {
    let bench = Bench::new(
        &[("/form", Script::SubmitThenHang), ("/plain", Script::Ok)],
        |_| {},
    )
    .await;
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    let scraper = bench.scraper.clone();
    tokio::spawn(async move {
        while scraper.submissions.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        stopper.cancel();
    });
    // The worker stops mid-action without recording anything, as a crash would.
    assert_eq!(bench.run(0, &cancel).await.unwrap(), RunEnd::Interrupted);
    let never = CancellationToken::new();
    let end = tokio::time::timeout(Duration::from_secs(10), bench.run(60, &never))
        .await
        .expect("the hanging submission was replayed")
        .unwrap();
    assert_eq!(end, RunEnd::Finished);
    assert_eq!(bench.scraper.submissions.load(Ordering::SeqCst), 1);
    let errors = bench.errors().await;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "ACTION_OUTCOME_UNKNOWN");
    assert_eq!(bench.view().await.completed, 1);
}

#[tokio::test]
async fn a_replaced_worker_stops_without_writing() {
    let bench = Bench::new(&[("/form", Script::SubmitThenHang)], |_| {}).await;
    let claimed = bench
        .store
        .claim_job_limited("old", OffsetDateTime::now_utc(), 0, 10, 10, &[])
        .await
        .unwrap()
        .unwrap();
    bench
        .store
        .claim_job_limited("new", OffsetDateTime::now_utc(), 60, 10, 10, &[])
        .await
        .unwrap()
        .unwrap();
    let end = bench
        .engine
        .run_batch(&claimed, &bench.request, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::LeaseLost);
    assert_eq!(bench.scraper.submissions.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_job_over_its_byte_budget_fails_and_keeps_what_it_has() {
    let bench = Bench::new(
        &[("/a", Script::Ok), ("/b", Script::Ok), ("/c", Script::Ok)],
        |config| config.budgets.max_job_bytes = 200,
    )
    .await;
    let mut bench = bench;
    bench.request.max_concurrency = Some(1);
    let end = bench.run(60, &CancellationToken::new()).await.unwrap();
    assert_eq!(end, RunEnd::Finished);
    let view = bench.view().await;
    assert_eq!(view.job.state, JobState::Failed);
    assert_eq!(view.error_code.as_deref(), Some("JOB_BYTES_EXCEEDED"));
    assert_eq!((view.completed, view.in_flight), (2, 0));
}
