//! Claims jobs and runs them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::{ClaimedJob, Clock, FcError, FcResult, JobId, JobState, PrincipalId};
use fc_store::{Fence, Store, StoreError};
use serde_json::json;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// How an executor left a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobEnd {
    /// A terminal state is committed.
    Finished,
    /// Stopped because the token fired; the job state is unchanged.
    Interrupted,
    /// The lease was lost.
    LeaseLost,
}

/// Runs one claimed job.
#[async_trait::async_trait]
pub trait JobExecutor: Send + Sync + std::fmt::Debug {
    /// Run `job` until it ends or `cancel` fires. An `Err` fails the job.
    async fn execute(&self, job: &ClaimedJob, cancel: &CancellationToken) -> FcResult<JobEnd>;
}

/// Runner limits.
#[derive(Debug, Clone)]
pub struct RunnerSettings {
    pub max_active: usize,
    pub max_active_per_principal: usize,
    pub lease_secs: u64,
    pub max_attempts: u32,
    pub deadline: Duration,
    pub retention: Duration,
    /// How long shutdown waits for running jobs to stop.
    pub shutdown_grace: Duration,
    /// How often to look for work when nothing announces it.
    pub poll: Duration,
}

impl RunnerSettings {
    /// Settings from the server configuration.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            max_active: config.budgets.max_active_jobs.max(1),
            max_active_per_principal: config.budgets.max_active_jobs_per_principal.max(1),
            lease_secs: config.storage.job_lease_secs,
            max_attempts: config.storage.job_max_attempts,
            deadline: Duration::from_millis(config.fetch.timeouts_ms.job_deadline),
            retention: Duration::from_secs(config.storage.job_retention_hours.saturating_mul(3600)),
            shutdown_grace: Duration::from_millis(config.fetch.timeouts_ms.shutdown_grace),
            poll: Duration::from_secs(1),
        }
    }
}

/// Claims and runs jobs. Cheap to clone.
#[derive(Debug, Clone)]
pub struct JobRunner {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    store: Store,
    clock: Arc<dyn Clock>,
    settings: RunnerSettings,
    worker: String,
    wake: Notify,
    active: Mutex<HashMap<JobId, CancellationToken>>,
}

/// Frees a job's slot when its task ends, even by a panic.
struct Running {
    runner: JobRunner,
    id: JobId,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.runner.active().remove(&self.id);
        // This principal may start another job.
        self.runner.wake();
    }
}

