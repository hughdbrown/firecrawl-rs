//! Saved skills and the idempotency records of Alexandria requests (`x-request-id`).

use async_trait::async_trait;
use fc_core::tools::{Skill, SkillChange, SkillStore, SkillWrite};
use fc_core::{FcError, FcResult, PrincipalId};
use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS skills (
    principal TEXT NOT NULL,
    slug TEXT NOT NULL,
    version INTEGER NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    body TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    discoverable INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (principal, slug)
);
CREATE TABLE IF NOT EXISTS tool_requests (
    principal TEXT NOT NULL,
    request_id TEXT NOT NULL,
    body TEXT NOT NULL,
    response TEXT,
    deadline_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (principal, request_id)
);
CREATE INDEX IF NOT EXISTS tool_requests_expiry ON tool_requests (expires_at);
";

/// What an `x-request-id` refers to.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolRequest {
    /// New (or its earlier run died): the caller runs it and calls
    /// [`Store::finish_tool_request`].
    Started,
    /// Finished before with the same body: replay this response.
    Completed(Value),
    /// Finished before with a different body.
    Different,
    /// Another request with this ID is still running.
    InFlight,
}

fn skill(row: &SqliteRow) -> Result<Skill, StoreError> {
    let version: i64 = row.try_get("version")?;
    Ok(Skill {
        slug: row.try_get("slug")?,
        version: u64::try_from(version).unwrap_or_default(),
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        body: row.try_get("body")?,
        enabled: row.try_get("enabled")?,
        discoverable: row.try_get("discoverable")?,
        updated_at: OffsetDateTime::from_unix_timestamp(row.try_get("updated_at")?)
            .map_err(|_| StoreError::InvalidJob("skill time".into()))?,
    })
}

