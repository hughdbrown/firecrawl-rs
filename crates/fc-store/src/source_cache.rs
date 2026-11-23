//! Persistent scrape source cache (storage class 1) and change-tracking history (class 3).
//!
//! Every row is owned by a principal (or an explicit shared partition) and cache rows expire on
//! the injected clock. Change snapshots follow the pinned docs and do not expire, but they are
//! bounded per owner so history can't grow without limit.

use fc_core::PrincipalId;
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS source_cache (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    principal TEXT NOT NULL,
    cache_key TEXT NOT NULL,
    body BLOB NOT NULL,
    final_url TEXT NOT NULL,
    status INTEGER NOT NULL,
    content_type TEXT,
    warnings TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    UNIQUE (principal, cache_key)
);
CREATE INDEX IF NOT EXISTS source_cache_expiry ON source_cache (expires_at);
CREATE INDEX IF NOT EXISTS source_cache_owner ON source_cache (principal, sequence);
CREATE TABLE IF NOT EXISTS change_history (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    principal TEXT NOT NULL,
    url TEXT NOT NULL,
    tag TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    markdown TEXT NOT NULL,
    scraped_at INTEGER NOT NULL,
    UNIQUE (principal, url, tag)
);
CREATE INDEX IF NOT EXISTS change_history_owner ON change_history (principal, sequence);
";

/// A cached pre-transformation source: the bytes exactly as fetched, before any extraction or
/// privacy transformation is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedSource {
    pub body: Vec<u8>,
    /// Final URL after redirects.
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub warnings: Vec<String>,
    pub created_at: OffsetDateTime,
}

/// A stored change-tracking snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentSnapshot {
    pub content_hash: String,
    pub markdown: String,
    pub scraped_at: OffsetDateTime,
}

/// Bound a principal's cache rows to the newest `max_entries`, inside the caller's transaction.
async fn bound_owner(
    tx: &mut sqlx::SqliteConnection,
    table: &str,
    principal: &str,
    max_entries: usize,
) -> Result<(), StoreError> {
    // The table name is a caller-side constant, never caller data; sqlx only takes literal SQL.
    let sql = match table {
        "source_cache" => {
            "DELETE FROM source_cache WHERE principal = ? AND sequence NOT IN \
             (SELECT sequence FROM source_cache WHERE principal = ? ORDER BY sequence DESC LIMIT ?)"
        }
        "change_history" => {
            "DELETE FROM change_history WHERE principal = ? AND sequence NOT IN \
             (SELECT sequence FROM change_history WHERE principal = ? ORDER BY sequence DESC LIMIT ?)"
        }
        other => return Err(StoreError::UnknownTable(other.to_string())),
    };
    sqlx::query(sql)
        .bind(principal)
        .bind(principal)
        .bind(i64::try_from(max_entries).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await?;
    Ok(())
}

impl Store {
    /// Store a pre-transformation source under `(principal, cache_key)`, replacing any prior
    /// entry and retaining at most `max_entries` cache rows per principal.
    ///
    /// # Errors
    /// Database or warnings-serialization failures.
    pub async fn put_cached_source(
        &self,
        principal: &PrincipalId,
        cache_key: &str,
        source: &CachedSource,
        expires_at: OffsetDateTime,
        max_entries: usize,
    ) -> Result<(), StoreError> {
        let warnings = serde_json::to_string(&source.warnings)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM source_cache WHERE expires_at <= ?")
            .bind(source.created_at.unix_timestamp())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM source_cache WHERE principal = ? AND cache_key = ?")
            .bind(principal.as_str())
            .bind(cache_key)
            .execute(&mut *tx)
            .await?;
        if max_entries > 0 && expires_at > source.created_at {
            sqlx::query(
                "INSERT INTO source_cache \
                 (principal, cache_key, body, final_url, status, content_type, warnings, created_at, expires_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(principal.as_str())
            .bind(cache_key)
            .bind(&source.body)
            .bind(&source.final_url)
            .bind(i64::from(source.status))
            .bind(&source.content_type)
            .bind(&warnings)
            .bind(source.created_at.unix_timestamp())
            .bind(expires_at.unix_timestamp())
            .execute(&mut *tx)
            .await?;
        }
        bound_owner(&mut tx, "source_cache", principal.as_str(), max_entries).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Fetch the unexpired cached source owned by `principal` under `cache_key`.
    ///
    /// # Errors
    /// Database or warnings-deserialization failures.
    pub async fn cached_source(
        &self,
        principal: &PrincipalId,
        cache_key: &str,
        now: OffsetDateTime,
    ) -> Result<Option<CachedSource>, StoreError> {
        let row = sqlx::query(
            "SELECT body, final_url, status, content_type, warnings, created_at \
             FROM source_cache WHERE principal = ? AND cache_key = ? AND expires_at > ?",
        )
        .bind(principal.as_str())
        .bind(cache_key)
        .bind(now.unix_timestamp())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let created_at = OffsetDateTime::from_unix_timestamp(row.try_get::<i64, _>("created_at")?)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH);
        Ok(Some(CachedSource {
            body: row.try_get("body")?,
            final_url: row.try_get("final_url")?,
            status: u16::try_from(row.try_get::<i64, _>("status")?).unwrap_or(0),
            content_type: row.try_get("content_type")?,
            warnings: serde_json::from_str(&row.try_get::<String, _>("warnings")?)?,
            created_at,
        }))
    }

    /// Delete cache rows that expired at or before `now`. Returns how many were removed.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired_cache(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        Ok(
            sqlx::query("DELETE FROM source_cache WHERE expires_at <= ?")
                .bind(now.unix_timestamp())
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    /// The last stored snapshot for `(principal, url, tag)`, if any. Snapshots do not expire.
    ///
    /// # Errors
    /// Database failures.
    pub async fn previous_snapshot(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
    ) -> Result<Option<ContentSnapshot>, StoreError> {
        let row = sqlx::query(
            "SELECT content_hash, markdown, scraped_at FROM change_history \
             WHERE principal = ? AND url = ? AND tag = ?",
        )
        .bind(principal.as_str())
        .bind(url)
        .bind(tag)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(ContentSnapshot {
            content_hash: row.try_get("content_hash")?,
            markdown: row.try_get("markdown")?,
            scraped_at: OffsetDateTime::from_unix_timestamp(row.try_get::<i64, _>("scraped_at")?)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        }))
    }

    /// Record a snapshot, replacing the previous one for `(principal, url, tag)` and retaining
    /// at most `max_entries` snapshots per principal.
    ///
    /// # Errors
    /// Database failures.
    pub async fn record_snapshot(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
        snapshot: &ContentSnapshot,
        max_entries: usize,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM change_history WHERE principal = ? AND url = ? AND tag = ?")
            .bind(principal.as_str())
            .bind(url)
            .bind(tag)
            .execute(&mut *tx)
            .await?;
        if max_entries > 0 {
            sqlx::query(
                "INSERT INTO change_history (principal, url, tag, content_hash, markdown, scraped_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(principal.as_str())
            .bind(url)
            .bind(tag)
            .bind(&snapshot.content_hash)
            .bind(&snapshot.markdown)
            .bind(snapshot.scraped_at.unix_timestamp())
            .execute(&mut *tx)
            .await?;
        }
        bound_owner(&mut tx, "change_history", principal.as_str(), max_entries).await?;
        tx.commit().await?;
        Ok(())
    }
}
