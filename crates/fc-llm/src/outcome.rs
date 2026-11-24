//! The result envelope shared by the per-format operations, and the inference deadline.

use std::future::Future;

use futures::StreamExt as _;
use futures::future::BoxFuture;

use crate::client::Usage;
use crate::error::LlmError;
use crate::settings::LlmSettings;

/// An operation's value plus what the caller must surface: warnings (joined into the wire
/// `warning` field) and token usage (for `creditsUsed` / `tokensUsed` accounting).
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome<T> {
    /// The result.
    pub value: T,
    /// Human-readable warnings; empty when everything went as asked.
    pub warnings: Vec<String>,
    /// Tokens used by every successful model call the operation made.
    pub usage: Usage,
}

/// Run `work` under `settings.deadline` (the total-inference-time budget).
pub(crate) async fn with_deadline<T>(
    settings: &LlmSettings,
    work: impl Future<Output = Result<T, LlmError>>,
) -> Result<T, LlmError> {
    match settings.deadline {
        None => work.await,
        Some(deadline) => tokio::time::timeout(deadline, work)
            .await
            .unwrap_or_else(|_| {
                Err(LlmError::Timeout(format!(
                    "the operation exceeded its {}s inference budget",
                    deadline.as_secs()
                )))
            }),
    }
}

/// Run `work` with at most `width` in flight, keeping order. The futures are boxed up front
/// (not mapped lazily in the stream) so that the operations built on this are `Send`.
pub(crate) async fn in_order<T>(work: Vec<BoxFuture<'_, T>>, width: usize) -> Vec<T> {
    futures::stream::iter(work)
        .buffered(width.max(1))
        .collect()
        .await
}
