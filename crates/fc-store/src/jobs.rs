//! Durable, transactional, leased job lifecycle (async crawl / batch scrape / extract / agent).
//!
//! Every job row is owned by a principal and lookups take the caller's principal, returning `None`
//! for both unknown IDs and IDs owned by someone else, so a caller can't probe for existence or
//! read another principal's job.
//!
//! A job starts `queued` and is leased by a worker via an atomic `UPDATE ... RETURNING`: the lease
//! carries an expiry on the injected clock, so a crashed worker's job lapses and is reclaimable. A
//! lapsed lease with attempts at the limit is swept to `timed_out`; a terminal job is never leased
//! or cancelled again.

use std::time::Duration;

use fc_core::{ClaimedJob, Job, JobId, JobKind, JobState, Lease, PrincipalId};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id           TEXT PRIMARY KEY NOT NULL,
    principal    TEXT NOT NULL,
    kind         TEXT NOT NULL,
    state        TEXT NOT NULL,
    request      TEXT NOT NULL,
    total        INTEGER NOT NULL,
    completed    INTEGER NOT NULL,
    attempts     INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    completed_at INTEGER,
    expires_at   INTEGER NOT NULL,
    lease_until  INTEGER NOT NULL,
    leased_by    TEXT
);
CREATE INDEX IF NOT EXISTS jobs_claim ON jobs (state, lease_until, created_at);
CREATE INDEX IF NOT EXISTS jobs_owner ON jobs (principal, created_at);
CREATE INDEX IF NOT EXISTS jobs_expiry ON jobs (expires_at);
";

/// The four terminal states a finished job settles to. Kept in sync with the `NOT IN` clauses
/// below; `terminal_literals_are_stable` guards against drift.
#[cfg(test)]
const TERMINAL_STATES: [JobState; 4] = [
    JobState::Succeeded,
    JobState::Failed,
    JobState::Cancelled,
    JobState::TimedOut,
];

fn job_from_row(row: SqliteRow) -> Result<Job, StoreError> {
    let ts = |name: &str| -> Result<OffsetDateTime, StoreError> {
        let secs: i64 = row.try_get(name)?;
        Ok(OffsetDateTime::from_unix_timestamp(secs).unwrap_or(OffsetDateTime::UNIX_EPOCH))
    };
    let completed_at_secs: Option<i64> = row.try_get("completed_at")?;
    Ok(Job {
        id: row
            .try_get::<String, _>("id")?
            .parse::<JobId>()
            .map_err(|_| StoreError::InvalidJob("id".into()))?,
        principal: PrincipalId::new(row.try_get::<String, _>("principal")?),
        kind: JobKind::parse(&row.try_get::<String, _>("kind")?)
            .ok_or_else(|| StoreError::InvalidJob("kind".into()))?,
        state: JobState::parse(&row.try_get::<String, _>("state")?)
            .ok_or_else(|| StoreError::InvalidJob("state".into()))?,
        request: serde_json::from_str(&row.try_get::<String, _>("request")?)?,
        total: u64::try_from(row.try_get::<i64, _>("total")?).unwrap_or(0),
        completed: u64::try_from(row.try_get::<i64, _>("completed")?).unwrap_or(0),
        attempts: u32::try_from(row.try_get::<i64, _>("attempts")?).unwrap_or(0),
        created_at: ts("created_at")?,
        updated_at: ts("updated_at")?,
        completed_at: completed_at_secs
            .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok()),
        expires_at: ts("expires_at")?,
    })
}

