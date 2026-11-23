//! Persistent URL inventory, partitioned by principal and bounded independently of jobs.

use fc_core::PrincipalId;
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS past_urls (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    principal TEXT NOT NULL,
    url TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    title TEXT,
    description TEXT,
    expires_at INTEGER NOT NULL,
    UNIQUE (principal, url)
);
CREATE INDEX IF NOT EXISTS past_urls_owner ON past_urls (principal, port, sequence);
CREATE INDEX IF NOT EXISTS past_urls_expiry ON past_urls (expires_at);
";

/// Metadata of a fetched URL. `port` is zero for a scheme's default port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownUrl {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub title: Option<String>,
    pub description: Option<String>,
}

impl Store {
    /// Record URL metadata atomically, retaining at most `max_entries` per principal.
    /// Callers must omit ZDR and credential-bearing fetches.
    ///
    /// # Errors
    /// Database failures.
    pub async fn remember_urls(
        &self,
        principal: &PrincipalId,
        links: &[KnownUrl],
        now: OffsetDateTime,
        expires_at: OffsetDateTime,
        max_entries: usize,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM past_urls WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&mut *tx)
            .await?;
        if expires_at > now && max_entries > 0 {
            for link in links {
                sqlx::query("INSERT INTO past_urls (principal, url, host, port, title, description, expires_at) \
                    VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(principal, url) DO UPDATE SET \
                    title = COALESCE(excluded.title, past_urls.title), \
                    description = COALESCE(excluded.description, past_urls.description), \
                    expires_at = excluded.expires_at")
                    .bind(principal.as_str()).bind(&link.url).bind(&link.host).bind(i64::from(link.port))
                    .bind(&link.title).bind(&link.description).bind(expires_at.unix_timestamp())
                    .execute(&mut *tx).await?;
            }
        }
        sqlx::query(
            "DELETE FROM past_urls WHERE principal = ? AND sequence NOT IN \
            (SELECT sequence FROM past_urls WHERE principal = ? ORDER BY sequence DESC LIMIT ?)",
        )
        .bind(principal.as_str())
        .bind(principal.as_str())
        .bind(i64::try_from(max_entries).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Read unexpired URLs of this principal under `domain`, oldest first. Domain matching
    /// respects label boundaries and treats SQL wildcard characters literally.
    ///
    /// # Errors
    /// Database failures.
    pub async fn known_urls(
        &self,
        principal: &PrincipalId,
        domain: &str,
        port: u16,
        now: OffsetDateTime,
        limit: usize,
    ) -> Result<Vec<KnownUrl>, StoreError> {
        let escaped = domain
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let rows = sqlx::query(
            "SELECT url, host, port, title, description FROM past_urls \
            WHERE principal = ? AND port = ? AND expires_at > ? \
            AND (host = ? OR host LIKE ? ESCAPE '\\') ORDER BY sequence LIMIT ?",
        )
        .bind(principal.as_str())
        .bind(i64::from(port))
        .bind(now.unix_timestamp())
        .bind(domain)
        .bind(format!("%.{escaped}"))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(KnownUrl {
                    url: row.try_get("url")?,
                    host: row.try_get("host")?,
                    port: row.try_get("port")?,
                    title: row.try_get("title")?,
                    description: row.try_get("description")?,
                })
            })
            .collect()
    }

    /// Remove expired URL metadata.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_expired_urls(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        Ok(sqlx::query("DELETE FROM past_urls WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}
