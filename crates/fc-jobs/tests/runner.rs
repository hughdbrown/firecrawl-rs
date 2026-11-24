//! The job runner over the real store, with a wall clock that can jump.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use fc_core::{ClaimedJob, Clock, FcResult, Job, JobId, JobKind, JobState, PrincipalId};
use fc_jobs::{JobEnd, JobExecutor, JobRunner, RunnerSettings};
use fc_store::{JobLimits, NewJob, Store};
use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

const LEASE_SECS: u64 = 300;

/// The wall clock moves while the machine sleeps; timers don't.
#[derive(Debug, Default)]
struct SleepyClock(AtomicI64);

#[async_trait::async_trait]
impl Clock for SleepyClock {
    fn now_utc(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc() + time::Duration::seconds(self.0.load(Ordering::SeqCst))
    }
    fn instant(&self) -> tokio::time::Instant {
        tokio::time::Instant::now()
    }
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Runs until cancelled; the first `panics` runs panic instead.
#[derive(Debug, Default)]
struct Executor {
    panics: usize,
    starts: AtomicUsize,
}

#[async_trait::async_trait]
impl JobExecutor for Executor {
    async fn execute(&self, _: &ClaimedJob, cancel: &CancellationToken) -> FcResult<JobEnd> {
        let run = self.starts.fetch_add(1, Ordering::SeqCst);
        assert!(run >= self.panics, "scripted panic");
        cancel.cancelled().await;
        Ok(JobEnd::Interrupted)
    }
}

struct Bench {
    store: Store,
    clock: Arc<SleepyClock>,
    executor: Arc<Executor>,
    runner: JobRunner,
    job: JobId,
    shutdown: CancellationToken,
}

impl Bench {
    async fn start(panics: usize) -> Self {
        let store = Store::in_memory().await.unwrap();
        let clock = Arc::new(SleepyClock::default());
        let runner = JobRunner::new(
            store.clone(),
            clock.clone(),
            RunnerSettings {
                max_active: 4,
                max_active_per_principal: 4,
                lease_secs: LEASE_SECS,
                max_attempts: 3,
                deadline: Duration::from_secs(3600),
                retention: Duration::from_secs(86_400),
                shutdown_grace: Duration::from_secs(1),
                poll: Duration::from_millis(5),
            },
        );
        let now = clock.now_utc();
        let job = Job {
            id: JobId::new(),
            principal: PrincipalId::local(),
            kind: JobKind::Crawl,
            state: JobState::Queued,
            request: json!({}),
            total: 0,
            completed: 0,
            attempts: 0,
            created_at: now,
            updated_at: now,
            completed_at: None,
            expires_at: now + Duration::from_secs(86_400),
        };
        let new = NewJob {
            job: &job,
            zdr: false,
            webhook: None,
            idempotency: None,
            items: &[],
            limits: JobLimits {
                max_queued: 10,
                max_disk_bytes: 1 << 30,
            },
        };
        store.submit_job(&new).await.unwrap();
        let bench = Self {
            store,
            clock,
            executor: Arc::new(Executor {
                panics,
                ..Executor::default()
            }),
            runner,
            job: job.id,
            shutdown: CancellationToken::new(),
        };
        let (runner, executor) = (bench.runner.clone(), bench.executor.clone());
        let shutdown = bench.shutdown.clone();
        tokio::spawn(async move { runner.run(executor, shutdown).await });
        bench.until_started(1).await;
        bench
    }

    async fn until_started(&self, runs: usize) {
        let started = async {
            while self.executor.starts.load(Ordering::SeqCst) < runs {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .expect("the job never started");
    }

    /// Sleep past the lease, then let the runner poll many times.
    async fn sleep_past_the_lease(&self) {
        self.clock
            .0
            .fetch_add(LEASE_SECS.cast_signed() + 100, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn job(&self) -> Job {
        let job = self.store.get_job(self.job, &PrincipalId::local()).await;
        job.unwrap().unwrap()
    }
}

#[tokio::test]
async fn a_machine_that_slept_past_the_lease_keeps_its_one_run() {
    let bench = Bench::start(0).await;
    for _ in 0..3 {
        bench.sleep_past_the_lease().await;
        let job = bench.job().await;
        assert_eq!((job.state, job.attempts), (JobState::Running, 1));
        assert_eq!(bench.executor.starts.load(Ordering::SeqCst), 1);
    }
    // The run is still the one that cancelling reaches.
    let who = PrincipalId::local();
    assert!(bench.runner.cancel(bench.job, &who).await.unwrap());
    assert_eq!(bench.job().await.state, JobState::Cancelled);
    bench.shutdown.cancel();
}

#[tokio::test]
async fn a_job_whose_run_panicked_is_claimed_again_after_its_lease() {
    let bench = Bench::start(1).await;
    bench.sleep_past_the_lease().await;
    bench.until_started(2).await;
    assert_eq!(bench.job().await.attempts, 2);
    bench.shutdown.cancel();
}
