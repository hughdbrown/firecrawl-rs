//! Per-principal fixed-window rate limiting on the monotonic clock.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

const WINDOW: Duration = Duration::from_secs(60);

/// Allows up to `per_minute` requests per principal per 60-second window; 0 disables limiting.
#[derive(Debug)]
pub struct RateLimiter {
    per_minute: u32,
    windows: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    /// Build a limiter.
    #[must_use]
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Record a request at `now`; returns whether it is allowed.
    pub fn allow(&self, principal: &str, now: Instant) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let Ok(mut windows) = self.windows.lock() else {
            return true;
        };
        let entry = windows.entry(principal.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        if entry.1 >= self.per_minute {
            return false;
        }
        entry.1 += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limits_per_principal_and_resets_each_window() {
        let limiter = RateLimiter::new(2);
        let t0 = Instant::now();
        assert!(limiter.allow("alice", t0));
        assert!(limiter.allow("alice", t0));
        assert!(!limiter.allow("alice", t0));
        assert!(limiter.allow("bob", t0), "principals are independent");
        tokio::time::advance(WINDOW).await;
        assert!(limiter.allow("alice", Instant::now()));
        assert!(RateLimiter::new(0).allow("x", t0));
    }
}
