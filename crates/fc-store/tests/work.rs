//! Durable work: fencing, idempotency, replay safety, ZDR sealing, pagination and the outbox.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use fc_core::{Job, JobId, JobKind, JobState, PrincipalId};
use fc_store::{
    Aliased, Created, Enqueued, Fence, Idempotency, JobLimits, NewJob, NewWork, Store, StoreError,
    StoredWebhook, WorkState,
};
use serde_json::json;
use time::OffsetDateTime;

const DAY: Duration = Duration::from_secs(86_400);
const LIMITS: JobLimits = JobLimits {
    max_queued: 100,
    max_disk_bytes: 1 << 30,
};

fn t(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(secs).unwrap()
}

fn alice() -> PrincipalId {
    PrincipalId::new("alice")
}

fn job(principal: &PrincipalId) -> Job {
    Job {
        id: JobId::new(),
        principal: principal.clone(),
        kind: JobKind::Crawl,
        state: JobState::Queued,
        request: json!({"url": "https://example.com/", "note": "topsecret"}),
        total: 0,
        completed: 0,
        attempts: 0,
        created_at: t(100),
        updated_at: t(100),
        completed_at: None,
        expires_at: t(100) + DAY,
    }
}

fn work(path: &str) -> NewWork {
    let url = format!("https://example.com/{path}");
    NewWork {
        dedup_key: url.clone(),
        requested_url: url.clone(),
        fetch_url: url,
        depth: 0,
        source: "start".into(),
        external: false,
        discovered_from: None,
    }
}

async fn submit(store: &Store, job: &Job, items: &[NewWork], zdr: bool) -> Created {
    submit_with(store, job, items, zdr, None, None).await
}

async fn submit_with(
    store: &Store,
    job: &Job,
    items: &[NewWork],
    zdr: bool,
    webhook: Option<&StoredWebhook>,
    idempotency: Option<&Idempotency>,
) -> Created {
    store
        .submit_job(&NewJob {
            job,
            zdr,
            webhook,
            idempotency,
            items,
            limits: LIMITS,
        })
        .await
        .unwrap()
}

async fn claim(store: &Store, now: i64) -> Fence {
    let claimed = store
        .claim_job_limited("w1", t(now), 60, 3, 8, &[])
        .await
        .unwrap()
        .unwrap();
    Fence::from(claimed.lease())
}

/// Lease the next item, store a result for it and complete it.
async fn finish_one(store: &Store, fence: &Fence, body: &str) -> u64 {
    let mut tx = store.work_tx(fence).await.unwrap();
    let item = tx.lease_next(t(110)).await.unwrap().unwrap();
    let seq = tx
        .put_result(
            item.seq,
            &item.work.fetch_url,
            &json!({"markdown": body}),
            t(110),
            Duration::from_secs(600),
        )
        .await
        .unwrap();
    tx.settle(&item.work.dedup_key, WorkState::Done, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    seq
}

#[tokio::test]
async fn a_worker_without_the_lease_cannot_write() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a")], false).await;
    let stale = claim(&store, 100).await;
    // The lease lapses and another claim takes the job over.
    let fresh = claim(&store, 161).await;
    assert_eq!((stale.attempt, fresh.attempt), (1, 2));
    assert!(matches!(
        store.work_tx(&stale).await,
        Err(StoreError::LeaseLost)
    ));
    assert!(store.work_tx(&fresh).await.is_ok());
    // Cancellation fences the current holder too.
    assert!(store.cancel_job(j.id, &alice(), t(162)).await.unwrap());
    assert!(matches!(
        store.work_tx(&fresh).await,
        Err(StoreError::LeaseLost)
    ));
}

