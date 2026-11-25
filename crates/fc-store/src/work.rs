//! Durable work for async jobs: work items (the crawl frontier), results, errors, idempotency
//! records and the webhook outbox (`PROMPT.md` §2.15.5).
//!
//! **Fencing.** Everything a worker writes goes through a [`WorkTx`], which is an immediate
//! SQLite transaction that first checks the worker still holds the job's lease at the attempt
//! it claimed. A worker whose lease lapsed, or whose job was cancelled, can't write anything:
//! it gets [`StoreError::LeaseLost`].
//!
//! **Atomicity.** A page's state transitions, its result, its discovered URLs and the webhook
//! events it causes are committed together.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use fc_core::{ClaimedJob, Job, JobId, JobKind, JobState, Lease, PrincipalId};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnection, SqliteRow};
use sqlx::{Row, Sqlite, Transaction};
use time::OffsetDateTime;

use crate::sealed::KeyRing;
use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS job_extra (
    job_id      TEXT PRIMARY KEY NOT NULL,
    zdr         INTEGER NOT NULL,
    stage       INTEGER NOT NULL DEFAULT 0,
    rebase      TEXT,
    error_code  TEXT,
    error       TEXT,
    results     INTEGER NOT NULL DEFAULT 0,
    bytes       INTEGER NOT NULL DEFAULT 0,
    webhook     TEXT
);
CREATE TABLE IF NOT EXISTS work_items (
    job_id          TEXT NOT NULL,
    seq             INTEGER NOT NULL,
    dedup_key       TEXT NOT NULL,
    requested_url   TEXT NOT NULL,
    fetch_url       TEXT NOT NULL,
    depth           INTEGER NOT NULL,
    source          TEXT NOT NULL,
    external        INTEGER NOT NULL,
    discovered_from TEXT,
    state           TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    not_before_ms   INTEGER NOT NULL DEFAULT 0,
    effects_started INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS work_items_key ON work_items (job_id, dedup_key);
CREATE INDEX IF NOT EXISTS work_items_state ON work_items (job_id, state, seq);
CREATE TABLE IF NOT EXISTS work_aliases (
    job_id    TEXT NOT NULL,
    alias_key TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    PRIMARY KEY (job_id, alias_key)
);
CREATE TABLE IF NOT EXISTS job_results (
    job_id     TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    item_seq   INTEGER NOT NULL,
    url        TEXT NOT NULL,
    body       BLOB NOT NULL,
    size       INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    PRIMARY KEY (job_id, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS job_results_item ON job_results (job_id, item_seq);
CREATE TABLE IF NOT EXISTS job_errors (
    id     TEXT PRIMARY KEY NOT NULL,
    job_id TEXT NOT NULL,
    at     INTEGER NOT NULL,
    url    TEXT NOT NULL,
    code   TEXT NOT NULL,
    error  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS job_errors_job ON job_errors (job_id, at);
CREATE TABLE IF NOT EXISTS idempotency_keys (
    principal TEXT NOT NULL,
    operation TEXT NOT NULL,
    key       TEXT NOT NULL,
    body_hash TEXT NOT NULL,
    job_id    TEXT NOT NULL,
    PRIMARY KEY (principal, operation, key)
);
CREATE TABLE IF NOT EXISTS webhook_outbox (
    id         TEXT PRIMARY KEY NOT NULL,
    job_id     TEXT NOT NULL,
    url        TEXT NOT NULL,
    headers    TEXT NOT NULL,
    body       TEXT NOT NULL,
    state      TEXT NOT NULL,
    attempts   INTEGER NOT NULL DEFAULT 0,
    next_at    INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS webhook_outbox_due ON webhook_outbox (state, next_at);
";

pub(crate) const TERMINAL: &str = "('succeeded', 'failed', 'cancelled', 'timed_out')";
/// The start page decides a crawl's scope (it may redirect), so nothing else is leased before it
/// settles. It is always item 0. Every item of a batch is a `start` item.
const LEASABLE: &str = "job_id = ? AND state = 'pending' AND (source = 'start' OR NOT EXISTS \
    (SELECT 1 FROM work_items s WHERE s.job_id = work_items.job_id AND s.seq = 0 \
       AND s.source = 'start' AND s.state IN ('pending', 'leased')))";
/// How long delivered and failed outbox rows are kept (storage class 5).
const OUTBOX_RETENTION: Duration = Duration::from_secs(24 * 3600);

fn int(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

fn millis(at: OffsetDateTime) -> i64 {
    int(at.unix_timestamp_nanos() / 1_000_000)
}

/// Job IDs as a JSON array, for `json_each`.
fn id_list(ids: &[JobId]) -> String {
    json!(ids.iter().map(ToString::to_string).collect::<Vec<_>>()).to_string()
}

fn timestamp(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(secs).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Proof that a worker claimed a job: the job, the worker and the attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fence {
    pub job_id: JobId,
    pub worker: String,
    pub attempt: u32,
}

impl From<&Lease> for Fence {
    fn from(lease: &Lease) -> Self {
        Self {
            job_id: lease.job_id,
            worker: lease.worker.clone(),
            attempt: lease.attempt,
        }
    }
}

/// An `Idempotency-Key` submitted with a creation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idempotency {
    /// The creation operation, e.g. `POST /v2/crawl`.
    pub operation: String,
    pub key: String,
    /// Hash of the request body.
    pub body_hash: String,
}

/// Where and how a job's webhooks are delivered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoredWebhook {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub metadata: BTreeMap<String, Value>,
    /// Short event names to send; empty means all.
    pub events: Vec<String>,
}

impl StoredWebhook {
    fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "headers": self.headers,
            "metadata": self.metadata,
            "events": self.events,
        })
    }

    fn from_json(text: &str) -> Result<Self, StoreError> {
        let mut value: Value = serde_json::from_str(text)?;
        Ok(Self {
            url: value["url"].as_str().unwrap_or_default().to_string(),
            headers: serde_json::from_value(value["headers"].take())?,
            metadata: serde_json::from_value(value["metadata"].take())?,
            events: serde_json::from_value(value["events"].take())?,
        })
    }
}

/// Admission limits checked when a job is created.
#[derive(Debug, Clone, Copy)]
pub struct JobLimits {
    /// Jobs waiting to run, across all principals.
    pub max_queued: usize,
    /// Bytes of stored results, artifacts and queued webhooks.
    pub max_disk_bytes: u64,
}

/// A job to create.
#[derive(Debug, Clone)]
pub struct NewJob<'a> {
    pub job: &'a Job,
    /// Seal the request and every result with a memory-only key.
    pub zdr: bool,
    pub webhook: Option<&'a StoredWebhook>,
    pub idempotency: Option<&'a Idempotency>,
    /// Work items known at creation (batch scrape URLs, or the crawl's start URL).
    pub items: &'a [NewWork],
    pub limits: JobLimits,
}

/// Outcome of [`Store::submit_job`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    New,
    /// The same idempotency key and body already created this job.
    Existing(JobId),
    /// The idempotency key was used with a different body.
    Conflict,
    QueueFull,
    DiskFull,
}

