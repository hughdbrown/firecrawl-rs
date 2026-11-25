//! Operator totals of unfinished jobs.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use fc_core::{Job, JobId, JobKind, JobState, PrincipalId};
use fc_store::{JobLimits, NewJob, Store, UnfinishedJobs};
use serde_json::json;
use time::OffsetDateTime;

fn t(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(secs).unwrap()
}

#[tokio::test]
async fn unfinished_jobs_are_counted_across_principals_until_they_expire() {
    let store = Store::in_memory().await.unwrap();
    assert_eq!(
        store.unfinished_jobs(t(100)).await.unwrap(),
        UnfinishedJobs::default()
    );
    for principal in ["alice", "bob", "carol"] {
        let job = Job {
            id: JobId::new(),
            principal: PrincipalId::new(principal),
            kind: JobKind::Crawl,
            state: JobState::Queued,
            request: json!({}),
            total: 0,
            completed: 0,
            attempts: 0,
            created_at: t(100),
            updated_at: t(100),
            completed_at: None,
            expires_at: t(1000),
        };
        store
            .submit_job(&NewJob {
                job: &job,
                zdr: false,
                webhook: None,
                idempotency: None,
                items: &[],
                limits: JobLimits {
                    max_queued: 10,
                    max_disk_bytes: 1 << 30,
                },
            })
            .await
            .unwrap();
    }
    store
        .claim_job_limited("w", t(101), 60, 3, 8, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.unfinished_jobs(t(101)).await.unwrap(),
        UnfinishedJobs {
            queued: 2,
            running: 1
        }
    );
    let expired = t(1000) + Duration::from_secs(1);
    assert_eq!(
        store.unfinished_jobs(expired).await.unwrap(),
        UnfinishedJobs::default()
    );
}
