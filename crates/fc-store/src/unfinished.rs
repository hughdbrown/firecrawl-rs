//! Totals of unfinished jobs, for operators.

use time::OffsetDateTime;

use crate::{Store, StoreError};

/// Unfinished jobs across all principals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnfinishedJobs {
    pub queued: u64,
    pub running: u64,
}

impl Store {
    /// Count the unfinished, unexpired jobs of every principal.
    ///
    /// # Errors
    /// Database failures.
    pub async fn unfinished_jobs(&self, now: OffsetDateTime) -> Result<UnfinishedJobs, StoreError> {
        let (queued, running): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(state = 'queued'), 0), COALESCE(SUM(state = 'running'), 0) \
             FROM jobs WHERE state IN ('queued', 'running') AND expires_at > ?",
        )
        .bind(now.unix_timestamp())
        .fetch_one(&self.pool)
        .await?;
        Ok(UnfinishedJobs {
            queued: u64::try_from(queued).unwrap_or(0),
            running: u64::try_from(running).unwrap_or(0),
        })
    }
}
