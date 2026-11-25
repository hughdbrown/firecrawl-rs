//! SQLite persistence (via sqlx): finished scrape results (fetchable again by job ID), the
//! reusable source cache and change-tracking history (storage classes 1 and 3), the principal-scoped
//! URL inventory, artifact metadata, and the durable leased job lifecycle (async crawl / batch /
//! extract / agent).
//!
//! Every row is owned by a principal. Lookups take the caller's principal and return `None` for
//! both unknown IDs and IDs owned by someone else, so callers can't probe for existence.

mod interact;
mod jobs;
mod operator;
mod past_urls;
mod sealed;
mod search;
mod source_cache;
mod tools;
mod unfinished;
mod work;

pub use interact::{InteractRecord, ReplaySealer};
pub use past_urls::KnownUrl;
pub use search::{NewFeedback, RecordedFeedback, SearchRecord};
pub use source_cache::{CachedSource, ContentSnapshot};
pub use tools::ToolRequest;
pub use unfinished::UnfinishedJobs;
pub use work::{
    Aliased, Created, Delivery, Enqueued, Fence, Idempotency, JobCounts, JobError, JobLimits,
    JobView, NewJob, NewWork, PageRead, Stage, StoredWebhook, WorkItem, WorkState, WorkTx,
};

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
    #[error("unknown table `{0}` (internal invariant)")]
    UnknownTable(String),
    #[error("invalid job state or field: {0}")]
    InvalidJob(String),
    /// The caller's lease lapsed, the job was cancelled, or another worker took it over.
    #[error("the job lease is no longer held")]
    LeaseLost,
    /// The in-memory key of a zero-data-retention job is gone (the process restarted).
    #[error("the encryption key of this zero-data-retention job is gone")]
    KeyLost,
    #[error("sealing a zero-data-retention payload failed")]
    Seal,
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
    /// Keys of zero-data-retention jobs. Memory only, never persisted.
    keys: sealed::KeyRing,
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
CREATE TABLE IF NOT EXISTS artifacts (
    id           TEXT PRIMARY KEY NOT NULL,
    principal    TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size         INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS artifacts_expires ON artifacts (expires_at);
";

/// Metadata of a stored artifact (storage class 4: screenshots, PDFs, media).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactMeta {
    pub id: JobId,
    pub principal: PrincipalId,
    pub content_type: String,
    pub size: u64,
    pub expires_at: OffsetDateTime,
}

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
        for statement in [
            SCHEMA,
            past_urls::SCHEMA,
            source_cache::SCHEMA,
            jobs::SCHEMA,
            work::SCHEMA,
            search::SCHEMA,
            tools::SCHEMA,
            interact::SCHEMA,
        ]
        .into_iter()
        .flat_map(|schema| schema.split(';'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        {
            sqlx::query(statement).execute(&pool).await?;
        }
        for statement in operator::SCHEMA
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sqlx::query(statement).execute(&pool).await?;
        }
        Ok(Self {
            pool,
            keys: sealed::KeyRing::default(),
        })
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

    /// Delete scrape rows that expired at or before `now`. Returns how many were removed.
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

    /// Store an artifact: the bytes go to `blob_dir/<id>` (the ID is an opaque UUID, never a
    /// caller-supplied name) and the metadata to the database.
    ///
    /// # Errors
    /// Filesystem or database failures.
    pub async fn put_artifact(
        &self,
        blob_dir: &Path,
        principal: &PrincipalId,
        content_type: &str,
        bytes: &[u8],
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<JobId, StoreError> {
        let id = JobId::new();
        tokio::fs::create_dir_all(blob_dir).await?;
        tokio::fs::write(blob_dir.join(id.to_string()), bytes).await?;
        self.record_artifact(
            id,
            principal,
            content_type,
            bytes.len() as u64,
            created_at,
            expires_at,
        )
        .await?;
        Ok(id)
    }

    /// [`Store::put_artifact`] for a file, which is copied without being loaded into memory.
    ///
    /// # Errors
    /// Filesystem or database failures.
    pub async fn put_artifact_file(
        &self,
        blob_dir: &Path,
        principal: &PrincipalId,
        content_type: &str,
        path: &Path,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<JobId, StoreError> {
        let id = JobId::new();
        tokio::fs::create_dir_all(blob_dir).await?;
        let size = tokio::fs::copy(path, blob_dir.join(id.to_string())).await?;
        self.record_artifact(id, principal, content_type, size, created_at, expires_at)
            .await?;
        Ok(id)
    }

    async fn record_artifact(
        &self,
        id: JobId,
        principal: &PrincipalId,
        content_type: &str,
        size: u64,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO artifacts (id, principal, content_type, size, created_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(principal.as_str())
        .bind(content_type)
        .bind(i64::try_from(size).unwrap_or(i64::MAX))
        .bind(created_at.unix_timestamp())
        .bind(expires_at.unix_timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Metadata of an unexpired artifact, whoever owns it. Callers must authorize the request
    /// (owner check or signed URL) before serving the bytes.
    ///
    /// # Errors
    /// Database failures.
    pub async fn artifact_meta(
        &self,
        id: JobId,
        now: OffsetDateTime,
    ) -> Result<Option<ArtifactMeta>, StoreError> {
        let row = sqlx::query(
            "SELECT principal, content_type, size, expires_at FROM artifacts \
             WHERE id = ? AND expires_at > ?",
        )
        .bind(id.to_string())
        .bind(now.unix_timestamp())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(ArtifactMeta {
            id,
            principal: PrincipalId::new(row.try_get::<String, _>("principal")?),
            content_type: row.try_get("content_type")?,
            size: u64::try_from(row.try_get::<i64, _>("size")?).unwrap_or(0),
            expires_at: OffsetDateTime::from_unix_timestamp(row.try_get("expires_at")?)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        }))
    }

    /// Open an artifact for streaming.
    ///
    /// # Errors
    /// Filesystem failures (including a missing blob).
    pub async fn artifact_file(
        &self,
        blob_dir: &Path,
        id: JobId,
    ) -> Result<tokio::fs::File, StoreError> {
        Ok(tokio::fs::File::open(blob_dir.join(id.to_string())).await?)
    }

    /// Delete artifacts that expired at or before `now`, rows and blobs. Returns how many.
    ///
    /// # Errors
    /// Database failures. A blob that is already gone is not an error.
    pub async fn purge_expired_artifacts(
        &self,
        blob_dir: &Path,
        now: OffsetDateTime,
    ) -> Result<u64, StoreError> {
        let rows = sqlx::query("SELECT id FROM artifacts WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .fetch_all(&self.pool)
            .await?;
        let mut removed = 0;
        for row in rows {
            let id: String = row.try_get("id")?;
            // IDs come from our own table, but only ever join a UUID-shaped name to the path.
            if id.parse::<JobId>().is_ok() {
                let _ = tokio::fs::remove_file(blob_dir.join(&id)).await;
            }
            sqlx::query("DELETE FROM artifacts WHERE id = ?")
                .bind(&id)
                .execute(&self.pool)
                .await?;
            removed += 1;
        }
        Ok(removed)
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
    async fn artifacts_round_trip_and_expire_with_their_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let id = store
            .put_artifact(
                dir.path(),
                &alice,
                "image/png",
                b"png-bytes",
                t(100),
                t(200),
            )
            .await
            .unwrap();
        let meta = store.artifact_meta(id, t(150)).await.unwrap().unwrap();
        assert_eq!(meta.principal, alice);
        assert_eq!(meta.content_type, "image/png");
        assert_eq!(meta.size, 9);
        let mut bytes = Vec::new();
        let mut file = store.artifact_file(dir.path(), id).await.unwrap();
        tokio::io::AsyncReadExt::read_to_end(&mut file, &mut bytes)
            .await
            .unwrap();
        assert_eq!(bytes, b"png-bytes");
        // The blob's file name is the opaque ID, nothing caller-controlled.
        assert!(dir.path().join(id.to_string()).exists());

        assert_eq!(store.artifact_meta(id, t(200)).await.unwrap(), None);
        assert_eq!(
            store
                .purge_expired_artifacts(dir.path(), t(150))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .purge_expired_artifacts(dir.path(), t(200))
                .await
                .unwrap(),
            1
        );
        assert!(!dir.path().join(id.to_string()).exists());
        assert_eq!(store.artifact_meta(id, t(150)).await.unwrap(), None);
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

    #[tokio::test]
    async fn source_cache_round_trips_expires_and_isolates_owners() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let source = CachedSource {
            body: b"<html>hi</html>".to_vec(),
            final_url: "https://example.com/page".into(),
            status: 200,
            content_type: Some("text/html".into()),
            warnings: vec!["w1".into()],
            created_at: t(100),
        };
        store
            .put_cached_source(&alice, "key-a", &source, t(200), 10)
            .await
            .unwrap();
        let got = store
            .cached_source(&alice, "key-a", t(150))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, source);
        // Foreign principal and unknown key look like a miss.
        assert_eq!(
            store.cached_source(&bob, "key-a", t(150)).await.unwrap(),
            None
        );
        assert_eq!(
            store.cached_source(&alice, "other", t(150)).await.unwrap(),
            None
        );
        // Expired at `expires_at`, replaced on re-store, then purged.
        assert_eq!(
            store.cached_source(&alice, "key-a", t(200)).await.unwrap(),
            None
        );
        let mut fresh = source.clone();
        fresh.body = b"<html>new</html>".to_vec();
        fresh.created_at = t(150);
        store
            .put_cached_source(&alice, "key-a", &fresh, t(250), 10)
            .await
            .unwrap();
        assert_eq!(
            store
                .cached_source(&alice, "key-a", t(200))
                .await
                .unwrap()
                .unwrap(),
            fresh
        );
        assert_eq!(store.purge_expired_cache(t(300)).await.unwrap(), 1);
        assert_eq!(
            store.cached_source(&alice, "key-a", t(200)).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn source_cache_is_bounded_per_principal() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let source = |n: i64| CachedSource {
            body: format!("<html>{n}</html>").into_bytes(),
            final_url: format!("https://example.com/{n}"),
            status: 200,
            content_type: None,
            warnings: Vec::new(),
            created_at: t(n),
        };
        for n in 0..5 {
            store
                .put_cached_source(&alice, &format!("k{n}"), &source(100 + n), t(900), 2)
                .await
                .unwrap();
        }
        // Only the two newest keys survive for alice; bob is untouched by her bound.
        assert_eq!(
            store.cached_source(&alice, "k0", t(150)).await.unwrap(),
            None
        );
        assert!(
            store
                .cached_source(&alice, "k3", t(150))
                .await
                .unwrap()
                .is_some()
        );
        store
            .put_cached_source(&bob, "k0", &source(100), t(900), 2)
            .await
            .unwrap();
        assert!(
            store
                .cached_source(&bob, "k0", t(150))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn change_history_replaces_snapshots_and_is_bounded() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let snap = |md: &str, at: i64| ContentSnapshot {
            content_hash: format!("hash-{md}"),
            markdown: md.into(),
            scraped_at: t(at),
        };
        store
            .record_snapshot(&alice, "https://example.com/a", "", &snap("old", 100), 10)
            .await
            .unwrap();
        store
            .record_snapshot(&alice, "https://example.com/a", "", &snap("new", 200), 10)
            .await
            .unwrap();
        let latest = store
            .previous_snapshot(&alice, "https://example.com/a", "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.markdown, "new");
        assert_eq!(latest.scraped_at, t(200));
        // A different tag is a separate namespace; snapshots never expire.
        assert_eq!(
            store
                .previous_snapshot(&alice, "https://example.com/a", "pricing")
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .previous_snapshot(&alice, "https://example.com/a", "")
                .await
                .unwrap()
                .is_some()
        );
        for n in 0..4 {
            store
                .record_snapshot(
                    &alice,
                    &format!("https://example.com/{n}"),
                    "",
                    &snap("m", 100),
                    2,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            store
                .previous_snapshot(&alice, "https://example.com/a", "")
                .await
                .unwrap(),
            None,
            "the oldest snapshot is evicted by the per-principal bound"
        );
        assert!(
            store
                .previous_snapshot(&alice, "https://example.com/3", "")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .previous_snapshot(&PrincipalId::new("bob"), "https://example.com/3", "")
                .await
                .unwrap(),
            None
        );
    }
}