#[tokio::test]
async fn uncommitted_work_leaves_nothing_behind() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a")], false).await;
    let fence = claim(&store, 100).await;
    {
        let mut tx = store.work_tx(&fence).await.unwrap();
        let item = tx.lease_next(t(101)).await.unwrap().unwrap();
        tx.put_result(item.seq, "u", &json!({}), t(101), DAY)
            .await
            .unwrap();
        // Dropped without commit, as in a crash.
    }
    let view = store
        .job_view(j.id, &alice(), JobKind::Crawl, t(102))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((view.completed, view.in_flight), (0, 1));
    assert_eq!(finish_one(&store, &fence, "x").await, 0);
}

#[tokio::test]
async fn idempotency_is_scoped_by_principal_and_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_path(&dir.path().join("s.db")).await.unwrap();
    let idem = |hash: &str| Idempotency {
        operation: "POST /v2/crawl".into(),
        key: "k1".into(),
        body_hash: hash.into(),
    };
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let idem = idem("h");
        tasks.push(tokio::spawn(async move {
            let j = job(&alice());
            let outcome = submit_with(&store, &j, &[], false, None, Some(&idem)).await;
            (j.id, outcome)
        }));
    }
    let mut created = Vec::new();
    let mut existing = Vec::new();
    for task in tasks {
        match task.await.unwrap() {
            (id, Created::New) => created.push(id),
            (_, Created::Existing(id)) => existing.push(id),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(created.len(), 1);
    assert_eq!(existing, vec![created[0]; 7]);
    // Same scope, different body.
    let j = job(&alice());
    assert_eq!(
        submit_with(&store, &j, &[], false, None, Some(&idem("other"))).await,
        Created::Conflict
    );
    // Another principal is independent.
    let j = job(&PrincipalId::new("bob"));
    assert_eq!(
        submit_with(&store, &j, &[], false, None, Some(&idem("h"))).await,
        Created::New
    );
    // Records expire with the job.
    let mut later = job(&alice());
    later.created_at = t(100) + DAY;
    later.expires_at = later.created_at + DAY;
    assert_eq!(
        submit_with(&store, &later, &[], false, None, Some(&idem("other"))).await,
        Created::New
    );
}

#[tokio::test]
async fn admission_limits_apply() {
    let store = Store::in_memory().await.unwrap();
    let limits = JobLimits {
        max_queued: 1,
        max_disk_bytes: 1 << 30,
    };
    let submit = |j: Job, limits: JobLimits| {
        let store = store.clone();
        async move {
            store
                .submit_job(&NewJob {
                    job: &j,
                    zdr: false,
                    webhook: None,
                    idempotency: None,
                    items: &[],
                    limits,
                })
                .await
                .unwrap()
        }
    };
    assert_eq!(submit(job(&alice()), limits).await, Created::New);
    assert_eq!(submit(job(&alice()), limits).await, Created::QueueFull);
    let no_disk = JobLimits {
        max_queued: 9,
        max_disk_bytes: 0,
    };
    assert_eq!(submit(job(&alice()), no_disk).await, Created::DiskFull);
    // The per-principal running limit skips to another principal's job.
    assert_eq!(submit(job(&alice()), LIMITS).await, Created::New);
    assert_eq!(
        submit(job(&PrincipalId::new("bob")), LIMITS).await,
        Created::New
    );
    let next = || store.claim_job_limited("w", t(100), 60, 3, 1, &[]);
    assert_eq!(next().await.unwrap().unwrap().job.principal, alice());
    assert_eq!(
        next().await.unwrap().unwrap().job.principal,
        PrincipalId::new("bob")
    );
    assert!(next().await.unwrap().is_none());
}

#[tokio::test]
async fn frontier_dedup_aliases_and_budgets() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a")], false).await;
    let fence = claim(&store, 100).await;
    let mut tx = store.work_tx(&fence).await.unwrap();
    assert_eq!(
        tx.enqueue(&work("a"), 3, 4).await.unwrap(),
        Enqueued::Duplicate
    );
    assert_eq!(
        tx.enqueue(&work("b"), 3, 4).await.unwrap(),
        Enqueued::Added(1)
    );
    let (a, b) = (work("a").dedup_key, work("b").dedup_key);
    assert_eq!(tx.alias("x", &a, 4).await.unwrap(), Aliased::Recorded);
    assert_eq!(tx.alias("x", &a, 4).await.unwrap(), Aliased::Existing);
    assert_eq!(tx.alias("x", &b, 4).await.unwrap(), Aliased::KnownElsewhere);
    assert_eq!(tx.alias(&b, &a, 4).await.unwrap(), Aliased::KnownElsewhere);
    assert_eq!(tx.alias("y", &a, 3).await.unwrap(), Aliased::Full);
    assert_eq!(tx.enqueue(&work("c"), 9, 3).await.unwrap(), Enqueued::Full);
    assert_eq!(
        tx.enqueue(&work("c"), 2, 9).await.unwrap(),
        Enqueued::LimitReached
    );
    // Leases follow admission order, and a delayed retry waits for its time.
    let first = tx.lease_next(t(101)).await.unwrap().unwrap();
    assert_eq!(first.work.dedup_key, a);
    tx.settle(&a, WorkState::Pending, Some(t(200)))
        .await
        .unwrap();
    assert_eq!(
        tx.lease_next(t(102)).await.unwrap().unwrap().work.dedup_key,
        b
    );
    assert!(tx.lease_next(t(103)).await.unwrap().is_none());
    assert_eq!(tx.next_due().await.unwrap(), Some(t(200)));
    assert_eq!(tx.lease_next(t(200)).await.unwrap().unwrap().attempts, 2);
    assert!(tx.settle("missing", WorkState::Done, None).await.is_err());
}

