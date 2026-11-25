//! Search records (so feedback can be checked against them) and feedback on finished work.
//!
//! Callers keep zero-data-retention searches out of both tables.

use fc_core::{JobId, PrincipalId};
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    principal TEXT NOT NULL,
    query TEXT NOT NULL,
    web INTEGER NOT NULL,
    news INTEGER NOT NULL,
    images INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS search_jobs_expiry ON search_jobs (expires_at);
CREATE TABLE IF NOT EXISTS search_feedback (
    id TEXT PRIMARY KEY NOT NULL,
    principal TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    job_id TEXT NOT NULL,
    rating TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    UNIQUE (principal, endpoint, job_id)
);
CREATE INDEX IF NOT EXISTS search_feedback_expiry ON search_feedback (expires_at);
";

/// A finished search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRecord {
    pub id: JobId,
    pub query: String,
    /// How many results each group returned.
    pub web: usize,
    pub news: usize,
    pub images: usize,
}

/// Feedback on a finished job.
#[derive(Debug, Clone, PartialEq)]
pub struct NewFeedback {
    /// `search`, `scrape`, `parse` or `map`.
    pub endpoint: &'static str,
    pub job_id: JobId,
    pub rating: String,
    pub payload: serde_json::Value,
}

/// The stored feedback's ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedFeedback {
    pub id: JobId,
    /// The job already had feedback, which was kept; this submission was not stored.
    pub already_submitted: bool,
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl Store {
    /// Record a finished search.
    ///
    /// # Errors
    /// Database failures.
    pub async fn put_search(
        &self,
        principal: &PrincipalId,
        record: &SearchRecord,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO search_jobs (id, principal, query, web, news, images, created_at, \
             expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(record.id.to_string())
        .bind(principal.as_str())
        .bind(&record.query)
        .bind(count(record.web))
        .bind(count(record.news))
        .bind(count(record.images))
        .bind(created_at.unix_timestamp())
        .bind(expires_at.unix_timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A search owned by `principal` that has not expired at `now`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn get_search(
        &self,
        id: JobId,
        principal: &PrincipalId,
        now: OffsetDateTime,
    ) -> Result<Option<SearchRecord>, StoreError> {
        let row = sqlx::query(
            "SELECT query, web, news, images FROM search_jobs \
             WHERE id = ? AND principal = ? AND expires_at > ?",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .bind(now.unix_timestamp())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let get = |name: &str| -> Result<usize, StoreError> {
            Ok(usize::try_from(row.try_get::<i64, _>(name)?).unwrap_or(0))
        };
        Ok(Some(SearchRecord {
            id,
            query: row.try_get("query")?,
            web: get("web")?,
            news: get("news")?,
            images: get("images")?,
        }))
    }

    /// Store feedback; the first submission per principal, endpoint and job wins.
    ///
    /// # Errors
    /// Database failures.
    pub async fn put_feedback(
        &self,
        principal: &PrincipalId,
        feedback: &NewFeedback,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<RecordedFeedback, StoreError> {
        let id = JobId::new();
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO search_feedback (id, principal, endpoint, job_id, rating, payload, created_at, \
             expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (principal, endpoint, job_id) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .bind(feedback.endpoint)
        .bind(feedback.job_id.to_string())
        .bind(&feedback.rating)
        .bind(feedback.payload.to_string())
        .bind(created_at.unix_timestamp())
        .bind(expires_at.unix_timestamp())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let stored: String = sqlx::query(
            "SELECT id FROM search_feedback WHERE principal = ? AND endpoint = ? AND job_id = ?",
        )
        .bind(principal.as_str())
        .bind(feedback.endpoint)
        .bind(feedback.job_id.to_string())
        .fetch_one(&mut *tx)
        .await?
        .try_get("id")?;
        tx.commit().await?;
        Ok(RecordedFeedback {
            id: stored
                .parse()
                .map_err(|_| StoreError::InvalidJob("feedback ID".into()))?,
            already_submitted: inserted == 0,
        })
    }

    /// The stored feedback on a job: rating and payload.
    ///
    /// # Errors
    /// Database or deserialization failures.
    pub async fn get_feedback(
        &self,
        principal: &PrincipalId,
        endpoint: &str,
        job_id: JobId,
    ) -> Result<Option<(String, serde_json::Value)>, StoreError> {
        let row = sqlx::query(
            "SELECT rating, payload FROM search_feedback \
             WHERE principal = ? AND endpoint = ? AND job_id = ?",
        )
        .bind(principal.as_str())
        .bind(endpoint)
        .bind(job_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let payload: String = row.try_get("payload")?;
        Ok(Some((
            row.try_get("rating")?,
            serde_json::from_str(&payload)?,
        )))
    }

    /// Delete search records and feedback that expired at or before `now`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired_search(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        let mut removed = 0;
        for statement in [
            "DELETE FROM search_jobs WHERE expires_at <= ?",
            "DELETE FROM search_feedback WHERE expires_at <= ?",
        ] {
            removed += sqlx::query(statement)
                .bind(now.unix_timestamp())
                .execute(&self.pool)
                .await?
                .rows_affected();
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    #[tokio::test]
    async fn records_belong_to_their_principal_and_expire() {
        let store = Store::in_memory().await.unwrap();
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        let now = OffsetDateTime::now_utc();
        let record = SearchRecord {
            id: JobId::new(),
            query: "q".into(),
            web: 2,
            news: 1,
            images: 0,
        };
        let expires = now + Duration::HOUR;
        store
            .put_search(&alice, &record, now, expires)
            .await
            .unwrap();
        assert_eq!(
            store.get_search(record.id, &alice, now).await.unwrap(),
            Some(record.clone())
        );
        assert_eq!(store.get_search(record.id, &bob, now).await.unwrap(), None);
        assert_eq!(
            store.get_search(record.id, &alice, expires).await.unwrap(),
            None
        );

        let feedback = |rating: &str| NewFeedback {
            endpoint: "search",
            job_id: record.id,
            rating: rating.into(),
            payload: serde_json::json!({"rating": rating}),
        };
        let first = store
            .put_feedback(&alice, &feedback("good"), now, expires)
            .await
            .unwrap();
        let second = store
            .put_feedback(&alice, &feedback("bad"), now, expires)
            .await
            .unwrap();
        assert!(!first.already_submitted && second.already_submitted);
        assert_eq!(first.id, second.id);
        let (rating, _) = store
            .get_feedback(&alice, "search", record.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rating, "good", "the first submission wins");
        assert_eq!(
            store.get_feedback(&bob, "search", record.id).await.unwrap(),
            None
        );

        assert_eq!(store.purge_expired_search(now).await.unwrap(), 0);
        assert_eq!(store.purge_expired_search(expires).await.unwrap(), 2);
        assert_eq!(
            store
                .get_feedback(&alice, "search", record.id)
                .await
                .unwrap(),
            None
        );
    }
}
