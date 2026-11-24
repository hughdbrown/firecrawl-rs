//! Durable, leased job rows (async crawl / batch scrape / extract / agent). Jobs are created and
//! leased in [`crate::work`].
//!
//! Every job row is owned by a principal and lookups take the caller's principal, returning `None`
//! for both unknown IDs and IDs owned by someone else, so a caller can't probe for existence or
//! read another principal's job.
//!
//! A lease carries an expiry on the injected clock, so a crashed worker's job lapses and is
//! reclaimable. A terminal job is never leased or cancelled again.

use std::time::Duration;

use fc_core::{Job, JobId, JobKind, JobState, Lease, PrincipalId};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::work::TERMINAL;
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

pub(crate) fn job_from_row(row: SqliteRow) -> Result<Job, StoreError> {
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
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE jobs SET state = ?, completed_at = ?, updated_at = ?, \
             lease_until = 0, leased_by = NULL \
             WHERE id = ? AND principal = ? AND state NOT IN {TERMINAL}"
        )))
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

    /// Delete jobs that expired at or before `now`. Returns how many were removed.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired_jobs(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        self.forget_expired_keys(now).await?;
        let removed = sqlx::query("DELETE FROM jobs WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?
            .rows_affected();
        self.purge_work(now).await?;
        Ok(removed)
    }
}
