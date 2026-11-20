//! SQLite persistence (via sqlx). This phase stores finished scrape results so they can be
//! fetched again by job ID; later milestones add async jobs, the cache and change history.
//!
//! Every row is owned by a principal. Lookups take the caller's principal and return `None` for
//! both unknown IDs and IDs owned by someone else, so callers can't probe for existence.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use fc_core::{JobId, PrincipalId};
use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use time::OffsetDateTime;

/// Storage failure.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("stored JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("could not create database directory: {0}")]
    Io(#[from] std::io::Error),
}

/// A stored scrape job.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredScrape {
    /// The wire document, or `None` for a zero-data-retention record (ID and flag only).
    pub document: Option<Value>,
    pub zero_data_retention: bool,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

/// Handle to the database. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS scrape_jobs (
    id          TEXT PRIMARY KEY NOT NULL,
    principal   TEXT NOT NULL,
    zdr         INTEGER NOT NULL,
    document    TEXT,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS scrape_jobs_expires ON scrape_jobs (expires_at);
";

impl Store {
    /// Open (creating if needed) the database at a `sqlite://path` URL, in WAL mode.
    ///
    /// # Errors
    /// If the directory or database can't be created or the schema can't be applied.
    pub async fn open(database_url: &str) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        if let Some(parent) = options
            .get_filename()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await?;
        Self::init(pool).await
    }

    /// Open a database file at `path`.
    ///
    /// # Errors
    /// As [`Store::open`].
    pub async fn open_path(path: &Path) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await?;
        Self::init(pool).await
    }

    /// A private in-memory database (tests, and the in-process CLI).
    ///
    /// # Errors
    /// If the schema can't be applied.
    pub async fn in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?;
        // One connection: each in-memory connection is its own database.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::init(pool).await
    }

    async fn init(pool: SqlitePool) -> Result<Self, StoreError> {
        for statement in SCHEMA.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query(statement).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    /// Whether the database answers a trivial query (readiness probe).
    pub async fn is_ready(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    /// Record a finished scrape. `document` is `None` for a ZDR scrape: only the ID, owner and
    /// flag are kept (no URL, no content).
    ///
    /// # Errors
    /// Database or serialization failures.
    pub async fn put_scrape(
        &self,
        id: JobId,
        principal: &PrincipalId,
        document: Option<&Value>,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let text = document.map(serde_json::to_string).transpose()?;
        sqlx::query(
            "INSERT INTO scrape_jobs (id, principal, zdr, document, created_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .bind(i64::from(document.is_none()))
        .bind(text)
        .bind(created_at.unix_timestamp())
        .bind(expires_at.unix_timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch a scrape owned by `principal` that has not expired at `now`.
    ///
    /// # Errors
    /// Database or deserialization failures.
    pub async fn get_scrape(
        &self,
        id: JobId,
        principal: &PrincipalId,
        now: OffsetDateTime,
    ) -> Result<Option<StoredScrape>, StoreError> {
        let row = sqlx::query(
            "SELECT zdr, document, created_at, expires_at FROM scrape_jobs \
             WHERE id = ? AND principal = ? AND expires_at > ?",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .bind(now.unix_timestamp())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let document: Option<String> = row.try_get("document")?;
        let ts = |name: &str| -> Result<OffsetDateTime, StoreError> {
            let secs: i64 = row.try_get(name)?;
            Ok(OffsetDateTime::from_unix_timestamp(secs).unwrap_or(OffsetDateTime::UNIX_EPOCH))
        };
        Ok(Some(StoredScrape {
            document: document.as_deref().map(serde_json::from_str).transpose()?,
            zero_data_retention: row.try_get::<i64, _>("zdr")? != 0,
            created_at: ts("created_at")?,
            expires_at: ts("expires_at")?,
        }))
    }

    /// Delete rows that expired at or before `now`. Returns how many were removed.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        let result = sqlx::query("DELETE FROM scrape_jobs WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(secs).unwrap()
    }

    #[tokio::test]
    async fn ownership_expiry_and_zdr_records() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let id = JobId::new();
        let doc = json!({"markdown": "# hi"});
        store
            .put_scrape(id, &alice, Some(&doc), t(100), t(200))
            .await
            .unwrap();

        let got = store.get_scrape(id, &alice, t(150)).await.unwrap().unwrap();
        assert_eq!(got.document, Some(doc));
        assert!(!got.zero_data_retention);
        // Someone else's ID and an unknown ID are indistinguishable.
        assert_eq!(store.get_scrape(id, &bob, t(150)).await.unwrap(), None);
        assert_eq!(
            store
                .get_scrape(JobId::new(), &alice, t(150))
                .await
                .unwrap(),
            None
        );
        // Expired.
        assert_eq!(store.get_scrape(id, &alice, t(200)).await.unwrap(), None);

        let zdr = JobId::new();
        store
            .put_scrape(zdr, &alice, None, t(100), t(200))
            .await
            .unwrap();
        let rec = store
            .get_scrape(zdr, &alice, t(150))
            .await
            .unwrap()
            .unwrap();
        assert!(rec.zero_data_retention && rec.document.is_none());

        assert_eq!(store.purge_expired(t(200)).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn file_database_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/nested/f.db", dir.path().display());
        let id = JobId::new();
        let p = PrincipalId::local();
        {
            let store = Store::open(&url).await.unwrap();
            assert!(store.is_ready().await);
            store
                .put_scrape(id, &p, Some(&json!({"a": 1})), t(1), t(1000))
                .await
                .unwrap();
        }
        let store = Store::open(&url).await.unwrap();
        assert!(store.get_scrape(id, &p, t(5)).await.unwrap().is_some());
    }
}