#[tokio::test]
async fn items_past_their_side_effect_marker_are_never_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let j = job(&alice());
    {
        let store = Store::open_path(&path).await.unwrap();
        submit(&store, &j, &[work("plain"), work("acts")], false).await;
        let fence = claim(&store, 100).await;
        let mut tx = store.work_tx(&fence).await.unwrap();
        tx.lease_next(t(100)).await.unwrap().unwrap();
        let acts = tx.lease_next(t(100)).await.unwrap().unwrap();
        tx.commit().await.unwrap();
        store.mark_effects(&fence, acts.seq).await.unwrap();
        assert!(store.effects_started(j.id, acts.seq).await.unwrap());
        // The process dies here.
    }
    let store = Store::open_path(&path).await.unwrap();
    let fence = claim(&store, 161).await;
    let mut tx = store.work_tx(&fence).await.unwrap();
    let lost = tx.recover_leased().await.unwrap();
    assert_eq!(
        lost.iter()
            .map(|i| i.work.dedup_key.as_str())
            .collect::<Vec<_>>(),
        ["https://example.com/acts"]
    );
    let again = tx.lease_next(t(161)).await.unwrap().unwrap();
    assert_eq!(again.work.dedup_key, "https://example.com/plain");
    assert!(tx.lease_next(t(161)).await.unwrap().is_none());
}

#[tokio::test]
async fn results_page_by_items_and_bytes_without_gaps() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a"), work("b"), work("c")], false).await;
    let fence = claim(&store, 100).await;
    for body in ["one", "two", "three"] {
        finish_one(&store, &fence, body).await;
    }
    let view = store
        .job_view(j.id, &alice(), JobKind::Crawl, t(120))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((view.completed, view.in_flight), (3, 0));
    let page = store
        .read_results(&view, 0, 2, u64::MAX, t(120))
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.next, page.more), (2, 2, true));
    let page = store
        .read_results(&view, 2, 2, u64::MAX, t(120))
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.next, page.more), (1, 3, false));
    // One byte of budget still makes progress.
    let page = store.read_results(&view, 1, 9, 1, t(120)).await.unwrap();
    assert_eq!(page.items, [json!({"markdown": "two"})]);
    // Polling at the end returns nothing new.
    let page = store.read_results(&view, 3, 9, 1, t(120)).await.unwrap();
    assert_eq!(
        (page.items.len(), page.next, page.more, page.gone),
        (0, 3, false, false)
    );
    // Foreign, wrong-kind and expired lookups all look the same.
    for (who, kind, at) in [
        (PrincipalId::new("bob"), JobKind::Crawl, t(120)),
        (alice(), JobKind::BatchScrape, t(120)),
        (alice(), JobKind::Crawl, t(100) + DAY),
    ] {
        assert_eq!(store.job_view(j.id, &who, kind, at).await.unwrap(), None);
    }
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn disk_contains(dir: &std::path::Path, needle: &str) -> bool {
    std::fs::read_dir(dir)
        .unwrap()
        .any(|f| contains(&std::fs::read(f.unwrap().path()).unwrap(), needle))
}