impl JobRunner {
    /// Create a runner. Call [`JobRunner::run`] to start it.
    #[must_use]
    pub fn new(store: Store, clock: Arc<dyn Clock>, settings: RunnerSettings) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                clock,
                settings,
                // Unique per process, so a restarted server never mistakes its predecessor's
                // leases for its own.
                worker: uuid::Uuid::now_v7().to_string(),
                wake: Notify::new(),
                active: Mutex::default(),
            }),
        }
    }

    /// Announce that a job was created.
    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    /// Cancel a job: persist the intent (no worker can write to the job after this), then stop
    /// the local worker. Returns false when the job is unknown, foreign or already terminal.
    ///
    /// # Errors
    /// Database failures.
    pub async fn cancel(&self, id: JobId, principal: &PrincipalId) -> Result<bool, StoreError> {
        let now = self.inner.clock.now_utc();
        let cancelled = self.inner.store.cancel_job(id, principal, now).await?;
        if cancelled {
            let token = self.active().get(&id).cloned();
            if let Some(token) = token {
                token.cancel();
            }
        }
        Ok(cancelled)
    }

    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<JobId, CancellationToken>> {
        self.inner
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Run until `shutdown` fires, then let running jobs stop and hand them back to the queue.
    pub async fn run(&self, executor: Arc<dyn JobExecutor>, shutdown: CancellationToken) {
        let slots = Arc::new(Semaphore::new(self.inner.settings.max_active));
        let mut jobs: JoinSet<()> = JoinSet::new();
        while !shutdown.is_cancelled() {
            self.sweep().await;
            while let Ok(permit) = slots.clone().try_acquire_owned() {
                let Some(claimed) = self.claim().await else {
                    break;
                };
                let (runner, executor) = (self.clone(), executor.clone());
                let stop = shutdown.child_token();
                self.active().insert(claimed.job.id, stop.clone());
                let running = Running {
                    runner: self.clone(),
                    id: claimed.job.id,
                    _permit: permit,
                };
                jobs.spawn(async move {
                    let _running = running;
                    runner.run_one(&claimed, executor.as_ref(), &stop).await;
                });
            }
            while jobs.try_join_next().is_some() {}
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = self.inner.wake.notified() => {}
                () = self.inner.clock.sleep(self.inner.settings.poll) => {}
            }
        }
        let grace = self.inner.settings.shutdown_grace;
        let drained =
            tokio::time::timeout(grace, async { while jobs.join_next().await.is_some() {} }).await;
        if drained.is_err() {
            tracing::warn!("jobs still running after the shutdown grace period were aborted");
        }
        jobs.shutdown().await;
    }

    fn active_ids(&self) -> Vec<JobId> {
        self.active().keys().copied().collect()
    }

    async fn sweep(&self) {
        let s = &self.inner.settings;
        let active = self.active_ids();
        let swept = self
            .inner
            .store
            .fail_exhausted_jobs(
                self.inner.clock.now_utc(),
                s.max_attempts,
                s.retention,
                &active,
            )
            .await;
        if let Err(e) = swept {
            tracing::warn!(error = %e, "sweeping exhausted jobs failed");
        }
    }

    async fn claim(&self) -> Option<ClaimedJob> {
        let s = &self.inner.settings;
        let claimed = self
            .inner
            .store
            .claim_job_limited(
                &self.inner.worker,
                self.inner.clock.now_utc(),
                s.lease_secs,
                s.max_attempts,
                s.max_active_per_principal,
                &self.active_ids(),
            )
            .await;
        match claimed {
            Ok(claimed) => claimed,
            Err(e) => {
                tracing::warn!(error = %e, "claiming a job failed");
                None
            }
        }
    }

    async fn run_one(
        &self,
        claimed: &ClaimedJob,
        executor: &dyn JobExecutor,
        stop: &CancellationToken,
    ) {
        let s = &self.inner.settings;
        let fence = Fence::from(claimed.lease());
        // The deadline counts from creation, so restarts don't extend it.
        let age = self.inner.clock.now_utc() - claimed.job.created_at;
        let left = s
            .deadline
            .saturating_sub(Duration::try_from(age).unwrap_or_default());
        let work = executor.execute(claimed, stop);
        tokio::pin!(work);
        let mut timed_out = false;
        let deadline = self.inner.clock.sleep(left);
        tokio::pin!(deadline);
        let beat = Duration::from_secs((s.lease_secs / 3).max(1));
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                () = &mut deadline, if !timed_out => {
                    timed_out = true;
                    stop.cancel();
                }
                () = self.inner.clock.sleep(beat) => {
                    let held = self
                        .inner
                        .store
                        .heartbeat(claimed.lease(), self.inner.clock.now_utc(), s.lease_secs)
                        .await;
                    match held {
                        Ok(true) => {}
                        Ok(false) => stop.cancel(),
                        // Keep working: the fence protects every write if the lease lapses.
                        Err(e) => tracing::warn!(error = %e, "extending a job lease failed"),
                    }
                }
            }
        };
        let outcome = match result {
            Ok(JobEnd::Finished | JobEnd::LeaseLost) => Ok(()),
            Ok(JobEnd::Interrupted) if timed_out => {
                let message = format!(
                    "the job exceeded its deadline of {} seconds",
                    s.deadline.as_secs()
                );
                self.fail(&fence, JobState::TimedOut, "JOB_TIMEOUT", &message)
                    .await
            }
            // Cancelled by its owner (already terminal, so this matches nothing) or shutdown.
            Ok(JobEnd::Interrupted) => self
                .inner
                .store
                .release_job(&fence, self.inner.clock.now_utc())
                .await
                .map(|_| ()),
            Err(FcError { code, message, .. }) => {
                self.fail(&fence, JobState::Failed, code.as_str(), &message)
                    .await
            }
        };
        match outcome {
            Ok(()) | Err(StoreError::LeaseLost) => {}
            Err(e) => tracing::error!(error = %e, job = %claimed.job.id, "recording a job outcome"),
        }
    }

    async fn fail(
        &self,
        fence: &Fence,
        state: JobState,
        code: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        let now = self.inner.clock.now_utc();
        let mut tx = self.inner.store.work_tx(fence).await?;
        tx.finish(
            state,
            Some((code, message)),
            now,
            self.inner.settings.retention,
        )
        .await?;
        tx.emit("failed", false, json!([]), Some(message), now)
            .await?;
        tx.commit().await
    }
}