/// A URL to add to a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWork {
    pub dedup_key: String,
    pub requested_url: String,
    pub fetch_url: String,
    pub depth: u32,
    pub source: String,
    pub external: bool,
    pub discovered_from: Option<String>,
}

/// State of a work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkState {
    Pending,
    Leased,
    Done,
    Failed,
}

impl WorkState {
    fn as_str(self) -> &'static str {
        match self {
            WorkState::Pending => "pending",
            WorkState::Leased => "leased",
            WorkState::Done => "done",
            WorkState::Failed => "failed",
        }
    }
}

/// How far a job got. Ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    New,
    /// The `started` event was queued.
    Started,
    /// Every work item known up front was added.
    Seeded,
}

/// A leased work item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    pub seq: u64,
    pub work: NewWork,
    pub attempts: u32,
}

/// Result of offering a URL to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Added(u64),
    Duplicate,
    LimitReached,
    Full,
}

/// Result of recording an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aliased {
    Recorded,
    Existing,
    KnownElsewhere,
    Full,
}

/// Work items by state, plus aliases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobCounts {
    pub pending: usize,
    pub leased: usize,
    pub done: usize,
    pub failed: usize,
    pub aliases: usize,
}

impl JobCounts {
    fn admitted(&self) -> usize {
        self.pending + self.leased + self.done + self.failed
    }
}

/// A job as its owner sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct JobView {
    pub job: Job,
    pub zdr: bool,
    /// Results ever stored (also counts ZDR results already deleted).
    pub completed: u64,
    /// Items still pending or leased; zero once the job is terminal.
    pub in_flight: u64,
    pub error_code: Option<String>,
    pub error: Option<String>,
}

/// A page that produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobError {
    pub id: String,
    pub at: OffsetDateTime,
    pub url: String,
    pub code: String,
    pub error: String,
}

/// One page of results.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageRead {
    pub items: Vec<Value>,
    /// Sequence number after the last item returned.
    pub next: u64,
    /// More results exist past `next`.
    pub more: bool,
    /// The requested results existed but were deleted (ZDR).
    pub gone: bool,
}

/// A webhook due for delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub id: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    /// Failed deliveries so far.
    pub attempts: u32,
}

fn result_label(seq: u64) -> String {
    format!("result/{seq}")
}

