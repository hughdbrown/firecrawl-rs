//! Per-host politeness: a concurrency cap and a minimum delay between request starts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

#[derive(Debug)]
struct HostState {
    semaphore: Arc<Semaphore>,
    next_start: Instant,
}

/// Per-host limiter. Cloning shares state.
#[derive(Debug, Clone)]
pub struct HostLimiter {
    per_host: usize,
    hosts: Arc<Mutex<HashMap<String, HostState>>>,
}

/// Held while a request to a host is in flight.
#[derive(Debug)]
pub struct HostPermit {
    // `None` only if the semaphore was closed, which this limiter never does.
    _permit: Option<OwnedSemaphorePermit>,
}

impl HostLimiter {
    /// At most `per_host` concurrent requests per host (minimum 1).
    #[must_use]
    pub fn new(per_host: usize) -> Self {
        Self {
            per_host: per_host.max(1),
            hosts: Arc::default(),
        }
    }

    /// Wait for a slot on `host`, honoring `delay` between successive request starts.
    pub async fn acquire(&self, host: &str, delay: Duration) -> HostPermit {
        let semaphore = {
            let Ok(mut hosts) = self.hosts.lock() else {
                // A poisoned lock only means another task panicked; fall back to no limiting.
                return HostPermit { _permit: None };
            };
            hosts
                .entry(host.to_ascii_lowercase())
                .or_insert_with(|| HostState {
                    semaphore: Arc::new(Semaphore::new(self.per_host)),
                    next_start: Instant::now(),
                })
                .semaphore
                .clone()
        };
        let permit = semaphore.acquire_owned().await.ok();
        let wait_until = {
            let Ok(mut hosts) = self.hosts.lock() else {
                return HostPermit { _permit: permit };
            };
            let now = Instant::now();
            match hosts.get_mut(&host.to_ascii_lowercase()) {
                Some(state) => {
                    let start = state.next_start.max(now);
                    state.next_start = start + delay;
                    start
                }
                None => now,
            }
        };
        tokio::time::sleep_until(wait_until).await;
        HostPermit { _permit: permit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn enforces_delay_between_starts() {
        let limiter = HostLimiter::new(4);
        let t0 = Instant::now();
        let _a = limiter
            .acquire("a.example", Duration::from_millis(500))
            .await;
        let _b = limiter
            .acquire("a.example", Duration::from_millis(500))
            .await;
        let _c = limiter
            .acquire("a.example", Duration::from_millis(500))
            .await;
        assert_eq!(t0.elapsed(), Duration::from_millis(1000));
        // Other hosts are independent.
        let t1 = Instant::now();
        let _d = limiter
            .acquire("b.example", Duration::from_millis(500))
            .await;
        assert_eq!(t1.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn caps_concurrency_per_host() {
        let limiter = HostLimiter::new(1);
        let first = limiter.acquire("a.example", Duration::ZERO).await;
        let l2 = limiter.clone();
        let waiter = tokio::spawn(async move { l2.acquire("a.example", Duration::ZERO).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !waiter.is_finished(),
            "second request must wait for the first"
        );
        drop(first);
        assert!(waiter.await.is_ok());
    }
}
