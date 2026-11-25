//! Interact persistence (`PROMPT.md` §2.7, M12): session records, the side-effect marker of each
//! execution, and the sealed replay state of scrapes.
//!
//! Session and execution rows hold no URL, code, prompt or output, so they are the same for ZDR
//! sessions. Several processes may share a database (`serve` beside `mcp`): each session row
//! names the process that holds it, which keeps it alive with a heartbeat, and only rows whose
//! process stopped doing so are settled by another. Replay state can hold cookies and caller headers, so it is sealed: the key comes from
//! `storage.signing_secret`, or from this process's memory when no secret is configured (a
//! restart then makes earlier replay state unreadable, which is the documented 409).

use std::sync::Arc;

use aws_lc_rs::aead::{AES_256_GCM, Aad, Nonce, RandomizedNonceKey};
use aws_lc_rs::hmac;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use fc_core::{JobId, PrincipalId};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::{Store, StoreError};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS interact_sessions (
    id              TEXT PRIMARY KEY NOT NULL,
    principal       TEXT NOT NULL,
    scrape_id       TEXT,
    zdr             INTEGER NOT NULL,
    stream_web_view INTEGER NOT NULL,
    status          TEXT NOT NULL,
    reason          TEXT,
    created_ms      INTEGER NOT NULL,
    activity_ms     INTEGER NOT NULL,
    destroyed_ms    INTEGER,
    purge_at        INTEGER NOT NULL,
    owner           TEXT NOT NULL,
    seen_ms         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS interact_sessions_owner ON interact_sessions (principal, created_ms);
CREATE INDEX IF NOT EXISTS interact_sessions_purge ON interact_sessions (purge_at);
CREATE TABLE IF NOT EXISTS interact_executions (
    id           TEXT PRIMARY KEY NOT NULL,
    session_id   TEXT NOT NULL,
    kind         TEXT NOT NULL,
    effects_ms   INTEGER NOT NULL,
    finished_ms  INTEGER,
    outcome      TEXT
);
CREATE INDEX IF NOT EXISTS interact_executions_session ON interact_executions (session_id);
CREATE TABLE IF NOT EXISTS interact_replay (
    scrape_id  TEXT PRIMARY KEY NOT NULL,
    principal  TEXT NOT NULL,
    sealed     BLOB NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS interact_replay_expiry ON interact_replay (expires_at);
";

const NONCE_LEN: usize = 12;
const MAX_LISTED: i64 = 500;

/// Seals replay state. Cheap to clone.
#[derive(Clone)]
pub struct ReplaySealer(Arc<[u8; 32]>);

impl std::fmt::Debug for ReplaySealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplaySealer(..)")
    }
}

impl ReplaySealer {
    /// Derive the key from the operator's secret, or use a random per-process key when it is
    /// empty.
    ///
    /// # Errors
    /// When the system has no randomness.
    pub fn new(secret: &str) -> Result<Self, StoreError> {
        let mut key = [0u8; 32];
        if secret.is_empty() {
            SystemRandom::new()
                .fill(&mut key)
                .map_err(|_| StoreError::Seal)?;
        } else {
            let mac = hmac::sign(
                &hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
                b"ferrocrawl interact replay v1",
            );
            for (to, from) in key.iter_mut().zip(mac.as_ref()) {
                *to = *from;
            }
        }
        Ok(Self(Arc::new(key)))
    }

    fn key(&self) -> Result<RandomizedNonceKey, StoreError> {
        RandomizedNonceKey::new(&AES_256_GCM, self.0.as_ref()).map_err(|_| StoreError::Seal)
    }

    fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, StoreError> {
        let mut body = plain.to_vec();
        let nonce = self
            .key()?
            .seal_in_place_append_tag(Aad::from(label.as_bytes()), &mut body)
            .map_err(|_| StoreError::Seal)?;
        let mut out = nonce.as_ref().to_vec();
        out.extend_from_slice(&body);
        Ok(out)
    }

    fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>, StoreError> {
        let (nonce, body) = sealed.split_at_checked(NONCE_LEN).ok_or(StoreError::Seal)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| StoreError::Seal)?;
        let mut body = body.to_vec();
        Ok(self
            .key()?
            .open_in_place(nonce, Aad::from(label.as_bytes()), &mut body)
            .map_err(|_| StoreError::KeyLost)?
            .to_vec())
    }
}

