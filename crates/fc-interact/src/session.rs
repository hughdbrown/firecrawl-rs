//! One browser session.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_browser::Page;
use fc_core::sandbox::{SandboxDialer, SandboxHandle, SandboxService, SandboxStream};
use fc_core::{Clock, FcError, FcResult, JobId, PrincipalId};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::cdp_proxy::CdpGate;
use crate::tokens::Tokens;

/// When a session was last used.
#[derive(Debug)]
pub(crate) struct Activity {
    clock: Arc<dyn Clock>,
    last: Mutex<(OffsetDateTime, Instant)>,
    busy: AtomicUsize,
}

impl Activity {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        let now = (clock.now_utc(), clock.instant());
        Self {
            clock,
            last: Mutex::new(now),
            busy: AtomicUsize::new(0),
        }
    }

    pub(crate) fn touch(&self) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) =
            (self.clock.now_utc(), self.clock.instant());
    }

    pub(crate) fn last(&self) -> (OffsetDateTime, Instant) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep the session from counting as idle until the guard drops.
    pub(crate) fn busy(self: &Arc<Self>) -> Busy {
        self.touch();
        self.busy.fetch_add(1, Ordering::SeqCst);
        Busy(self.clone())
    }
}

pub(crate) struct Busy(Arc<Activity>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// A live browser session, owned by its principal.
#[derive(Debug)]
pub struct Session {
    pub id: JobId,
    pub principal: PrincipalId,
    /// The scrape it continues, for scrape-bound sessions.
    pub scrape_id: Option<JobId>,
    pub zero_data_retention: bool,
    pub stream_web_view: bool,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub(crate) started: Instant,
    pub(crate) ttl: Duration,
    pub(crate) activity_ttl: Duration,
    pub(crate) activity: Arc<Activity>,
    pub(crate) page: Arc<dyn Page>,
    pub(crate) tokens: Tokens,
    pub(crate) closed: CancellationToken,
    pub(crate) ending: AtomicBool,
    pub(crate) run_lock: tokio::sync::Mutex<()>,
    pub(crate) sandbox: tokio::sync::Mutex<Option<Arc<dyn SandboxHandle>>>,
    pub(crate) prompted: AtomicBool,
    /// Profile directory this session writes to.
    pub(crate) profile: Option<PathBuf>,
    pub(crate) gate: Option<CdpGate>,
}

impl Session {
    /// Why the session has expired at `now`, if it has.
    pub(crate) fn expired(&self, now: Instant) -> Option<&'static str> {
        if now.saturating_duration_since(self.started) >= self.ttl {
            return Some("ttl");
        }
        let idle = now.saturating_duration_since(self.activity.last().1);
        (self.activity.busy.load(Ordering::SeqCst) == 0 && idle >= self.activity_ttl)
            .then_some("inactivity")
    }

    /// When the session was last used.
    #[must_use]
    pub fn last_activity(&self) -> OffsetDateTime {
        self.activity.last().0
    }

    /// Filtered DevTools access.
    ///
    /// # Errors
    /// When the browser offers none.
    pub fn gate(&self) -> FcResult<&CdpGate> {
        self.gate.as_ref().ok_or_else(|| {
            FcError::new(
                fc_core::ErrorCode::BadGateway,
                "the browser offers no DevTools access",
            )
        })
    }

    /// Fires when the session ends.
    #[must_use]
    pub fn closed(&self) -> &CancellationToken {
        &self.closed
    }

    /// Note that the session is being used.
    pub fn touch(&self) {
        self.activity.touch();
    }
}

/// The services of one session's sandbox.
#[derive(Debug)]
pub(crate) struct SessionDialer {
    pub(crate) gate: Option<CdpGate>,
    pub(crate) egress: Arc<dyn SandboxDialer>,
    pub(crate) closed: CancellationToken,
}

#[async_trait::async_trait]
impl SandboxDialer for SessionDialer {
    async fn dial(&self, service: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
        if self.closed.is_cancelled() {
            return Err(FcError::internal("the session has ended"));
        }
        match service {
            SandboxService::Egress => self.egress.dial(service).await,
            SandboxService::Cdp => {
                let gate = self
                    .gate
                    .clone()
                    .ok_or_else(|| FcError::internal("no DevTools access"))?;
                let (theirs, ours) = tokio::io::duplex(256 * 1024);
                tokio::spawn(async move { gate.serve_stream(ours).await });
                Ok(Box::new(theirs))
            }
        }
    }
}
