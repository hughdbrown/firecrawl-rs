//! Replay-safety seam (`PROMPT.md` §2.15.5).
//!
//! Work with side effects (browser actions, scripts) calls [`EffectMarker::mark`] before it
//! dispatches the first one. The durable implementation records the fact, and from then on the
//! work is never retried, escalated or replayed automatically.

use crate::FcResult;

/// Records that side effects may be about to start.
#[async_trait::async_trait]
pub trait EffectMarker: Send + Sync + std::fmt::Debug {
    /// Record it. When this fails, the caller must not start the effects.
    async fn mark(&self) -> FcResult<()>;
}