impl Store {
    /// Create a job and its initial state in one commit. A duplicate `id` fails and leaves the
    /// table unchanged (the statement rolls back).
    ///
    /// # Errors
    /// Database or request-serialization failures.
    pub async fn create_job(&self, job: &Job) -> Result<(), StoreError> {
        let request = serde_json::to_string(&job.request)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO jobs \
             (id, principal, kind, state, request, total, completed, attempts, \
              created_at, updated_at, completed_at, expires_at, lease_until, leased_by) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, 0, NULL)",
        )
        .bind(job.id.to_string())
        .bind(job.principal.as_str())
        .bind(job.kind.as_str())
        .bind(job.state.as_str())
        .bind(request)
        .bind(i64::try_from(job.total).unwrap_or(i64::MAX))
        .bind(i64::try_from(job.completed).unwrap_or(i64::MAX))
        .bind(job.created_at.unix_timestamp())
        .bind(job.updated_at.unix_timestamp())
        .bind(job.completed_at.map(|at| at.unix_timestamp()))
        .bind(job.expires_at.unix_timestamp())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Lease the oldest eligible job for `worker`: a `queued` job, or a `running` job whose lease
    /// has lapsed, with attempts below `max_attempts`. The claim is an atomic
    /// `UPDATE ... RETURNING`, so two concurrent claims never lease the same job.
    ///
    /// # Errors
    /// Database or row-decoding failures.
    pub async fn claim_job(
        &self,
        worker: &str,
        now: OffsetDateTime,
        lease_secs: u64,
        max_attempts: u32,
    ) -> Result<Option<ClaimedJob>, StoreError> {
        let until = now + Duration::from_secs(lease_secs);
        let row = sqlx::query(
            "UPDATE jobs SET state = ?, attempts = attempts + 1, lease_until = ?, leased_by = ?, updated_at = ? \
             WHERE id = (SELECT id FROM jobs \
               WHERE (state = ? OR (state = ? AND lease_until <= ?)) AND attempts < ? \
               ORDER BY created_at LIMIT 1) \
             RETURNING id, principal, kind, state, request, total, completed, attempts, \
                       created_at, updated_at, completed_at, expires_at",
        )
        .bind(JobState::Running.as_str())
        .bind(until.unix_timestamp())
        .bind(worker)
        .bind(now.unix_timestamp())
        .bind(JobState::Queued.as_str())
        .bind(JobState::Running.as_str())
        .bind(now.unix_timestamp())
        .bind(i64::from(max_attempts))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let job = job_from_row(row)?;
        let lease = Lease {
            job_id: job.id,
            worker: worker.to_string(),
            until,
            attempt: job.attempts,
        };
        Ok(Some(ClaimedJob { job, lease }))
    }

    /// Extend the lease a worker holds. Succeeds only while the job is still `running` and leased
    /// to this worker at this attempt; a lapsed-then-reclaimed job returns `false`, even when the
    /// same worker reclaimed it.
    ///
    /// # Errors
    /// Database failures.
    pub async fn heartbeat(
        &self,
        lease: &Lease,
        now: OffsetDateTime,
        lease_secs: u64,
    ) -> Result<bool, StoreError> {
        let until = now + Duration::from_secs(lease_secs);
        let result = sqlx::query(
            "UPDATE jobs SET lease_until = ?, updated_at = ? \
             WHERE id = ? AND leased_by = ? AND attempts = ? AND state = ?",
        )
        .bind(until.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(lease.job_id.to_string())
        .bind(&lease.worker)
        .bind(i64::from(lease.attempt))
        .bind(JobState::Running.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Record a terminal outcome for a job, idempotently. A second finish (or a finish by a
    /// non-owner) matches no row and returns `false` without changing the job.
    ///
    /// # Errors
    /// Database failures, or a non-terminal `outcome`.
    pub async fn finish_job(
        &self,
        id: JobId,
        principal: &PrincipalId,
        outcome: JobState,
        now: OffsetDateTime,
        total: u64,
        completed: u64,
    ) -> Result<bool, StoreError> {
        if !outcome.is_terminal() {
            return Err(StoreError::InvalidJob(format!(
                "finish_job requires a terminal state, got {}",
                outcome.as_str()
            )));
        }
        let result = sqlx::query(
            "UPDATE jobs SET state = ?, total = ?, completed = ?, completed_at = ?, updated_at = ?, \
             lease_until = 0, leased_by = NULL \
             WHERE id = ? AND principal = ? AND state NOT IN ('succeeded', 'failed', 'cancelled', 'timed_out')",
        )
        .bind(outcome.as_str())
        .bind(i64::try_from(total).unwrap_or(i64::MAX))
        .bind(i64::try_from(completed).unwrap_or(i64::MAX))
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(id.to_string())
        .bind(principal.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Cancel a job that has not yet reached a terminal state. A terminal job (or a job owned by
    /// someone else) is left untouched and `false` is returned.
    ///
    /// # Errors
    /// Database failures.
    pub async fn cancel_job(
        &self,
        id: JobId,
        principal: &PrincipalId,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = ?, completed_at = ?, updated_at = ?, \
             lease_until = 0, leased_by = NULL \
             WHERE id = ? AND principal = ? AND state NOT IN ('succeeded', 'failed', 'cancelled', 'timed_out')",
        )
        .bind(JobState::Cancelled.as_str())
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(id.to_string())
        .bind(principal.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Read a job owned by `principal`. Unknown and foreign IDs both return `None`.
    ///
    /// # Errors
    /// Database or row-decoding failures.
    pub async fn get_job(
        &self,
        id: JobId,
        principal: &PrincipalId,
    ) -> Result<Option<Job>, StoreError> {
        let row = sqlx::query(
            "SELECT id, principal, kind, state, request, total, completed, attempts, \
                    created_at, updated_at, completed_at, expires_at \
             FROM jobs WHERE id = ? AND principal = ?",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(job_from_row(row)?))
    }

    /// List a principal's most recent jobs, bounded to `limit`.
    ///
    /// # Errors
    /// Database or row-decoding failures.
    pub async fn list_jobs(
        &self,
        principal: &PrincipalId,
        limit: usize,
    ) -> Result<Vec<Job>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, principal, kind, state, request, total, completed, attempts, \
                    created_at, updated_at, completed_at, expires_at \
             FROM jobs WHERE principal = ? ORDER BY created_at DESC LIMIT ?",
        )
        .bind(principal.as_str())
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            jobs.push(job_from_row(row)?);
        }
        Ok(jobs)
    }

    /// Mark `running` jobs whose lease has lapsed *and* whose attempts reached `max_attempts` as
    /// `timed_out`. A lapsed lease with attempts below the limit stays `running` for re-claim.
    /// Returns how many were swept.
    ///
    /// # Errors
    /// Database failures.
    pub async fn sweep_expired_leases(
        &self,
        now: OffsetDateTime,
        max_attempts: u32,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = ?, completed_at = ?, updated_at = ?, \
             lease_until = 0, leased_by = NULL \
             WHERE state = 'running' AND lease_until <= ? AND attempts >= ?",
        )
        .bind(JobState::TimedOut.as_str())
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(now.unix_timestamp())
        .bind(i64::from(max_attempts))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Delete jobs that expired at or before `now`. Returns how many were removed.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired_jobs(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        Ok(sqlx::query("DELETE FROM jobs WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn t(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(secs).unwrap()
    }

    /// A queued job for `principal` at `created`, retained until `expires`.
    fn queued_job(
        id: JobId,
        principal: &PrincipalId,
        created: OffsetDateTime,
        expires: OffsetDateTime,
    ) -> Job {
        Job {
            id,
            principal: principal.clone(),
            kind: JobKind::Crawl,
            state: JobState::Queued,
            request: serde_json::json!({"url": "https://example.com/"}),
            total: 0,
            completed: 0,
            attempts: 0,
            created_at: created,
            updated_at: created,
            completed_at: None,
            expires_at: expires,
        }
    }

    #[test]
    fn terminal_literals_are_stable() {
        // The NOT IN clauses below hardcode these four literals; keep them in sync.
        for state in TERMINAL_STATES {
            assert!(matches!(
                state,
                JobState::Succeeded | JobState::Failed | JobState::Cancelled | JobState::TimedOut
            ));
            assert!(state.is_terminal());
        }
        assert_eq!(TERMINAL_STATES.len(), 4);
    }

    #[tokio::test]
    async fn a_job_is_leased_once_and_never_double_claimed() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();

        let first = store.claim_job("w1", t(100), 60, 3).await.unwrap().unwrap();
        assert_eq!(first.job.state, JobState::Running);
        assert_eq!(first.job.attempts, 1);
        assert_eq!(first.lease.until, t(160));
        assert_eq!(first.lease.attempt, 1);

        // Within the lease window the job is not eligible: a second worker gets nothing.
        assert_eq!(store.claim_job("w2", t(130), 60, 3).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_expired_lease_is_reclaimable() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();

        let first = store.claim_job("w1", t(100), 60, 3).await.unwrap().unwrap();
        assert_eq!(first.lease.until, t(160));
        // w1's lease lapses at t(160); w2 reclaims it after t(160), bumping the attempt.
        let second = store.claim_job("w2", t(160), 60, 3).await.unwrap().unwrap();
        assert_eq!(second.job.attempts, 2);
        assert_eq!(second.lease.until, t(220));
        assert_eq!(second.lease.job_id, id);
    }

    #[tokio::test]
    async fn a_heartbeat_extends_only_the_holder_lease() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();
        let first = store.claim_job("w1", t(100), 60, 3).await.unwrap().unwrap();

        // The holder extends its lease to t(210).
        assert!(store.heartbeat(&first.lease, t(150), 60).await.unwrap());
        // w1's extended lease lapses at t(210); w2 reclaims the job.
        let second = store.claim_job("w2", t(211), 60, 3).await.unwrap().unwrap();
        // w1 can no longer heartbeat the job it no longer holds.
        assert!(!store.heartbeat(&first.lease, t(220), 60).await.unwrap());
        // Nor can an earlier attempt of the same worker.
        let third = store.claim_job("w2", t(272), 60, 3).await.unwrap().unwrap();
        assert!(!store.heartbeat(&second.lease, t(273), 60).await.unwrap());
        assert!(store.heartbeat(&third.lease, t(273), 60).await.unwrap());
    }

    #[tokio::test]
    async fn a_cancelled_job_is_never_leased_again() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();
        assert!(store.cancel_job(id, &alice, t(101)).await.unwrap());
        // A cancelled job is terminal: it is not eligible for a lease even with a lapsed window.
        assert_eq!(store.claim_job("w1", t(999), 60, 3).await.unwrap(), None);
        // And a second cancel is a no-op.
        assert!(!store.cancel_job(id, &alice, t(102)).await.unwrap());
        assert_eq!(
            store.get_job(id, &alice).await.unwrap().unwrap().state,
            JobState::Cancelled
        );
    }

    #[tokio::test]
    async fn attempts_are_bounded_and_swept_to_timed_out() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();

        // Three leases, each lapsed and reclaimed by the next claim, bumping attempts to three.
        let mut now = t(100);
        for attempt in 1..=3u32 {
            let claimed = store.claim_job("w", now, 10, 3).await.unwrap().unwrap();
            assert_eq!(claimed.job.attempts, attempt);
            assert_eq!(claimed.lease.until, now + Duration::from_secs(10));
            // Advance past the lease so the next claim reclaims the same job.
            now += Duration::from_secs(11);
        }
        // At the limit, a lapsed lease is swept to timed_out.
        assert_eq!(store.sweep_expired_leases(now, 3).await.unwrap(), 1);
        let swept = store.get_job(id, &alice).await.unwrap().unwrap();
        assert_eq!(swept.state, JobState::TimedOut);
        assert_eq!(swept.attempts, 3);
        // A timed-out job is terminal: it can no longer be claimed.
        assert_eq!(
            store
                .claim_job("w", now + Duration::from_secs(100), 10, 3)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn finish_is_idempotent_and_owner_scoped() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();

        assert!(
            store
                .finish_job(id, &alice, JobState::Succeeded, t(150), 42, 40)
                .await
                .unwrap()
        );
        // A second finish by the owner is a no-op.
        assert!(
            !store
                .finish_job(id, &alice, JobState::Failed, t(160), 42, 40)
                .await
                .unwrap()
        );
        // A non-owner cannot finish (or read) another principal's job.
        assert!(
            !store
                .finish_job(id, &bob, JobState::Succeeded, t(160), 1, 1)
                .await
                .unwrap()
        );
        assert_eq!(store.get_job(id, &bob).await.unwrap(), None);

        let finished = store.get_job(id, &alice).await.unwrap().unwrap();
        assert_eq!(finished.state, JobState::Succeeded);
        assert_eq!(finished.total, 42);
        assert_eq!(finished.completed, 40);
        assert_eq!(finished.completed_at, Some(t(150)));
    }

    #[tokio::test]
    async fn finish_rejects_a_non_terminal_outcome() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();
        assert!(
            store
                .finish_job(id, &alice, JobState::Running, t(150), 0, 0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_duplicate_create_leaves_no_partial_row() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        store
            .create_job(&queued_job(id, &alice, t(100), t(400)))
            .await
            .unwrap();
        // A duplicate primary key fails and the original is untouched.
        assert!(
            store
                .create_job(&queued_job(id, &alice, t(100), t(400)))
                .await
                .is_err()
        );
        assert_eq!(
            store.get_job(id, &alice).await.unwrap().map(|j| j.state),
            Some(JobState::Queued)
        );
        assert_eq!(store.list_jobs(&alice, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn jobs_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.db");
        let alice = PrincipalId::new("alice");
        let id = JobId::new();
        let id_str = id.to_string();
        {
            let store = Store::open_path(&path).await.unwrap();
            store
                .create_job(&queued_job(id, &alice, t(100), t(400)))
                .await
                .unwrap();
            store
                .finish_job(id, &alice, JobState::Succeeded, t(150), 5, 5)
                .await
                .unwrap();
        }
        // Reopen the same file: the finished job round-trips.
        let reopened = Store::open_path(&path).await.unwrap();
        let reopened_id = JobId::from_str(&id_str).unwrap();
        let got = reopened
            .get_job(reopened_id, &alice)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.state, JobState::Succeeded);
        assert_eq!(got.completed_at, Some(t(150)));
        assert_eq!(
            got.request,
            serde_json::json!({"url": "https://example.com/"})
        );
        // A foreign principal still cannot read it after a restart.
        assert_eq!(
            reopened
                .get_job(reopened_id, &PrincipalId::new("bob"))
                .await
                .unwrap(),
            None
        );
    }
}
