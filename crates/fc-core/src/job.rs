//! Durable async-job lifecycle: the kinds, the state machine, the wire status and the lease /
//! attempt model. Domain-only — no I/O. The store in `fc-store` persists these types and enforces
//! the lease semantics.
//!
//! Map and scrape are synchronous and never enter this lifecycle. Only crawl, batch scrape,
//! extract and agent are async jobs with a `GET .../status` poll, a cancel and a webhook stream.

use serde_json::Value;
use time::OffsetDateTime;

use crate::ids::{JobId, PrincipalId};

/// An async job kind. Map and scrape are synchronous and are not represented here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobKind {
    Crawl,
    BatchScrape,
    Extract,
    Agent,
}

impl JobKind {
    /// The string the store and webhook events use.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Crawl => "crawl",
            JobKind::BatchScrape => "batch_scrape",
            JobKind::Extract => "extract",
            JobKind::Agent => "agent",
        }
    }

    /// Parse the string the store reads back. Unknown values are `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "crawl" => Some(JobKind::Crawl),
            "batch_scrape" => Some(JobKind::BatchScrape),
            "extract" => Some(JobKind::Extract),
            "agent" => Some(JobKind::Agent),
            _ => None,
        }
    }
}

/// The state of a job's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobState {
    /// Accepted, waiting to be leased for execution.
    Queued,
    /// Leased to a worker, in flight.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Finished with an error.
    Failed,
    /// Cancelled by the owner; must never be leased again.
    Cancelled,
    /// Exhausted its attempts within the deadline.
    TimedOut,
}

impl JobState {
    /// The string the store persists.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::TimedOut => "timed_out",
        }
    }

    /// Parse the string the store reads back. Unknown values are `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(JobState::Queued),
            "running" => Some(JobState::Running),
            "succeeded" => Some(JobState::Succeeded),
            "failed" => Some(JobState::Failed),
            "cancelled" => Some(JobState::Cancelled),
            "timed_out" => Some(JobState::TimedOut),
            _ => None,
        }
    }

    /// A job is terminal once it has a final outcome and must not be leased again.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled | JobState::TimedOut
        )
    }

    /// Whether a job in `state` is eligible to be leased at `now`, where a `running` job is only
    /// eligible once its lease has lapsed (a crashed worker's lease is reclaimable).
    #[must_use]
    pub const fn is_leasable(self, lease_lapsed: bool) -> bool {
        matches!(self, JobState::Queued) || (lease_lapsed && matches!(self, JobState::Running))
    }
}

/// The status the contract exposes for a job, coarser than [`JobState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    /// A job is queued or running.
    Scraping,
    /// A job finished successfully.
    Completed,
    /// A job failed or ran out of attempts.
    Failed,
    /// A job was cancelled by its owner.
    Cancelled,
}

impl JobStatus {
    /// The string the contract returns.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Scraping => "scraping",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

impl From<JobState> for JobStatus {
    fn from(state: JobState) -> Self {
        match state {
            JobState::Queued | JobState::Running => JobStatus::Scraping,
            JobState::Succeeded => JobStatus::Completed,
            JobState::Failed | JobState::TimedOut => JobStatus::Failed,
            JobState::Cancelled => JobStatus::Cancelled,
        }
    }
}

/// A durable async job: its owner, kind, request, progress and lease / attempt state.
///
/// The request is stored serialized so the job can be replayed after a restart. A job is owned by
/// one principal and is never returned to another.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: JobId,
    pub principal: PrincipalId,
    pub kind: JobKind,
    pub state: JobState,
    /// The request that produced the job, serialized for replay after a restart.
    pub request: Value,
    /// Items attempted.
    pub total: u64,
    /// Items completed.
    pub completed: u64,
    /// How many times the job has been leased.
    pub attempts: u32,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    /// Set when the job reaches a terminal state.
    pub completed_at: Option<OffsetDateTime>,
    /// Retained until; expired jobs are swept (storage class 2 for ZDR results).
    pub expires_at: OffsetDateTime,
}

/// A lease a worker holds on a claimed job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub job_id: JobId,
    /// The worker that holds the lease.
    pub worker: String,
    /// When the lease lapses; the job becomes reclaimable at this instant.
    pub until: OffsetDateTime,
    /// The attempt number this lease is for.
    pub attempt: u32,
}

/// A job returned to a worker by a claim, with the active lease.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedJob {
    pub job: Job,
    pub lease: Lease,
}

impl ClaimedJob {
    /// The lease held by this claim.
    #[must_use]
    pub fn lease(&self) -> &Lease {
        &self.lease
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_through_its_string() {
        for state in [
            JobState::Queued,
            JobState::Running,
            JobState::Succeeded,
            JobState::Failed,
            JobState::Cancelled,
            JobState::TimedOut,
        ] {
            assert_eq!(JobState::parse(state.as_str()), Some(state));
        }
        assert_eq!(JobState::parse("bogus"), None);
    }

    #[test]
    fn kind_round_trips_through_its_string() {
        for kind in [
            JobKind::Crawl,
            JobKind::BatchScrape,
            JobKind::Extract,
            JobKind::Agent,
        ] {
            assert_eq!(JobKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(
            JobKind::parse("map"),
            None,
            "map is synchronous, not a job kind"
        );
    }

    #[test]
    fn terminal_states_are_not_leasable_even_with_a_lapsed_lease() {
        assert!(JobState::Queued.is_leasable(false));
        assert!(JobState::Running.is_leasable(true));
        assert!(!JobState::Running.is_leasable(false));
        for terminal in [
            JobState::Succeeded,
            JobState::Failed,
            JobState::Cancelled,
            JobState::TimedOut,
        ] {
            assert!(terminal.is_terminal());
            assert!(
                !terminal.is_leasable(true),
                "{terminal:?} must never be leased"
            );
        }
    }

    #[test]
    fn status_is_coarser_than_state() {
        assert_eq!(JobStatus::from(JobState::Queued), JobStatus::Scraping);
        assert_eq!(JobStatus::from(JobState::Running), JobStatus::Scraping);
        assert_eq!(JobStatus::from(JobState::Succeeded), JobStatus::Completed);
        assert_eq!(JobStatus::from(JobState::Failed), JobStatus::Failed);
        assert_eq!(JobStatus::from(JobState::TimedOut), JobStatus::Failed);
        assert_eq!(JobStatus::from(JobState::Cancelled), JobStatus::Cancelled);
    }
}
