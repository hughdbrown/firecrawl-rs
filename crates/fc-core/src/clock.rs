//! Time seam: wall-clock time for timestamps and a monotonic clock for durations and sleeps.
//!
//! Timing assertions (cancellation bounds, retry backoff, TTLs) must use the monotonic side so
//! tests can drive them deterministically with a fake implementation.

use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::Instant;

/// Wall-clock and monotonic time source.
#[async_trait::async_trait]
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Current wall-clock time (UTC), for timestamps shown to users.
    fn now_utc(&self) -> OffsetDateTime;
    /// Monotonic instant, for measuring durations and deadlines.
    fn instant(&self) -> Instant;
    /// Sleep for `duration` on this clock.
    async fn sleep(&self, duration: Duration);
}

/// Real clock backed by the OS and tokio's timer (which tests can pause with `start_paused`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

#[async_trait::async_trait]
impl Clock for SystemClock {
    fn now_utc(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn instant(&self) -> Instant {
        Instant::now()
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}
