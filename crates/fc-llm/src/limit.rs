//! Concurrency limiting (`budgets.max_llm_concurrency`) and usage metering, as client wrappers.
//!
//! Wrap the real client once at startup and hand the wrapped client to every operation:
//!
//! ```ignore
//! let limiter = LlmLimiter::new(config.budgets.max_llm_concurrency);
//! let client = Limited::new(OpenAiClient::new(&endpoint, ua, timeout)?, limiter.clone());
//! ```

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::client::{ChatRequest, ChatResponse, LlmClient, Usage};
use crate::error::LlmError;

/// A process-wide cap on concurrent LLM requests. Cloning shares the same permits.
#[derive(Debug, Clone)]
pub struct LlmLimiter {
    semaphore: Arc<Semaphore>,
    max: usize,
}

impl LlmLimiter {
    /// Allow at most `max_concurrency` requests at once (`0` is treated as `1`: a configured
    /// endpoint must be able to make progress).
    #[must_use]
    pub fn new(max_concurrency: usize) -> Self {
        let max = max_concurrency.max(1);
        Self {
            semaphore: Arc::new(Semaphore::new(max)),
            max,
        }
    }

    /// The configured cap.
    #[must_use]
    pub fn max(&self) -> usize {
        self.max
    }

    /// Requests that could start right now without waiting.
    #[must_use]
    pub fn available(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Wait for a slot. The slot is released when the permit is dropped.
    ///
    /// # Errors
    /// Only if the limiter was closed, which this crate never does.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, LlmError> {
        Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| LlmError::Unavailable("the LLM concurrency limiter is closed".into()))
    }
}

/// An [`LlmClient`] whose calls each hold one [`LlmLimiter`] slot.
#[derive(Debug, Clone)]
pub struct Limited<C> {
    inner: C,
    limiter: LlmLimiter,
}

impl<C> Limited<C> {
    /// Wrap `inner` so every call waits for a `limiter` slot.
    pub fn new(inner: C, limiter: LlmLimiter) -> Self {
        Self { inner, limiter }
    }
}

#[async_trait]
impl<C: LlmClient> LlmClient for Limited<C> {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let _permit = self.limiter.acquire().await?;
        self.inner.chat(request).await
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn supports_json_schema(&self) -> bool {
        self.inner.supports_json_schema()
    }
}

/// A shared running total of tokens, for budgets that span several operations (an agent run's
/// `maxCredits`) and for accounting on failure paths, where an operation returns only an error.
#[derive(Debug, Clone, Default)]
pub struct UsageMeter {
    total: Arc<Mutex<Usage>>,
}

impl UsageMeter {
    /// A meter at zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one call's usage.
    pub fn record(&self, usage: Usage) {
        *self.total.lock().unwrap_or_else(PoisonError::into_inner) += usage;
    }

    /// The total so far.
    #[must_use]
    pub fn snapshot(&self) -> Usage {
        *self.total.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An [`LlmClient`] that records every successful call's usage into a [`UsageMeter`].
#[derive(Debug, Clone)]
pub struct Metered<C> {
    inner: C,
    meter: UsageMeter,
}

impl<C> Metered<C> {
    /// Wrap `inner`, recording into `meter`.
    pub fn new(inner: C, meter: UsageMeter) -> Self {
        Self { inner, meter }
    }
}

#[async_trait]
impl<C: LlmClient> LlmClient for Metered<C> {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let response = self.inner.chat(request).await?;
        self.meter.record(response.usage);
        Ok(response)
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn supports_json_schema(&self) -> bool {
        self.inner.supports_json_schema()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::client::ChatMessage;

    /// Counts how many calls are in flight at once.
    #[derive(Debug, Default)]
    struct Gauge {
        current: AtomicUsize,
        peak: AtomicUsize,
    }

    #[async_trait]
    impl LlmClient for Gauge {
        async fn chat(&self, _request: ChatRequest) -> Result<ChatResponse, LlmError> {
            let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.current.fetch_sub(1, Ordering::SeqCst);
            Ok(ChatResponse {
                content: "ok".into(),
                usage: Usage {
                    prompt_tokens: 3,
                    completion_tokens: 1,
                    calls: 1,
                    estimated: false,
                },
                ..ChatResponse::default()
            })
        }

        fn model(&self) -> &str {
            "gauge"
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::user("hi")],
            ..ChatRequest::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn limiter_caps_concurrent_calls_and_meter_counts_them() {
        let gauge = Arc::new(Gauge::default());
        let meter = UsageMeter::new();
        let client = Arc::new(Limited::new(
            Metered::new(Arc::clone(&gauge), meter.clone()),
            LlmLimiter::new(2),
        ));
        let calls = (0..7).map(|_| {
            let client = Arc::clone(&client);
            async move { client.chat(request()).await }
        });
        let results = futures::future::join_all(calls).await;
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(gauge.peak.load(Ordering::SeqCst), 2);
        assert_eq!(meter.snapshot().calls, 7);
        assert_eq!(meter.snapshot().total_tokens(), 28);
    }

    #[test]
    fn zero_concurrency_still_allows_progress() {
        let limiter = LlmLimiter::new(0);
        assert_eq!(limiter.max(), 1);
        assert_eq!(limiter.available(), 1);
    }
}