/// A session's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractRecord {
    pub id: JobId,
    pub principal: PrincipalId,
    pub scrape_id: Option<JobId>,
    pub zero_data_retention: bool,
    pub stream_web_view: bool,
    pub active: bool,
    pub created_at: OffsetDateTime,
    pub last_activity: OffsetDateTime,
    pub destroyed_at: Option<OffsetDateTime>,
    /// Why it ended.
    pub reason: Option<String>,
    /// The process that holds (or held) the session.
    pub owner: String,
}

fn millis(at: OffsetDateTime) -> i64 {
    i64::try_from(at.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

fn from_millis(ms: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn id(text: &str) -> Result<JobId, StoreError> {
    text.parse()
        .map_err(|_| StoreError::InvalidJob(format!("session id `{text}`")))
}

fn record(row: &SqliteRow) -> Result<InteractRecord, StoreError> {
    let scrape: Option<String> = row.try_get("scrape_id")?;
    let destroyed: Option<i64> = row.try_get("destroyed_ms")?;
    Ok(InteractRecord {
        id: id(&row.try_get::<String, _>("id")?)?,
        principal: PrincipalId::new(row.try_get::<String, _>("principal")?),
        scrape_id: scrape.as_deref().map(id).transpose()?,
        zero_data_retention: row.try_get::<i64, _>("zdr")? != 0,
        stream_web_view: row.try_get::<i64, _>("stream_web_view")? != 0,
        active: row.try_get::<String, _>("status")? == "active",
        created_at: from_millis(row.try_get("created_ms")?),
        last_activity: from_millis(row.try_get("activity_ms")?),
        destroyed_at: destroyed.map(from_millis),
        reason: row.try_get("reason")?,
        owner: row.try_get("owner")?,
    })
}

impl Store {
    /// Record a new session. `purge_at` bounds how long the record is kept.
    ///
    /// # Errors
    /// Database failures.
    pub async fn put_interact_session(
        &self,
        session: &InteractRecord,
        purge_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO interact_sessions (id, principal, scrape_id, zdr, stream_web_view, \
             status, created_ms, activity_ms, purge_at, owner, seen_ms) \
             VALUES (?, ?, ?, ?, ?, 'active', ?, ?, ?, ?, ?)",
        )
        .bind(session.id.to_string())
        .bind(session.principal.as_str())
        .bind(session.scrape_id.map(|s| s.to_string()))
        .bind(i64::from(session.zero_data_retention))
        .bind(i64::from(session.stream_web_view))
        .bind(millis(session.created_at))
        .bind(millis(session.last_activity))
        .bind(purge_at.unix_timestamp())
        .bind(&session.owner)
        .bind(millis(session.created_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Mark a session destroyed.
    ///
    /// # Errors
    /// Database failures.
    pub async fn end_interact_session(
        &self,
        session: JobId,
        reason: &str,
        last_activity: OffsetDateTime,
        now: OffsetDateTime,
        purge_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE interact_sessions SET status = 'destroyed', reason = ?, activity_ms = ?, \
             destroyed_ms = ?, purge_at = ? WHERE id = ?",
        )
        .bind(reason)
        .bind(millis(last_activity))
        .bind(millis(now))
        .bind(purge_at.unix_timestamp())
        .bind(session.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A session owned by `principal`.
    ///
    /// # Errors
    /// Database failures.
    pub async fn interact_session(
        &self,
        session: JobId,
        principal: &PrincipalId,
    ) -> Result<Option<InteractRecord>, StoreError> {
        sqlx::query("SELECT * FROM interact_sessions WHERE id = ? AND principal = ?")
            .bind(session.to_string())
            .bind(principal.as_str())
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(record)
            .transpose()
    }

    /// The principal's sessions, newest first.
    ///
    /// # Errors
    /// Database failures.
    pub async fn interact_sessions(
        &self,
        principal: &PrincipalId,
    ) -> Result<Vec<InteractRecord>, StoreError> {
        sqlx::query(
            "SELECT * FROM interact_sessions WHERE principal = ? \
             ORDER BY created_ms DESC, id DESC LIMIT ?",
        )
        .bind(principal.as_str())
        .bind(MAX_LISTED)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(record)
        .collect()
    }

    /// Record durably that an execution's side effects may be about to start.
    ///
    /// # Errors
    /// Database failures. The caller must then not start the execution.
    pub async fn mark_interact_effects(
        &self,
        execution: JobId,
        session: JobId,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO interact_executions (id, session_id, kind, effects_ms) VALUES (?, ?, ?, ?)",
        )
        .bind(execution.to_string())
        .bind(session.to_string())
        .bind(kind)
        .bind(millis(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record an execution's outcome.
    ///
    /// # Errors
    /// Database failures.
    pub async fn finish_interact_execution(
        &self,
        execution: JobId,
        outcome: &str,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE interact_executions SET finished_ms = ?, outcome = ? \
             WHERE id = ? AND finished_ms IS NULL",
        )
        .bind(millis(now))
        .bind(outcome)
        .bind(execution.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `(kind, outcome)` of a session's executions, oldest first. An unfinished one has no
    /// outcome.
    ///
    /// # Errors
    /// Database failures.
    pub async fn interact_executions(
        &self,
        session: JobId,
    ) -> Result<Vec<(String, Option<String>)>, StoreError> {
        sqlx::query(
            "SELECT kind, outcome FROM interact_executions WHERE session_id = ? \
             ORDER BY effects_ms, id",
        )
        .bind(session.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| Ok((row.try_get("kind")?, row.try_get("outcome")?)))
        .collect()
    }

    /// The heartbeat of the process `owner`: its `live` sessions are active, whatever another
    /// process concluded while this one could not say so (a suspended machine).
    ///
    /// # Errors
    /// Database failures.
    pub async fn keep_interact_sessions(
        &self,
        owner: &str,
        live: &[JobId],
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let ids: Vec<String> = live.iter().map(ToString::to_string).collect();
        sqlx::query(
            "UPDATE interact_sessions SET status = 'active', reason = NULL, destroyed_ms = NULL, \
             seen_ms = ? WHERE owner = ? AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(millis(now))
        .bind(owner)
        .bind(serde_json::to_string(&ids)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Settle what processes that are gone left behind: sessions of another owner not kept
    /// since `stale` are destroyed, and the outcome of their running executions is unknown.
    /// Nothing is replayed. Returns `(sessions, executions)` settled.
    ///
    /// # Errors
    /// Database failures.
    pub async fn recover_interact(
        &self,
        owner: &str,
        stale: OffsetDateTime,
        now: OffsetDateTime,
        purge_at: OffsetDateTime,
    ) -> Result<(u64, u64), StoreError> {
        let mut tx = self.pool.begin().await?;
        let executions = sqlx::query(
            "UPDATE interact_executions SET finished_ms = ?, outcome = 'unknown' \
             WHERE finished_ms IS NULL AND session_id IN (SELECT id FROM interact_sessions \
             WHERE status = 'active' AND owner <> ? AND seen_ms <= ?)",
        )
        .bind(millis(now))
        .bind(owner)
        .bind(millis(stale))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let sessions = sqlx::query(
            "UPDATE interact_sessions SET status = 'destroyed', reason = 'restart', \
             destroyed_ms = ?, purge_at = ? WHERE status = 'active' AND owner <> ? AND seen_ms <= ?",
        )
        .bind(millis(now))
        .bind(purge_at.unix_timestamp())
        .bind(owner)
        .bind(millis(stale))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok((sessions, executions))
    }

    /// Keep (or replace) a scrape's replay state until `expires_at`. Never call this for ZDR.
    ///
    /// # Errors
    /// Database or sealing failures.
    pub async fn put_replay(
        &self,
        sealer: &ReplaySealer,
        scrape: JobId,
        principal: &PrincipalId,
        state: &[u8],
        expires_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let sealed = sealer.seal(&format!("{scrape}/{principal}"), state)?;
        sqlx::query(
            "INSERT INTO interact_replay (scrape_id, principal, sealed, expires_at) \
             VALUES (?, ?, ?, ?) ON CONFLICT(scrape_id) DO UPDATE SET sealed = excluded.sealed \
             WHERE principal = excluded.principal",
        )
        .bind(scrape.to_string())
        .bind(principal.as_str())
        .bind(sealed)
        .bind(expires_at.unix_timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A scrape's replay state. `None` when there is none, it expired, it belongs to someone
    /// else, or its key is gone.
    ///
    /// # Errors
    /// Database failures.
    pub async fn get_replay(
        &self,
        sealer: &ReplaySealer,
        scrape: JobId,
        principal: &PrincipalId,
        now: OffsetDateTime,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let row = sqlx::query(
            "SELECT sealed FROM interact_replay \
             WHERE scrape_id = ? AND principal = ? AND expires_at > ?",
        )
        .bind(scrape.to_string())
        .bind(principal.as_str())
        .bind(now.unix_timestamp())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let sealed: Vec<u8> = row.try_get("sealed")?;
        match sealer.open(&format!("{scrape}/{principal}"), &sealed) {
            Ok(plain) => Ok(Some(plain)),
            Err(StoreError::KeyLost) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Delete expired replay state and old session records.
    ///
    /// # Errors
    /// Database failures.
    pub async fn purge_interact(&self, now: OffsetDateTime) -> Result<u64, StoreError> {
        let mut tx = self.pool.begin().await?;
        let mut removed = sqlx::query("DELETE FROM interact_replay WHERE expires_at <= ?")
            .bind(now.unix_timestamp())
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query(
            "DELETE FROM interact_executions WHERE session_id IN \
             (SELECT id FROM interact_sessions WHERE status = 'destroyed' AND purge_at <= ?)",
        )
        .bind(now.unix_timestamp())
        .execute(&mut *tx)
        .await?;
        removed += sqlx::query(
            "DELETE FROM interact_sessions WHERE status = 'destroyed' AND purge_at <= ?",
        )
        .bind(now.unix_timestamp())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs).unwrap()
    }

    fn session(principal: &str) -> InteractRecord {
        owned(principal, "p1")
    }

    fn owned(principal: &str, owner: &str) -> InteractRecord {
        InteractRecord {
            id: JobId::new(),
            principal: PrincipalId::new(principal),
            scrape_id: Some(JobId::new()),
            zero_data_retention: false,
            stream_web_view: true,
            active: true,
            created_at: at(0),
            last_activity: at(0),
            destroyed_at: None,
            reason: None,
            owner: owner.into(),
        }
    }

    #[tokio::test]
    async fn session_records_are_owned_ended_and_purged() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let s = session("alice");
        store.put_interact_session(&s, at(1000)).await.unwrap();
        assert_eq!(
            store.interact_session(s.id, &alice).await.unwrap(),
            Some(s.clone())
        );
        assert_eq!(store.interact_session(s.id, &bob).await.unwrap(), None);
        assert!(store.interact_sessions(&bob).await.unwrap().is_empty());
        for reason in ["stopped", "ttl"] {
            store
                .end_interact_session(s.id, reason, at(5), at(10), at(20))
                .await
                .unwrap();
        }
        let ended = store.interact_session(s.id, &alice).await.unwrap().unwrap();
        assert!(!ended.active);
        assert_eq!(ended.destroyed_at, Some(at(10)));
        assert_eq!(ended.last_activity, at(5));
        assert_eq!(store.purge_interact(at(19)).await.unwrap(), 0);
        assert_eq!(store.purge_interact(at(20)).await.unwrap(), 1);
        assert_eq!(store.interact_session(s.id, &alice).await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_sessions_of_a_process_that_is_gone_are_settled() {
        let store = Store::in_memory().await.unwrap();
        let alice = PrincipalId::new("alice");
        let (dead, live, mine) = (
            owned("alice", "dead"),
            owned("alice", "live"),
            owned("alice", "me"),
        );
        for s in [&dead, &live, &mine] {
            store.put_interact_session(s, at(1000)).await.unwrap();
        }
        let (done, running, theirs) = (JobId::new(), JobId::new(), JobId::new());
        for (execution, s, kind) in [
            (done, &dead, "code"),
            (running, &dead, "prompt"),
            (theirs, &live, "code"),
        ] {
            store
                .mark_interact_effects(execution, s.id, kind, at(1))
                .await
                .unwrap();
        }
        store
            .finish_interact_execution(done, "completed", at(2))
            .await
            .unwrap();
        // The live process says so; the dead one says nothing; this one is never its own victim.
        store
            .keep_interact_sessions("live", &[live.id], at(50))
            .await
            .unwrap();
        assert_eq!(
            store
                .recover_interact("me", at(40), at(60), at(100))
                .await
                .unwrap(),
            (1, 1)
        );
        let active = |s: &InteractRecord| {
            let (store, alice, id) = (store.clone(), alice.clone(), s.id);
            async move {
                store
                    .interact_session(id, &alice)
                    .await
                    .unwrap()
                    .unwrap()
                    .active
            }
        };
        assert!(!active(&dead).await);
        assert!(active(&live).await && active(&mine).await);
        assert_eq!(
            store.interact_executions(dead.id).await.unwrap(),
            vec![
                ("code".into(), Some("completed".into())),
                ("prompt".into(), Some("unknown".into()))
            ]
        );
        assert_eq!(store.interact_executions(live.id).await.unwrap()[0].1, None);
        // A late finish never overwrites it.
        store
            .finish_interact_execution(running, "completed", at(61))
            .await
            .unwrap();
        assert_eq!(
            store.interact_executions(dead.id).await.unwrap()[1].1,
            Some("unknown".into())
        );
        assert_eq!(
            store
                .recover_interact("me", at(40), at(62), at(100))
                .await
                .unwrap(),
            (0, 0)
        );
        // A process that could not keep its sessions in time (a suspended machine) takes them
        // back, but never anybody else's.
        store
            .keep_interact_sessions("dead", &[dead.id, live.id], at(70))
            .await
            .unwrap();
        let back = store
            .interact_session(dead.id, &alice)
            .await
            .unwrap()
            .unwrap();
        assert!(back.active && back.destroyed_at.is_none());
        assert_eq!(
            store
                .recover_interact("me", at(69), at(80), at(100))
                .await
                .unwrap(),
            (1, 1),
            "`live` was not kept by `dead`, and has said nothing since"
        );
        assert!(active(&dead).await && !active(&live).await);
    }

    #[tokio::test]
    async fn replay_state_is_sealed_owned_and_expires() {
        let store = Store::in_memory().await.unwrap();
        let sealer = ReplaySealer::new("operator secret").unwrap();
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let scrape = JobId::new();
        let state = b"{\"cookies\":[\"session=top-secret\"]}";
        store
            .put_replay(&sealer, scrape, &alice, state, at(60))
            .await
            .unwrap();
        let raw: Vec<u8> = sqlx::query("SELECT sealed FROM interact_replay")
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("sealed");
        assert!(!raw.windows(10).any(|w| w == b"top-secret"));
        let get = |who: PrincipalId, when| {
            let (store, sealer) = (store.clone(), sealer.clone());
            async move { store.get_replay(&sealer, scrape, &who, when).await.unwrap() }
        };
        assert_eq!(get(alice.clone(), at(59)).await.unwrap(), state);
        assert_eq!(get(bob.clone(), at(59)).await, None);
        assert_eq!(get(alice.clone(), at(60)).await, None);
        // Another principal can't overwrite it.
        store
            .put_replay(&sealer, scrape, &bob, b"x", at(60))
            .await
            .unwrap();
        assert_eq!(get(alice.clone(), at(59)).await.unwrap(), state);
        // The same secret reads it after a restart; any other key reads nothing.
        for (secret, readable) in [("operator secret", true), ("other", false), ("", false)] {
            let other = ReplaySealer::new(secret).unwrap();
            assert_eq!(
                store
                    .get_replay(&other, scrape, &alice, at(1))
                    .await
                    .unwrap()
                    .is_some(),
                readable,
                "{secret}"
            );
        }
        assert_eq!(
            store.purge_interact(at(60) + Duration::ZERO).await.unwrap(),
            1
        );
        assert_eq!(format!("{sealer:?}"), "ReplaySealer(..)");
    }
}