impl Store {
    /// Create a job, its initial work items and its idempotency record in one transaction.
    ///
    /// # Errors
    /// Database, serialization or sealing failures.
    pub async fn submit_job(&self, new: &NewJob<'_>) -> Result<Created, StoreError> {
        let job = new.job;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(idem) = new.idempotency {
            let row = sqlx::query(
                "SELECT i.body_hash, i.job_id FROM idempotency_keys i \
                 JOIN jobs j ON j.id = i.job_id AND j.expires_at > ? \
                 WHERE i.principal = ? AND i.operation = ? AND i.key = ?",
            )
            .bind(job.created_at.unix_timestamp())
            .bind(job.principal.as_str())
            .bind(&idem.operation)
            .bind(&idem.key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = row {
                if row.try_get::<String, _>("body_hash")? != idem.body_hash {
                    return Ok(Created::Conflict);
                }
                let id = row
                    .try_get::<String, _>("job_id")?
                    .parse()
                    .map_err(|_| StoreError::InvalidJob("id".into()))?;
                return Ok(Created::Existing(id));
            }
        }
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE state = 'queued'")
            .fetch_one(&mut *tx)
            .await?;
        if queued >= int(new.limits.max_queued) {
            return Ok(Created::QueueFull);
        }
        let used: i64 = sqlx::query_scalar(
            "SELECT (SELECT COALESCE(SUM(bytes), 0) FROM job_extra) \
                  + (SELECT COALESCE(SUM(size), 0) FROM artifacts) \
                  + (SELECT COALESCE(SUM(OCTET_LENGTH(body)), 0) FROM webhook_outbox)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if used >= int(new.limits.max_disk_bytes) {
            return Ok(Created::DiskFull);
        }
        let request = if new.zdr {
            self.keys.create(job.id)?;
            let sealed = self.keys.seal(
                job.id,
                "request",
                serde_json::to_string(&job.request)?.as_bytes(),
            )?;
            json!({ "sealed": base64::engine::general_purpose::STANDARD.encode(sealed) })
        } else {
            job.request.clone()
        };
        sqlx::query(
            "INSERT INTO jobs \
             (id, principal, kind, state, request, total, completed, attempts, \
              created_at, updated_at, completed_at, expires_at, lease_until, leased_by) \
             VALUES (?, ?, ?, ?, ?, ?, 0, 0, ?, ?, NULL, ?, 0, NULL)",
        )
        .bind(job.id.to_string())
        .bind(job.principal.as_str())
        .bind(job.kind.as_str())
        .bind(JobState::Queued.as_str())
        .bind(serde_json::to_string(&request)?)
        .bind(int(new.items.len()))
        .bind(job.created_at.unix_timestamp())
        .bind(job.created_at.unix_timestamp())
        .bind(job.expires_at.unix_timestamp())
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO job_extra (job_id, zdr, webhook) VALUES (?, ?, ?)")
            .bind(job.id.to_string())
            .bind(i64::from(new.zdr))
            .bind(new.webhook.map(|w| w.to_json().to_string()))
            .execute(&mut *tx)
            .await?;
        for (seq, item) in new.items.iter().enumerate() {
            insert_item(&mut tx, job.id, int(seq), item).await?;
        }
        if let Some(idem) = new.idempotency {
            // Replaces only a record whose job is gone (the live case returned above).
            sqlx::query("INSERT OR REPLACE INTO idempotency_keys VALUES (?, ?, ?, ?, ?)")
                .bind(job.principal.as_str())
                .bind(&idem.operation)
                .bind(&idem.key)
                .bind(&idem.body_hash)
                .bind(job.id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Created::New)
    }

    /// The request that created `job`, decrypted when the job is zero-data-retention.
    ///
    /// # Errors
    /// [`StoreError::KeyLost`] after a restart of a ZDR job.
    pub fn job_request(&self, job: &Job) -> Result<Value, StoreError> {
        let Some(sealed) = job.request.get("sealed").and_then(Value::as_str) else {
            return Ok(job.request.clone());
        };
        let sealed = base64::engine::general_purpose::STANDARD
            .decode(sealed)
            .map_err(|_| StoreError::Seal)?;
        let plain = self.keys.open(job.id, "request", &sealed)?;
        Ok(serde_json::from_slice(&plain)?)
    }

    /// Lease the oldest eligible job for `worker`: a `queued` job, or a `running` job whose lease
    /// has lapsed, with attempts below `max_attempts`, skipping principals already running
    /// `max_per_principal` jobs. The claim is one atomic `UPDATE ... RETURNING`, so two claims
    /// never lease the same job. `active` are the jobs this process is still running: a lease
    /// lapses while the machine sleeps, and the worker must not claim its own job then.
    ///
    /// Several processes may share a database. A sealed (zero-data-retention) job can only be run
    /// by the process holding its key, so others leave it alone while that process is alive: it
    /// refreshes its queued sealed jobs here, and a running one has its lease. An abandoned one is
    /// claimable after `lease_secs`, to be failed for its lost key.
    ///
    /// # Errors
    /// Database or row-decoding failures.
    pub async fn claim_job_limited(
        &self,
        worker: &str,
        now: OffsetDateTime,
        lease_secs: u64,
        max_attempts: u32,
        max_per_principal: usize,
        active: &[JobId],
    ) -> Result<Option<ClaimedJob>, StoreError> {
        let until = now + Duration::from_secs(lease_secs);
        let stale = now - Duration::from_secs(lease_secs);
        let held = serde_json::to_string(&self.keys.ids())?;
        if held != "[]" {
            sqlx::query(
                "UPDATE jobs SET updated_at = ? WHERE state = 'queued' AND updated_at <= ? \
                 AND id IN (SELECT value FROM json_each(?))",
            )
            .bind(now.unix_timestamp())
            .bind((now - Duration::from_secs(lease_secs / 3)).unix_timestamp())
            .bind(&held)
            .execute(&self.pool)
            .await?;
        }
        let row = sqlx::query(
            "UPDATE jobs SET state = 'running', attempts = attempts + 1, lease_until = ?, \
                    leased_by = ?, updated_at = ? \
             WHERE id = (SELECT j.id FROM jobs j \
               WHERE (j.state = 'queued' OR (j.state = 'running' AND j.lease_until <= ?)) \
                 AND (j.state = 'running' \
                      OR NOT EXISTS (SELECT 1 FROM job_extra e \
                                     WHERE e.job_id = j.id AND e.zdr = 1) \
                      OR j.updated_at <= ? OR j.id IN (SELECT value FROM json_each(?))) \
                 AND j.attempts < ? AND j.expires_at > ? \
                 AND j.id NOT IN (SELECT value FROM json_each(?)) \
                 AND (SELECT COUNT(*) FROM jobs r WHERE r.principal = j.principal \
                        AND r.state = 'running' AND r.lease_until > ?) < ? \
               ORDER BY j.created_at, j.id LIMIT 1) \
             RETURNING id, principal, kind, state, request, total, completed, attempts, \
                       created_at, updated_at, completed_at, expires_at",
        )
        .bind(until.unix_timestamp())
        .bind(worker)
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(stale.unix_timestamp())
        .bind(&held)
        .bind(i64::from(max_attempts))
        .bind(now.unix_timestamp())
        .bind(id_list(active))
        .bind(now.unix_timestamp())
        .bind(int(max_per_principal))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let job = crate::jobs::job_from_row(row)?;
        let lease = Lease {
            job_id: job.id,
            worker: worker.to_string(),
            until,
            attempt: job.attempts,
        };
        Ok(Some(ClaimedJob { job, lease }))
    }

    /// Give a claimed job back without using up an attempt (graceful shutdown).
    ///
    /// # Errors
    /// Database failures.
    pub async fn release_job(
        &self,
        fence: &Fence,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = 'queued', attempts = attempts - 1, lease_until = 0, \
                    leased_by = NULL, updated_at = ? \
             WHERE id = ? AND leased_by = ? AND attempts = ? AND state = 'running'",
        )
        .bind(now.unix_timestamp())
        .bind(fence.job_id.to_string())
        .bind(&fence.worker)
        .bind(i64::from(fence.attempt))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Open a fenced transaction for the holder of `fence`.
    ///
    /// # Errors
    /// [`StoreError::LeaseLost`] when the lease is no longer held.
    pub async fn work_tx(&self, fence: &Fence) -> Result<WorkTx, StoreError> {
        let tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let guard = sqlx::query(
            "SELECT j.kind, j.principal, e.zdr, e.webhook FROM jobs j \
             JOIN job_extra e ON e.job_id = j.id \
             WHERE j.id = ? AND j.leased_by = ? AND j.attempts = ? AND j.state = 'running'",
        )
        .bind(fence.job_id.to_string())
        .bind(&fence.worker)
        .bind(i64::from(fence.attempt));
        WorkTx::start(tx, guard, fence.job_id, self.keys.clone()).await
    }

    /// Mark that a work item's side effects may have started. Durable before this returns, so
    /// the item is never replayed after a crash.
    ///
    /// # Errors
    /// [`StoreError::LeaseLost`], or a database failure: the caller must not start the effects.
    pub async fn mark_effects(&self, fence: &Fence, seq: u64) -> Result<(), StoreError> {
        let mut tx = self.work_tx(fence).await?;
        let result = sqlx::query(
            "UPDATE work_items SET effects_started = 1 \
             WHERE job_id = ? AND seq = ? AND state = 'leased'",
        )
        .bind(fence.job_id.to_string())
        .bind(int(seq))
        .execute(&mut *tx.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::LeaseLost);
        }
        tx.commit().await
    }

    /// Whether a work item passed its side-effect marker.
    ///
    /// # Errors
    /// Database failures.
    pub async fn effects_started(&self, job: JobId, seq: u64) -> Result<bool, StoreError> {
        let value: Option<i64> = sqlx::query_scalar(
            "SELECT effects_started FROM work_items WHERE job_id = ? AND seq = ?",
        )
        .bind(job.to_string())
        .bind(int(seq))
        .fetch_optional(&self.pool)
        .await?;
        Ok(value.is_some_and(|v| v != 0))
    }

    /// Fail running jobs whose lease lapsed with no attempts left, with their webhook event,
    /// except the `active` ones this process is still running. Returns how many.
    ///
    /// # Errors
    /// Database failures.
    pub async fn fail_exhausted_jobs(
        &self,
        now: OffsetDateTime,
        max_attempts: u32,
        retention: Duration,
        active: &[JobId],
    ) -> Result<u64, StoreError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM jobs WHERE state = 'running' AND lease_until <= ? AND attempts >= ? \
               AND id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(now.unix_timestamp())
        .bind(i64::from(max_attempts))
        .bind(id_list(active))
        .fetch_all(&self.pool)
        .await?;
        let mut failed = 0;
        for id in ids {
            let job_id: JobId = id
                .parse()
                .map_err(|_| StoreError::InvalidJob("id".into()))?;
            let tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let guard = sqlx::query(
                "SELECT j.kind, j.principal, e.zdr, e.webhook FROM jobs j \
                 JOIN job_extra e ON e.job_id = j.id \
                 WHERE j.id = ? AND j.state = 'running' AND j.lease_until <= ?",
            )
            .bind(id)
            .bind(now.unix_timestamp());
            match WorkTx::start(tx, guard, job_id, self.keys.clone()).await {
                Ok(mut tx) => {
                    let message = "the job stopped responding and has no attempts left";
                    tx.finish(
                        JobState::TimedOut,
                        Some(("JOB_ATTEMPTS_EXHAUSTED", message)),
                        now,
                        retention,
                    )
                    .await?;
                    tx.emit("failed", false, json!([]), Some(message), now)
                        .await?;
                    tx.commit().await?;
                    failed += 1;
                }
                Err(StoreError::LeaseLost) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(failed)
    }

    /// A job of `kind` owned by `principal` that has not expired. Unknown, foreign, expired and
    /// other-kind IDs all return `None`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn job_view(
        &self,
        id: JobId,
        principal: &PrincipalId,
        kind: JobKind,
        now: OffsetDateTime,
    ) -> Result<Option<JobView>, StoreError> {
        let Some(job) = self.get_job(id, principal).await? else {
            return Ok(None);
        };
        if job.kind != kind || job.expires_at <= now {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT zdr, results, error_code, error, \
                    (SELECT COUNT(*) FROM work_items w WHERE w.job_id = e.job_id \
                       AND w.state IN ('pending', 'leased')) AS in_flight \
             FROM job_extra e WHERE job_id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let in_flight = if job.state.is_terminal() {
            0
        } else {
            row.try_get::<i64, _>("in_flight")?
        };
        Ok(Some(JobView {
            zdr: row.try_get::<i64, _>("zdr")? != 0,
            completed: u64::try_from(row.try_get::<i64, _>("results")?).unwrap_or(0),
            in_flight: u64::try_from(in_flight).unwrap_or(0),
            error_code: row.try_get("error_code")?,
            error: row.try_get("error")?,
            job,
        }))
    }

    /// Read results from sequence number `skip`, capped by items and bytes (at least one item
    /// is returned when any exists). For a finished ZDR job, advancing `skip` deletes what came
    /// before. A running job keeps its results until their TTL, because the official SDKs page
    /// from the start again on every poll.
    ///
    /// # Errors
    /// [`StoreError::KeyLost`] when a ZDR job's key is gone; database failures.
    pub async fn read_results(
        &self,
        view: &JobView,
        skip: u64,
        max_items: usize,
        max_bytes: u64,
        now: OffsetDateTime,
    ) -> Result<PageRead, StoreError> {
        let id = view.job.id;
        if view.zdr {
            if view.completed > skip && !self.keys.holds(id) {
                return Err(StoreError::KeyLost);
            }
            let acknowledged = if view.job.state.is_terminal() {
                skip
            } else {
                0
            };
            sqlx::query(
                "DELETE FROM job_results WHERE job_id = ? AND (seq < ? OR expires_at <= ?)",
            )
            .bind(id.to_string())
            .bind(int(acknowledged))
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?;
        }
        let rows = sqlx::query(
            "SELECT seq, size FROM job_results WHERE job_id = ? AND seq >= ? ORDER BY seq LIMIT ?",
        )
        .bind(id.to_string())
        .bind(int(skip))
        .bind(int(max_items))
        .fetch_all(&self.pool)
        .await?;
        let mut page = PageRead {
            next: skip,
            ..PageRead::default()
        };
        let first = match rows.first() {
            Some(row) => Some(u64::try_from(row.try_get::<i64, _>("seq")?).unwrap_or(0)),
            None => None,
        };
        if view.completed > skip && first != Some(skip) {
            page.gone = true;
            return Ok(page);
        }
        let mut bytes = 0u64;
        for row in &rows {
            let seq = u64::try_from(row.try_get::<i64, _>("seq")?).unwrap_or(0);
            let size = u64::try_from(row.try_get::<i64, _>("size")?).unwrap_or(0);
            if !page.items.is_empty() && bytes.saturating_add(size) > max_bytes {
                break;
            }
            let body: Option<Vec<u8>> =
                sqlx::query_scalar("SELECT body FROM job_results WHERE job_id = ? AND seq = ?")
                    .bind(id.to_string())
                    .bind(int(seq))
                    .fetch_optional(&self.pool)
                    .await?;
            // A concurrent poll of a ZDR job may have advanced past this row.
            let Some(body) = body else { break };
            let plain = if view.zdr {
                self.keys.open(id, &result_label(seq), &body)?
            } else {
                body
            };
            page.items.push(serde_json::from_slice(&plain)?);
            bytes = bytes.saturating_add(size);
            page.next = seq + 1;
        }
        page.more = page.next < view.completed;
        Ok(page)
    }

    /// The errors recorded for a job, oldest first. The caller authorizes via [`JobView`].
    ///
    /// # Errors
    /// Database failures.
    pub async fn job_errors(&self, view: &JobView) -> Result<Vec<JobError>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, at, url, code, error FROM job_errors WHERE job_id = ? ORDER BY at, id",
        )
        .bind(view.job.id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(JobError {
                    id: row.try_get("id")?,
                    at: timestamp(row.try_get("at")?),
                    url: row.try_get("url")?,
                    code: row.try_get("code")?,
                    error: row.try_get("error")?,
                })
            })
            .collect()
    }

    /// The principal's unfinished jobs of `kind`, newest first.
    ///
    /// # Errors
    /// Database failures.
    pub async fn active_jobs(
        &self,
        principal: &PrincipalId,
        kind: JobKind,
        now: OffsetDateTime,
    ) -> Result<Vec<Job>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, principal, kind, state, request, total, completed, attempts, \
                    created_at, updated_at, completed_at, expires_at FROM jobs \
             WHERE principal = ? AND kind = ? AND state IN ('queued', 'running') \
               AND expires_at > ? ORDER BY created_at DESC, id DESC",
        )
        .bind(principal.as_str())
        .bind(kind.as_str())
        .bind(now.unix_timestamp())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(crate::jobs::job_from_row).collect()
    }

    /// Claim webhooks due at `now`. Each claim pushes the row's next attempt out by `hold`, so
    /// a crash before the outcome is recorded leads to another delivery (at least once).
    ///
    /// # Errors
    /// Database failures.
    pub async fn claim_deliveries(
        &self,
        now: OffsetDateTime,
        hold: Duration,
        limit: usize,
    ) -> Result<Vec<Delivery>, StoreError> {
        let rows = sqlx::query(
            "UPDATE webhook_outbox SET next_at = ? WHERE id IN \
               (SELECT id FROM webhook_outbox WHERE state = 'pending' AND next_at <= ? \
                ORDER BY created_at, id LIMIT ?) \
             RETURNING id, url, headers, body, attempts",
        )
        .bind((now + hold).unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(int(limit))
        .fetch_all(&self.pool)
        .await?;
        let mut deliveries = rows
            .iter()
            .map(|row| {
                Ok(Delivery {
                    id: row.try_get("id")?,
                    url: row.try_get("url")?,
                    headers: serde_json::from_str(&row.try_get::<String, _>("headers")?)?,
                    body: row.try_get("body")?,
                    attempts: u32::try_from(row.try_get::<i64, _>("attempts")?).unwrap_or(0),
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        // Outbox IDs are time-ordered, and RETURNING order is unspecified.
        deliveries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(deliveries)
    }

    /// Record a delivery outcome: delivered, retry at a time, or given up (`retry_at` = `None`).
    ///
    /// # Errors
    /// Database failures.
    pub async fn record_delivery(
        &self,
        id: &str,
        delivered: bool,
        retry_at: Option<OffsetDateTime>,
    ) -> Result<(), StoreError> {
        let state = match (delivered, retry_at) {
            (true, _) => "delivered",
            (false, Some(_)) => "pending",
            (false, None) => "failed",
        };
        sqlx::query(
            "UPDATE webhook_outbox SET state = ?, attempts = attempts + ?, \
                    next_at = COALESCE(?, next_at) WHERE id = ?",
        )
        .bind(state)
        .bind(i64::from(!delivered))
        .bind(retry_at.map(OffsetDateTime::unix_timestamp))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete everything that belongs to purged jobs, expired ZDR results and settled webhooks.
    pub(crate) async fn purge_work(&self, now: OffsetDateTime) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM job_results WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?;
        for statement in [
            "DELETE FROM job_extra WHERE job_id NOT IN (SELECT id FROM jobs)",
            "DELETE FROM work_items WHERE job_id NOT IN (SELECT id FROM jobs)",
            "DELETE FROM work_aliases WHERE job_id NOT IN (SELECT id FROM jobs)",
            "DELETE FROM job_results WHERE job_id NOT IN (SELECT id FROM jobs)",
            "DELETE FROM job_errors WHERE job_id NOT IN (SELECT id FROM jobs)",
            "DELETE FROM idempotency_keys WHERE job_id NOT IN (SELECT id FROM jobs)",
        ] {
            sqlx::query(statement).execute(&self.pool).await?;
        }
        sqlx::query("DELETE FROM webhook_outbox WHERE state != 'pending' AND created_at <= ?")
            .bind((now - OUTBOX_RETENTION).unix_timestamp())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Forget the keys of ZDR jobs about to be purged.
    pub(crate) async fn forget_expired_keys(&self, now: OffsetDateTime) -> Result<(), StoreError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT j.id FROM jobs j JOIN job_extra e ON e.job_id = j.id \
             WHERE e.zdr = 1 AND j.expires_at <= ?",
        )
        .bind(now.unix_timestamp())
        .fetch_all(&self.pool)
        .await?;
        for id in ids.iter().filter_map(|id| id.parse().ok()) {
            self.keys.forget(id);
        }
        Ok(())
    }
}

async fn insert_item(
    conn: &mut SqliteConnection,
    job: JobId,
    seq: i64,
    item: &NewWork,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "INSERT OR IGNORE INTO work_items \
         (job_id, seq, dedup_key, requested_url, fetch_url, depth, source, external, \
          discovered_from, state) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')",
    )
    .bind(job.to_string())
    .bind(seq)
    .bind(&item.dedup_key)
    .bind(&item.requested_url)
    .bind(&item.fetch_url)
    .bind(i64::from(item.depth))
    .bind(&item.source)
    .bind(i64::from(item.external))
    .bind(&item.discovered_from)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

fn item_from_row(row: &SqliteRow) -> Result<WorkItem, StoreError> {
    Ok(WorkItem {
        seq: u64::try_from(row.try_get::<i64, _>("seq")?).unwrap_or(0),
        work: NewWork {
            dedup_key: row.try_get("dedup_key")?,
            requested_url: row.try_get("requested_url")?,
            fetch_url: row.try_get("fetch_url")?,
            depth: u32::try_from(row.try_get::<i64, _>("depth")?).unwrap_or(0),
            source: row.try_get("source")?,
            external: row.try_get::<i64, _>("external")? != 0,
            discovered_from: row.try_get("discovered_from")?,
        },
        attempts: u32::try_from(row.try_get::<i64, _>("attempts")?).unwrap_or(0),
    })
}

const ITEM_COLUMNS: &str = "seq, dedup_key, requested_url, fetch_url, depth, source, external, \
                            discovered_from, attempts";

/// A fenced transaction on one job. Dropping it without [`WorkTx::commit`] rolls back.
#[derive(Debug)]
pub struct WorkTx {
    tx: Transaction<'static, Sqlite>,
    id: String,
    job_id: JobId,
    kind: JobKind,
    zdr: bool,
    webhook: Option<StoredWebhook>,
    keys: KeyRing,
    /// Loaded on first use, then kept in step with this transaction's own writes.
    counts: Option<JobCounts>,
}

impl WorkTx {
    async fn start(
        mut tx: Transaction<'static, Sqlite>,
        guard: sqlx::query::Query<'_, Sqlite, sqlx::sqlite::SqliteArguments>,
        job_id: JobId,
        keys: KeyRing,
    ) -> Result<Self, StoreError> {
        let row = guard
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::LeaseLost)?;
        let webhook: Option<String> = row.try_get("webhook")?;
        Ok(Self {
            id: job_id.to_string(),
            job_id,
            kind: JobKind::parse(&row.try_get::<String, _>("kind")?)
                .ok_or_else(|| StoreError::InvalidJob("kind".into()))?,
            zdr: row.try_get::<i64, _>("zdr")? != 0,
            webhook: webhook
                .as_deref()
                .map(StoredWebhook::from_json)
                .transpose()?,
            keys,
            counts: None,
            tx,
        })
    }

    /// Commit everything done through this transaction.
    ///
    /// # Errors
    /// Database failures.
    pub async fn commit(self) -> Result<(), StoreError> {
        Ok(self.tx.commit().await?)
    }

    /// Whether the job is zero-data-retention.
    #[must_use]
    pub fn is_zdr(&self) -> bool {
        self.zdr
    }

    /// Item counts, including this transaction's own changes.
    ///
    /// # Errors
    /// Database failures.
    pub async fn counts(&mut self) -> Result<JobCounts, StoreError> {
        if let Some(counts) = self.counts {
            return Ok(counts);
        }
        let mut counts = JobCounts::default();
        let rows = sqlx::query(
            "SELECT state, COUNT(*) AS n FROM work_items WHERE job_id = ? GROUP BY state",
        )
        .bind(&self.id)
        .fetch_all(&mut *self.tx)
        .await?;
        for row in rows {
            let n = usize::try_from(row.try_get::<i64, _>("n")?).unwrap_or(0);
            match row.try_get::<String, _>("state")?.as_str() {
                "pending" => counts.pending = n,
                "leased" => counts.leased = n,
                "done" => counts.done = n,
                _ => counts.failed = n,
            }
        }
        let aliases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_aliases WHERE job_id = ?")
            .bind(&self.id)
            .fetch_one(&mut *self.tx)
            .await?;
        counts.aliases = usize::try_from(aliases).unwrap_or(0);
        self.counts = Some(counts);
        Ok(counts)
    }

    async fn known_owner(&mut self, key: &str) -> Result<Option<Option<String>>, StoreError> {
        let entry: Option<i64> =
            sqlx::query_scalar("SELECT seq FROM work_items WHERE job_id = ? AND dedup_key = ?")
                .bind(&self.id)
                .bind(key)
                .fetch_optional(&mut *self.tx)
                .await?;
        if entry.is_some() {
            return Ok(Some(None));
        }
        let owner: Option<String> = sqlx::query_scalar(
            "SELECT owner_key FROM work_aliases WHERE job_id = ? AND alias_key = ?",
        )
        .bind(&self.id)
        .bind(key)
        .fetch_optional(&mut *self.tx)
        .await?;
        Ok(owner.map(Some))
    }

    /// Add a URL unless it is known or a budget is exhausted.
    ///
    /// # Errors
    /// Database failures.
    pub async fn enqueue(
        &mut self,
        item: &NewWork,
        limit: usize,
        max_urls: usize,
    ) -> Result<Enqueued, StoreError> {
        if self.known_owner(&item.dedup_key).await?.is_some() {
            return Ok(Enqueued::Duplicate);
        }
        let mut counts = self.counts().await?;
        if counts.admitted() >= limit {
            return Ok(Enqueued::LimitReached);
        }
        if counts.admitted() + counts.aliases >= max_urls {
            return Ok(Enqueued::Full);
        }
        let seq: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq) + 1, 0) FROM work_items WHERE job_id = ?")
                .bind(&self.id)
                .fetch_one(&mut *self.tx)
                .await?;
        insert_item(&mut self.tx, self.job_id, seq, item).await?;
        counts.pending += 1;
        self.counts = Some(counts);
        Ok(Enqueued::Added(u64::try_from(seq).unwrap_or(0)))
    }

    /// Record that `alias` names the same resource as the item `owner`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn alias(
        &mut self,
        alias: &str,
        owner: &str,
        max_urls: usize,
    ) -> Result<Aliased, StoreError> {
        match self.known_owner(alias).await? {
            Some(None) if alias == owner => return Ok(Aliased::Existing),
            Some(Some(known)) if known == owner => return Ok(Aliased::Existing),
            Some(_) => return Ok(Aliased::KnownElsewhere),
            None => {}
        }
        let mut counts = self.counts().await?;
        if counts.admitted() + counts.aliases >= max_urls {
            return Ok(Aliased::Full);
        }
        sqlx::query("INSERT INTO work_aliases VALUES (?, ?, ?)")
            .bind(&self.id)
            .bind(alias)
            .bind(owner)
            .execute(&mut *self.tx)
            .await?;
        counts.aliases += 1;
        self.counts = Some(counts);
        Ok(Aliased::Recorded)
    }

    /// Lease the oldest pending item that is due at `now`. Until a crawl's start page settles,
    /// only the start page is leased.
    ///
    /// # Errors
    /// Database failures.
    pub async fn lease_next(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<Option<WorkItem>, StoreError> {
        self.counts = None;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE work_items SET state = 'leased', attempts = attempts + 1 \
             WHERE job_id = ? AND seq = (SELECT MIN(seq) FROM work_items \
               WHERE {LEASABLE} AND not_before_ms <= ?) \
             RETURNING {ITEM_COLUMNS}"
        )))
        .bind(&self.id)
        .bind(&self.id)
        .bind(millis(now))
        .fetch_optional(&mut *self.tx)
        .await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// When the next item that may be leased becomes due, if any is waiting out a retry delay.
    ///
    /// # Errors
    /// Database failures.
    pub async fn next_due(&mut self) -> Result<Option<OffsetDateTime>, StoreError> {
        let at: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT MIN(not_before_ms) FROM work_items WHERE {LEASABLE}"
        )))
        .bind(&self.id)
        .fetch_one(&mut *self.tx)
        .await?;
        Ok(at.and_then(|ms| {
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
        }))
    }

    /// Move a leased item to `state`. `not_before` delays a returned item.
    ///
    /// # Errors
    /// `InvalidJob` when the item isn't leased; database failures.
    pub async fn settle(
        &mut self,
        dedup_key: &str,
        state: WorkState,
        not_before: Option<OffsetDateTime>,
    ) -> Result<(), StoreError> {
        self.counts = None;
        let result = sqlx::query(
            "UPDATE work_items SET state = ?, not_before_ms = ? \
             WHERE job_id = ? AND dedup_key = ? AND state = 'leased'",
        )
        .bind(state.as_str())
        .bind(not_before.map_or(0, millis))
        .bind(&self.id)
        .bind(dedup_key)
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() == 1 {
            Ok(())
        } else {
            Err(StoreError::InvalidJob(format!(
                "`{dedup_key}` is not a leased work item"
            )))
        }
    }

    /// Recover items leased by a dead worker: those past their side-effect marker fail and are
    /// returned; the rest go back to pending.
    ///
    /// # Errors
    /// Database failures.
    pub async fn recover_leased(&mut self) -> Result<Vec<WorkItem>, StoreError> {
        self.counts = None;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE work_items SET state = 'failed' \
             WHERE job_id = ? AND state = 'leased' AND effects_started = 1 \
             RETURNING {ITEM_COLUMNS}"
        )))
        .bind(&self.id)
        .fetch_all(&mut *self.tx)
        .await?;
        sqlx::query(
            "UPDATE work_items SET state = 'pending', not_before_ms = 0 \
             WHERE job_id = ? AND state = 'leased'",
        )
        .bind(&self.id)
        .execute(&mut *self.tx)
        .await?;
        rows.iter().map(item_from_row).collect()
    }

    /// Append a page result. Returns its sequence number.
    ///
    /// # Errors
    /// Database, serialization or sealing failures.
    pub async fn put_result(
        &mut self,
        item_seq: u64,
        url: &str,
        body: &Value,
        now: OffsetDateTime,
        zdr_ttl: Duration,
    ) -> Result<u64, StoreError> {
        let plain = serde_json::to_vec(body)?;
        let size = int(plain.len());
        let seq: i64 = sqlx::query_scalar(
            "UPDATE job_extra SET results = results + 1, bytes = bytes + ? \
             WHERE job_id = ? RETURNING results - 1",
        )
        .bind(size)
        .bind(&self.id)
        .fetch_one(&mut *self.tx)
        .await?;
        let seq = u64::try_from(seq).unwrap_or(0);
        let stored = if self.zdr {
            self.keys.seal(self.job_id, &result_label(seq), &plain)?
        } else {
            plain
        };
        sqlx::query("INSERT INTO job_results VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(&self.id)
            .bind(int(seq))
            .bind(int(item_seq))
            .bind(url)
            .bind(stored)
            .bind(size)
            .bind(now.unix_timestamp())
            .bind(self.zdr.then(|| (now + zdr_ttl).unix_timestamp()))
            .execute(&mut *self.tx)
            .await?;
        Ok(seq)
    }

    /// Bytes of results this job has stored.
    ///
    /// # Errors
    /// Database failures.
    pub async fn bytes(&mut self) -> Result<u64, StoreError> {
        let bytes: i64 = sqlx::query_scalar("SELECT bytes FROM job_extra WHERE job_id = ?")
            .bind(&self.id)
            .fetch_one(&mut *self.tx)
            .await?;
        Ok(u64::try_from(bytes).unwrap_or(0))
    }

    /// Record a page that produced no result.
    ///
    /// # Errors
    /// Database failures.
    pub async fn put_error(
        &mut self,
        url: &str,
        code: &str,
        error: &str,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO job_errors VALUES (?, ?, ?, ?, ?, ?)")
            .bind(uuid::Uuid::now_v7().to_string())
            .bind(&self.id)
            .bind(now.unix_timestamp())
            .bind(url)
            .bind(code)
            .bind(error)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// How far the job got (see [`Stage`]), and the URL the start page redirected to.
    ///
    /// # Errors
    /// Database failures.
    pub async fn progress(&mut self) -> Result<(Stage, Option<String>), StoreError> {
        let row = sqlx::query("SELECT stage, rebase FROM job_extra WHERE job_id = ?")
            .bind(&self.id)
            .fetch_one(&mut *self.tx)
            .await?;
        Ok((
            match row.try_get::<i64, _>("stage")? {
                0 => Stage::New,
                1 => Stage::Started,
                _ => Stage::Seeded,
            },
            row.try_get("rebase")?,
        ))
    }

    /// Record progress.
    ///
    /// # Errors
    /// Database failures.
    pub async fn set_stage(&mut self, stage: Stage) -> Result<(), StoreError> {
        sqlx::query("UPDATE job_extra SET stage = ? WHERE job_id = ?")
            .bind(match stage {
                Stage::New => 0,
                Stage::Started => 1,
                Stage::Seeded => 2,
            })
            .bind(&self.id)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Record the URL the start page redirected to.
    ///
    /// # Errors
    /// Database failures.
    pub async fn set_rebase(&mut self, url: &str) -> Result<(), StoreError> {
        sqlx::query("UPDATE job_extra SET rebase = ? WHERE job_id = ?")
            .bind(url)
            .bind(&self.id)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Queue a webhook event, if the job has a webhook subscribed to it. Page content is left
    /// out for zero-data-retention jobs; the receiver polls for it.
    ///
    /// # Errors
    /// Database or serialization failures.
    pub async fn emit(
        &mut self,
        event: &str,
        success: bool,
        data: Value,
        error: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let Some(hook) = &self.webhook else {
            return Ok(());
        };
        if !hook.events.is_empty() && !hook.events.iter().any(|e| e == event) {
            return Ok(());
        }
        let delivery = uuid::Uuid::now_v7().to_string();
        let mut body = json!({
            "success": success,
            "type": format!("{}.{event}", self.kind.as_str()),
            "id": self.id,
            "webhookId": delivery,
            "data": if self.zdr { json!([]) } else { data },
            "metadata": hook.metadata,
            "timestamp": now
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
        });
        if let Some(error) = error {
            body["error"] = json!(error);
        }
        sqlx::query(
            "INSERT INTO webhook_outbox \
             (id, job_id, url, headers, body, state, attempts, next_at, created_at) \
             VALUES (?, ?, ?, ?, ?, 'pending', 0, ?, ?)",
        )
        .bind(&delivery)
        .bind(&self.id)
        .bind(&hook.url)
        .bind(serde_json::to_string(&hook.headers)?)
        .bind(body.to_string())
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Move the job to a terminal state. Results stay retrievable for `retention` from now.
    ///
    /// # Errors
    /// A non-terminal `state`, [`StoreError::LeaseLost`], or database failures.
    pub async fn finish(
        &mut self,
        state: JobState,
        error: Option<(&str, &str)>,
        now: OffsetDateTime,
        retention: Duration,
    ) -> Result<(), StoreError> {
        if !state.is_terminal() {
            return Err(StoreError::InvalidJob(format!(
                "finish requires a terminal state, got {}",
                state.as_str()
            )));
        }
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = ?, completed_at = ?, updated_at = ?, expires_at = ?, \
                    completed = (SELECT results FROM job_extra WHERE job_id = jobs.id), \
                    lease_until = 0, leased_by = NULL \
             WHERE id = ? AND state NOT IN {TERMINAL}"
        )))
        .bind(state.as_str())
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind((now + retention).unix_timestamp())
        .bind(&self.id)
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::LeaseLost);
        }
        if let Some((code, message)) = error {
            sqlx::query("UPDATE job_extra SET error_code = ?, error = ? WHERE job_id = ?")
                .bind(code)
                .bind(message)
                .bind(&self.id)
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }
}