#[tokio::test]
async fn zdr_content_is_sealed_at_rest_and_lost_with_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let store = Store::open_path(&path).await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a"), work("b")], true).await;
    let claimed = store
        .claim_job_limited("w1", t(100), 60, 3, 8, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.job_request(&claimed.job).unwrap(), j.request);
    let fence = Fence::from(claimed.lease());
    finish_one(&store, &fence, "page-secret-one").await;
    finish_one(&store, &fence, "page-secret-two").await;
    for needle in ["topsecret", "page-secret"] {
        assert!(!disk_contains(dir.path(), needle), "{needle} is on disk");
    }
    let view = store
        .job_view(j.id, &alice(), JobKind::Crawl, t(120))
        .await
        .unwrap()
        .unwrap();
    assert!(view.zdr);
    // A repeated poll at the same cursor returns the same page.
    for _ in 0..2 {
        let page = store
            .read_results(&view, 0, 1, u64::MAX, t(120))
            .await
            .unwrap();
        assert_eq!(page.items, [json!({"markdown": "page-secret-one"})]);
    }
    // While the job runs, advancing the cursor deletes nothing.
    for skip in [1, 0] {
        let page = store
            .read_results(&view, skip, 1, u64::MAX, t(120))
            .await
            .unwrap();
        assert_eq!((page.items.len(), page.gone), (1, false));
    }
    let mut tx = store.work_tx(&fence).await.unwrap();
    tx.finish(JobState::Succeeded, None, t(120), DAY)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let view = store
        .job_view(j.id, &alice(), JobKind::Crawl, t(120))
        .await
        .unwrap()
        .unwrap();
    // Once it is finished, advancing deletes what came before the cursor, and only that.
    let page = store
        .read_results(&view, 1, 1, u64::MAX, t(120))
        .await
        .unwrap();
    assert_eq!(page.items, [json!({"markdown": "page-secret-two"})]);
    assert!(
        store
            .read_results(&view, 0, 1, u64::MAX, t(120))
            .await
            .unwrap()
            .gone
    );
    // After the TTL the rest is gone too.
    let page = store
        .read_results(&view, 1, 1, u64::MAX, t(110 + 600))
        .await
        .unwrap();
    assert!(page.gone && page.items.is_empty());
    // A new process has no key.
    let restarted = Store::open_path(&path).await.unwrap();
    assert!(matches!(
        restarted.job_request(&claimed.job),
        Err(StoreError::KeyLost)
    ));
    assert!(matches!(
        restarted.read_results(&view, 1, 1, u64::MAX, t(120)).await,
        Err(StoreError::KeyLost)
    ));
}