impl Store {
    /// Claim `request_id` for a request with `body`. A claim that is not finished by `deadline`
    /// can be taken over, so a crashed request never blocks its retries.
    ///
    /// # Errors
    /// Database failure.
    pub async fn begin_tool_request(
        &self,
        principal: &PrincipalId,
        request_id: &str,
        body: &str,
        now: OffsetDateTime,
        deadline: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<ToolRequest, StoreError> {
        // One statement, so two processes can't both start the same request.
        let claimed = sqlx::query(
            "INSERT INTO tool_requests (principal, request_id, body, response, deadline_at, \
             expires_at) VALUES (?1, ?2, ?3, NULL, ?4, ?5) \
             ON CONFLICT (principal, request_id) DO UPDATE SET body = excluded.body, \
             response = NULL, deadline_at = excluded.deadline_at, expires_at = excluded.expires_at \
             WHERE tool_requests.expires_at <= ?6 \
             OR (tool_requests.response IS NULL AND tool_requests.deadline_at <= ?6)",
        )
        .bind(principal.as_str())
        .bind(request_id)
        .bind(body)
        .bind(deadline.unix_timestamp())
        .bind(expires_at.unix_timestamp())
        .bind(now.unix_timestamp())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if claimed == 1 {
            return Ok(ToolRequest::Started);
        }
        let row = sqlx::query(
            "SELECT body, response FROM tool_requests WHERE principal = ? AND request_id = ?",
        )
        .bind(principal.as_str())
        .bind(request_id)
        .fetch_one(&self.pool)
        .await?;
        let (stored, response): (String, Option<String>) =
            (row.try_get("body")?, row.try_get("response")?);
        Ok(match response {
            None => ToolRequest::InFlight,
            Some(_) if stored != body => ToolRequest::Different,
            Some(response) => ToolRequest::Completed(serde_json::from_str(&response)?),
        })
    }

    /// Record the response of a started request.
    ///
    /// # Errors
    /// Database failure.
    pub async fn finish_tool_request(
        &self,
        principal: &PrincipalId,
        request_id: &str,
        response: &Value,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE tool_requests SET response = ? WHERE principal = ? AND request_id = ? \
             AND response IS NULL",
        )
        .bind(response.to_string())
        .bind(principal.as_str())
        .bind(request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete expired request records.
    ///
    /// # Errors
    /// Database failure.
    pub async fn purge_expired_tool_requests(
        &self,
        now: OffsetDateTime,
    ) -> Result<u64, StoreError> {
        let done = sqlx::query("DELETE FROM tool_requests WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    async fn one_skill(&self, p: &PrincipalId, slug: &str) -> Result<Option<Skill>, StoreError> {
        sqlx::query("SELECT * FROM skills WHERE principal = ? AND slug = ?")
            .bind(p.as_str())
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(skill)
            .transpose()
    }
}

fn failed(e: &StoreError) -> FcError {
    tracing::error!(error = %e, "skill storage");
    FcError::internal("Internal Server Error")
}

#[async_trait]
impl SkillStore for Store {
    async fn list_skills(&self, p: &PrincipalId) -> FcResult<Vec<Skill>> {
        let rows = sqlx::query("SELECT * FROM skills WHERE principal = ? ORDER BY slug")
            .bind(p.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| failed(&e.into()))?;
        rows.iter()
            .map(skill)
            .collect::<Result<_, _>>()
            .map_err(|e| failed(&e))
    }

    async fn create_skill(&self, p: &PrincipalId, s: &Skill, max: usize) -> FcResult<SkillWrite> {
        let inserted = sqlx::query(
            "INSERT INTO skills (principal, slug, version, name, description, body, enabled, \
             discoverable, updated_at) SELECT ?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8 \
             WHERE (SELECT COUNT(*) FROM skills WHERE principal = ?1) < ?9 \
             ON CONFLICT (principal, slug) DO NOTHING",
        )
        .bind(p.as_str())
        .bind(&s.slug)
        .bind(&s.name)
        .bind(&s.description)
        .bind(&s.body)
        .bind(s.enabled)
        .bind(s.discoverable)
        .bind(s.updated_at.unix_timestamp())
        .bind(i64::try_from(max).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await
        .map_err(|e| failed(&e.into()))?
        .rows_affected();
        let stored = self.one_skill(p, &s.slug).await.map_err(|e| failed(&e))?;
        Ok(match (inserted, stored) {
            (1, Some(saved)) => SkillWrite::Saved(saved),
            (_, Some(_)) => SkillWrite::Conflict,
            (_, None) => SkillWrite::Full,
        })
    }

    async fn update_skill(
        &self,
        p: &PrincipalId,
        slug: &str,
        base_version: u64,
        change: &SkillChange,
        now: OffsetDateTime,
    ) -> FcResult<SkillWrite> {
        let updated = sqlx::query(
            "UPDATE skills SET name = COALESCE(?, name), description = COALESCE(?, description), \
             body = COALESCE(?, body), enabled = COALESCE(?, enabled), \
             discoverable = COALESCE(?, discoverable), version = version + 1, updated_at = ? \
             WHERE principal = ? AND slug = ? AND version = ?",
        )
        .bind(&change.name)
        .bind(&change.description)
        .bind(&change.body)
        .bind(change.enabled)
        .bind(change.discoverable)
        .bind(now.unix_timestamp())
        .bind(p.as_str())
        .bind(slug)
        .bind(i64::try_from(base_version).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await
        .map_err(|e| failed(&e.into()))?
        .rows_affected();
        let stored = self.one_skill(p, slug).await.map_err(|e| failed(&e))?;
        Ok(match (updated, stored) {
            (1, Some(saved)) => SkillWrite::Saved(saved),
            (_, Some(_)) => SkillWrite::Conflict,
            (_, None) => SkillWrite::NotFound,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(secs).unwrap()
    }

    fn new(slug: &str) -> Skill {
        Skill {
            slug: slug.into(),
            version: 1,
            name: "N".into(),
            description: "D".into(),
            body: "B".into(),
            enabled: true,
            discoverable: true,
            updated_at: t(1),
        }
    }

    #[tokio::test]
    async fn skills_are_versioned_limited_and_private() {
        let store = Store::in_memory().await.unwrap();
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        assert_eq!(
            store.create_skill(&alice, &new("a"), 2).await.unwrap(),
            SkillWrite::Saved(new("a"))
        );
        assert_eq!(
            store.create_skill(&alice, &new("a"), 2).await.unwrap(),
            SkillWrite::Conflict
        );
        store.create_skill(&alice, &new("b"), 2).await.unwrap();
        assert_eq!(
            store.create_skill(&alice, &new("c"), 2).await.unwrap(),
            SkillWrite::Full
        );
        // Another principal neither sees nor changes them, and has its own limit.
        assert!(store.list_skills(&bob).await.unwrap().is_empty());
        let change = SkillChange {
            body: Some("B2".into()),
            enabled: Some(false),
            ..SkillChange::default()
        };
        assert_eq!(
            store
                .update_skill(&bob, "a", 1, &change, t(2))
                .await
                .unwrap(),
            SkillWrite::NotFound
        );
        let SkillWrite::Saved(saved) = store
            .update_skill(&alice, "a", 1, &change, t(2))
            .await
            .unwrap()
        else {
            panic!("not saved");
        };
        assert_eq!(
            (
                saved.version,
                saved.body.as_str(),
                saved.enabled,
                saved.name.as_str()
            ),
            (2, "B2", false, "N")
        );
        // The version it was based on is gone.
        assert_eq!(
            store
                .update_skill(&alice, "a", 1, &change, t(3))
                .await
                .unwrap(),
            SkillWrite::Conflict
        );
        assert_eq!(store.list_skills(&alice).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_request_id_runs_once_per_principal() {
        let store = Store::in_memory().await.unwrap();
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        let begin = |p: &PrincipalId, body: &'static str, now: i64| {
            let (store, p) = (store.clone(), p.clone());
            async move {
                store
                    .begin_tool_request(&p, "r1", body, t(now), t(now + 10), t(now + 100))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(begin(&alice, "x", 0).await, ToolRequest::Started);
        assert_eq!(begin(&alice, "x", 1).await, ToolRequest::InFlight);
        assert_eq!(begin(&bob, "x", 1).await, ToolRequest::Started);
        // Past its deadline without a response, the claim can be taken over.
        assert_eq!(begin(&alice, "x", 10).await, ToolRequest::Started);
        let response = serde_json::json!({"ok": 1});
        store
            .finish_tool_request(&alice, "r1", &response)
            .await
            .unwrap();
        assert_eq!(
            begin(&alice, "x", 50).await,
            ToolRequest::Completed(response)
        );
        assert_eq!(begin(&alice, "y", 50).await, ToolRequest::Different);
        // Expired: the ID is free again.
        assert_eq!(store.purge_expired_tool_requests(t(100)).await.unwrap(), 0);
        assert_eq!(begin(&alice, "y", 110).await, ToolRequest::Started);
        assert_eq!(store.purge_expired_tool_requests(t(500)).await.unwrap(), 2);
    }
}
