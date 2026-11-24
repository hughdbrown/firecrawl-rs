//! Delivers the webhook outbox, at least once, with the documented retry schedule.

use std::sync::Arc;
use std::time::Duration;

use fc_core::{Clock, ErrorCode};
use fc_net::WebhookClient;
use fc_store::{Delivery, Store, StoreError};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Delay before each retry after a failure (documented: 1, 5 and 15 minutes, then give up).
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
];

/// A claimed delivery is hidden from other claims this long. Longer than the 10 s receiver
/// limit, so it only comes back when the process died before recording the outcome.
const HOLD: Duration = Duration::from_secs(60);
const BATCH: usize = 16;

/// Delivers queued webhooks.
#[derive(Debug, Clone)]
pub struct WebhookDispatcher {
    store: Store,
    clock: Arc<dyn Clock>,
    client: WebhookClient,
    secret: Option<Arc<Vec<u8>>>,
}

impl WebhookDispatcher {
    /// `secret` signs each delivery; empty means unsigned.
    #[must_use]
    pub fn new(store: Store, clock: Arc<dyn Clock>, client: WebhookClient, secret: &str) -> Self {
        Self {
            store,
            clock,
            client,
            secret: (!secret.is_empty()).then(|| Arc::new(secret.as_bytes().to_vec())),
        }
    }

    /// Deliver what is due now. Returns how many deliveries were attempted.
    ///
    /// # Errors
    /// Database failures.
    pub async fn deliver_due(&self) -> Result<usize, StoreError> {
        let due = self
            .store
            .claim_deliveries(self.clock.now_utc(), HOLD, BATCH)
            .await?;
        let attempted = due.len();
        // shortcut: a batch takes as long as its slowest receiver (10 s at most), which delays the
        // next batch; deliver continuously if several users share a server.
        let mut tasks = JoinSet::new();
        for delivery in due {
            let this = self.clone();
            tasks.spawn(async move { this.deliver(&delivery).await });
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok(Err(e)) = joined {
                return Err(e);
            }
        }
        Ok(attempted)
    }

    async fn deliver(&self, delivery: &Delivery) -> Result<(), StoreError> {
        let sent = match Url::parse(&delivery.url) {
            Ok(url) => self
                .client
                .deliver(
                    &url,
                    delivery.body.as_bytes(),
                    &delivery.headers,
                    self.secret.as_deref().map(Vec::as_slice),
                )
                .await
                .map_err(|e| e.code),
            Err(_) => Err(ErrorCode::InvalidUrl),
        };
        let delivered = matches!(sent, Ok(status) if (200..300).contains(&status));
        // A destination or header the policy refuses will not become acceptable by waiting.
        let permanent = matches!(
            sent,
            Err(ErrorCode::UrlBlocked | ErrorCode::InvalidUrl | ErrorCode::BadRequest)
        );
        let retry_at = if delivered || permanent {
            None
        } else {
            usize::try_from(delivery.attempts)
                .ok()
                .and_then(|n| RETRY_DELAYS.get(n))
                .map(|delay| self.clock.now_utc() + *delay)
        };
        self.store
            .record_delivery(&delivery.id, delivered, retry_at)
            .await
    }

    /// Deliver until `shutdown` fires.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            let attempted = tokio::select! {
                () = shutdown.cancelled() => return,
                attempted = self.deliver_due() => attempted,
            };
            match attempted {
                Ok(BATCH) => continue,
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "webhook delivery failed"),
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.clock.sleep(Duration::from_millis(500)) => {}
            }
        }
    }
}
