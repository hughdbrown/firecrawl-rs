//! Durable job runner and webhook delivery (`PROMPT.md` §2.15.5).
//!
//! [`JobRunner`] claims jobs from `fc-store` under a lease, keeps the lease alive while an
//! executor runs them, and turns cancellation, the job deadline, shutdown and executor failures
//! into committed state. [`WebhookDispatcher`] delivers the transactional outbox at least once.

mod runner;
mod webhooks;

pub use runner::{JobEnd, JobExecutor, JobRunner, RunnerSettings};
pub use webhooks::{RETRY_DELAYS, WebhookDispatcher};