#[tokio::test]
async fn webhook_events_commit_with_their_cause_and_deliver_at_least_once() {
    let store = Store::in_memory().await.unwrap();
    let hook = StoredWebhook {
        url: "https://hook.example/".into(),
        headers: [("x-a".to_string(), "1".to_string())].into(),
        metadata: [("k".to_string(), json!("v"))].into(),
        events: vec!["page".into(), "completed".into()],
    };
    let j = job(&alice());
    submit_with(&store, &j, &[work("a")], false, Some(&hook), None).await;
    let fence = claim(&store, 100).await;
    {
        let mut tx = store.work_tx(&fence).await.unwrap();
        tx.emit("page", true, json!([1]), None, t(100))
            .await
            .unwrap();
        // Rolled back with the state change it belonged to.
    }
    let hold = Duration::from_secs(60);
    assert!(
        store
            .claim_deliveries(t(100), hold, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let mut tx = store.work_tx(&fence).await.unwrap();
    tx.emit("started", true, json!([]), None, t(100))
        .await
        .unwrap(); // not subscribed
    tx.emit("page", true, json!([{"markdown": "m"}]), None, t(100))
        .await
        .unwrap();
    tx.finish(JobState::Succeeded, None, t(101), DAY)
        .await
        .unwrap();
    tx.emit("completed", true, json!([]), None, t(101))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let due = store.claim_deliveries(t(101), hold, 10).await.unwrap();
    assert_eq!(due.len(), 2);
    let body: serde_json::Value = serde_json::from_str(&due[0].body).unwrap();
    assert_eq!(body["type"], "crawl.page");
    assert_eq!(body["id"], j.id.to_string());
    assert_eq!(body["webhookId"], due[0].id);
    assert_eq!(body["data"], json!([{"markdown": "m"}]));
    assert_eq!(body["metadata"], json!({"k": "v"}));
    // Claimed rows are held, and come back if the claimer dies.
    assert!(
        store
            .claim_deliveries(t(102), hold, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let again = store.claim_deliveries(t(161), hold, 10).await.unwrap();
    assert_eq!(again.len(), 2);
    store
        .record_delivery(&again[0].id, true, None)
        .await
        .unwrap();
    store
        .record_delivery(&again[1].id, false, Some(t(300)))
        .await
        .unwrap();
    assert!(
        store
            .claim_deliveries(t(299), hold, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let retry = store.claim_deliveries(t(300), hold, 10).await.unwrap();
    assert_eq!((retry.len(), retry[0].attempts), (1, 1));
    store
        .record_delivery(&retry[0].id, false, None)
        .await
        .unwrap();
    assert!(
        store
            .claim_deliveries(t(9999), hold, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn exhausted_jobs_fail_with_an_event_and_purging_removes_everything() {
    let store = Store::in_memory().await.unwrap();
    let hook = StoredWebhook {
        url: "https://hook.example/".into(),
        ..StoredWebhook::default()
    };
    let j = job(&alice());
    submit_with(&store, &j, &[work("a")], false, Some(&hook), None).await;
    claim(&store, 100).await;
    assert_eq!(
        store
            .fail_exhausted_jobs(t(161), 3, DAY, &[])
            .await
            .unwrap(),
        0,
        "attempts remain"
    );
    assert_eq!(
        store
            .fail_exhausted_jobs(t(161), 1, DAY, &[])
            .await
            .unwrap(),
        1
    );
    let view = store
        .job_view(j.id, &alice(), JobKind::Crawl, t(162))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.job.state, JobState::TimedOut);
    assert_eq!(view.error_code.as_deref(), Some("JOB_ATTEMPTS_EXHAUSTED"));
    assert_eq!(
        store.claim_deliveries(t(162), DAY, 10).await.unwrap().len(),
        1
    );
    let end = t(161) + DAY;
    assert_eq!(store.purge_expired_jobs(end).await.unwrap(), 1);
    assert_eq!(
        store
            .job_view(j.id, &alice(), JobKind::Crawl, t(162))
            .await
            .unwrap(),
        None
    );
    assert!(store.job_errors(&view).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_released_job_keeps_its_attempts() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("a")], false).await;
    let fence = claim(&store, 100).await;
    assert!(store.release_job(&fence, t(101)).await.unwrap());
    assert!(!store.release_job(&fence, t(101)).await.unwrap());
    assert_eq!(claim(&store, 102).await.attempt, 1);
}

#[tokio::test]
async fn a_lease_is_held_by_one_attempt_until_it_lapses() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[], false).await;
    let claim = |worker: &'static str, now| {
        let store = store.clone();
        async move {
            let claimed = store.claim_job_limited(worker, t(now), 60, 3, 8, &[]).await;
            claimed.unwrap().map(|c| c.lease().clone())
        }
    };
    let first = claim("w1", 100).await.unwrap();
    assert_eq!((first.until, first.attempt), (t(160), 1));
    assert_eq!(claim("w2", 130).await, None, "still leased");
    assert!(store.heartbeat(&first, t(150), 60).await.unwrap());
    assert_eq!(claim("w2", 209).await, None, "the heartbeat extended it");
    let second = claim("w2", 210).await.unwrap();
    assert_eq!((second.until, second.attempt), (t(270), 2));
    assert!(!store.heartbeat(&first, t(211), 60).await.unwrap());
    // An earlier attempt of the same worker does not hold the lease either.
    let third = claim("w2", 270).await.unwrap();
    assert!(!store.heartbeat(&second, t(271), 60).await.unwrap());
    assert!(store.heartbeat(&third, t(271), 60).await.unwrap());
    assert_eq!(claim("w2", 999).await, None, "no attempts left");
}

#[tokio::test]
async fn a_lapsed_job_that_is_still_running_here_is_neither_claimed_nor_failed() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[], false).await;
    claim(&store, 100).await;
    let claim = |active: Vec<JobId>| {
        let store = store.clone();
        async move {
            let claimed = store
                .claim_job_limited("w1", t(500), 60, 3, 8, &active)
                .await;
            claimed.unwrap().is_some()
        }
    };
    assert!(!claim(vec![JobId::new(), j.id]).await);
    let fail = |active: Vec<JobId>| {
        let store = store.clone();
        async move {
            let failed = store.fail_exhausted_jobs(t(500), 1, DAY, &active).await;
            failed.unwrap()
        }
    };
    assert_eq!(fail(vec![j.id]).await, 0);
    assert!(claim(vec![JobId::new()]).await, "a dead worker's job is");
}

#[tokio::test]
async fn terminal_jobs_stay_as_they_ended_and_belong_to_their_owner() {
    for state in [
        JobState::Succeeded,
        JobState::Failed,
        JobState::Cancelled,
        JobState::TimedOut,
    ] {
        let store = Store::in_memory().await.unwrap();
        let j = job(&alice());
        submit(&store, &j, &[], false).await;
        let fence = claim(&store, 100).await;
        let mut tx = store.work_tx(&fence).await.unwrap();
        assert!(
            tx.finish(JobState::Running, None, t(101), DAY)
                .await
                .is_err()
        );
        tx.finish(state, None, t(101), DAY).await.unwrap();
        tx.commit().await.unwrap();
        assert!(!store.cancel_job(j.id, &alice(), t(102)).await.unwrap());
        let again = store.claim_job_limited("w1", t(999), 60, 3, 8, &[]).await;
        assert!(again.unwrap().is_none());
        let found = store.get_job(j.id, &alice()).await.unwrap().unwrap();
        assert_eq!(found.state, state);
        assert_eq!(found.completed_at, Some(t(101)));
        let bob = PrincipalId::new("bob");
        assert_eq!(store.get_job(j.id, &bob).await.unwrap(), None);
    }
}

#[tokio::test]
async fn only_the_start_page_is_leased_until_it_settles() {
    let store = Store::in_memory().await.unwrap();
    let j = job(&alice());
    submit(&store, &j, &[work("start")], false).await;
    let fence = claim(&store, 100).await;
    let mut tx = store.work_tx(&fence).await.unwrap();
    let page = NewWork {
        source: "sitemap".into(),
        ..work("page")
    };
    tx.enqueue(&page, 9, 9).await.unwrap();
    let start = tx.lease_next(t(100)).await.unwrap().unwrap().work.dedup_key;
    assert_eq!(start, work("start").dedup_key);
    assert!(tx.lease_next(t(100)).await.unwrap().is_none());
    assert_eq!(tx.next_due().await.unwrap(), None);
    // A retry of the start page still comes first.
    tx.settle(&start, WorkState::Pending, Some(t(200)))
        .await
        .unwrap();
    assert!(tx.lease_next(t(199)).await.unwrap().is_none());
    assert_eq!(tx.next_due().await.unwrap(), Some(t(200)));
    tx.lease_next(t(200)).await.unwrap().unwrap();
    tx.settle(&start, WorkState::Failed, None).await.unwrap();
    assert_eq!(
        tx.lease_next(t(200)).await.unwrap().unwrap().work.dedup_key,
        page.dedup_key
    );
}

#[tokio::test]
async fn queued_webhooks_count_as_used_disk() {
    let store = Store::in_memory().await.unwrap();
    let hook = StoredWebhook {
        url: "https://hook.example/".into(),
        ..StoredWebhook::default()
    };
    let j = job(&alice());
    submit_with(&store, &j, &[], false, Some(&hook), None).await;
    let fence = claim(&store, 100).await;
    let mut tx = store.work_tx(&fence).await.unwrap();
    let body = json!([{"markdown": "x".repeat(5000)}]);
    tx.emit("page", true, body, None, t(101)).await.unwrap();
    tx.commit().await.unwrap();
    let limits = JobLimits {
        max_queued: 9,
        max_disk_bytes: 5000,
    };
    let created = store
        .submit_job(&NewJob {
            job: &job(&alice()),
            zdr: false,
            webhook: None,
            idempotency: None,
            items: &[],
            limits,
        })
        .await;
    assert_eq!(created.unwrap(), Created::DiskFull);
}

/// Two processes on one database (`serve` and `mcp`): only the process that holds a
/// zero-data-retention job's key may run it, until that process is evidently gone.
#[tokio::test]
async fn a_sealed_job_is_left_to_the_process_that_holds_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db");
    let owner = Store::open_path(&path).await.unwrap();
    let other = Store::open_path(&path).await.unwrap();
    let sealed = job(&alice());
    submit(&owner, &sealed, &[work("a")], true).await;
    let claim = |store: &Store, now: i64| {
        let store = store.clone();
        async move {
            store
                .claim_job_limited("w", t(now), 60, 3, 8, &[])
                .await
                .unwrap()
                .map(|c| c.job.id)
        }
    };
    assert_eq!(claim(&other, 100).await, None);
    // Ordinary jobs are anyone's, even when a sealed one is ahead in the queue.
    let mut plain = job(&alice());
    plain.created_at = t(101);
    submit(&owner, &plain, &[work("b")], false).await;
    assert_eq!(claim(&other, 101).await, Some(plain.id));
    assert!(owner.cancel_job(plain.id, &alice(), t(102)).await.unwrap());
    // A live owner that is merely busy keeps the job its own, however long it queues.
    for now in (110..400).step_by(10) {
        let busy = owner
            .claim_job_limited("w", t(now), 60, 3, 0, &[])
            .await
            .unwrap();
        assert!(busy.is_none());
        assert_eq!(claim(&other, now).await, None, "at {now}");
    }
    assert_eq!(claim(&owner, 400).await, Some(sealed.id));

    // Once the owner is gone, another process picks the job up, to report that its key is lost.
    let orphan = job(&alice());
    submit(&owner, &orphan, &[work("c")], true).await;
    drop(owner);
    assert_eq!(claim(&other, 159).await, None);
    let claimed = other
        .claim_job_limited("w", t(1000), 60, 3, 8, &[])
        .await
        .unwrap();
    let ids: Vec<_> = claimed.iter().map(|c| c.job.id).collect();
    assert!(ids == [orphan.id] || ids == [sealed.id], "{ids:?}");
}
