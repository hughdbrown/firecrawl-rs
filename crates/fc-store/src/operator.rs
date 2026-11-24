//! Small operator-owned values that outlive a process (for example the ZDR approval ledger).
//! Never page content, never credentials.

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS operator_state (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
";

impl Store {
    /// The stored value for `key`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn operator_state(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT value FROM operator_state WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Store `value` under `key`, replacing any previous value.
    ///
    /// # Errors
    /// Database failures.
    pub async fn set_operator_state(&self, key: &str, value: &str) -> Result<(), StoreError> {
        sqlx::query("INSERT OR REPLACE INTO operator_state VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn values_are_replaced_and_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let store = Store::open_path(&path).await.unwrap();
        assert_eq!(store.operator_state("k").await.unwrap(), None);
        store.set_operator_state("k", "one").await.unwrap();
        store.set_operator_state("k", "two").await.unwrap();
        drop(store);
        let store = Store::open_path(&path).await.unwrap();
        assert_eq!(
            store.operator_state("k").await.unwrap().as_deref(),
            Some("two")
        );
        assert_eq!(store.operator_state("other").await.unwrap(), None);
    }
}
