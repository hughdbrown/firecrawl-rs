//! Sessions: creation, continuation of scrapes, execution, limits, expiry and shutdown.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_browser::{BrowserBackend, BrowserState, Page, PageSpec, RetentionSink, ScrapeTrace};
use fc_core::config::Config;
use fc_core::sandbox::{CodeRun, Sandbox, SandboxDialer, SandboxHandle, sandbox_unavailable};
use fc_core::{Clock, EffectMarker, ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_llm::{LlmError, LlmRuntime, UsageMeter};
use fc_policy::profile::check_code_execution;
use fc_store::{InteractRecord, ReplaySealer, Store, StoreError, StoredScrape};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cdp_proxy::CdpGate;
use crate::live;
use crate::prompt::{self, PromptLimits};
use crate::replay::ReplayState;
use crate::session::{Activity, Session, SessionDialer};
use crate::tokens::{Scope, Tokens};

const SWEEP_EVERY: Duration = Duration::from_secs(1);
/// How often this process tells the others sharing its database that its sessions are alive,
/// and after how long without that a process counts as gone.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
const OWNER_GONE_AFTER: Duration = Duration::from_secs(60);
const PURGE_EVERY: Duration = Duration::from_secs(600);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(20);
const RUN_DRAIN: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_secs(3);

/// What an interact service is made of.
#[derive(Debug, Clone)]
pub struct InteractParts {
    pub config: Arc<Config>,
    pub store: Store,
    pub clock: Arc<dyn Clock>,
    pub browser: Arc<dyn BrowserBackend>,
    pub sandbox: Arc<dyn Sandbox>,
    /// Opens `SandboxService::Egress` streams (an enforcing egress proxy).
    pub egress: Arc<dyn SandboxDialer>,
    /// The model behind prompt mode.
    pub llm: Option<LlmRuntime>,
    /// Secret the replay sealing key is derived from. Empty: a key that dies with the process.
    pub replay_secret: String,
    /// Whether this process serves the sessions' URLs (the CLI and `mcp` over stdio don't).
    pub serves_urls: bool,
}

/// A standalone session to create.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub ttl: Duration,
    pub activity_ttl: Duration,
    pub stream_web_view: bool,
    pub zero_data_retention: bool,
    pub spec: PageSpec,
}

/// Something to run in a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Work {
    Code(CodeRun),
    Prompt { task: String, timeout: Duration },
}

/// A scrape-bound interact call.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeCall {
    pub work: Work,
    pub zero_data_retention: bool,
    pub record_session: bool,
    pub has_profile: bool,
    /// Page for a fresh session when the scrape has no replay context.
    pub url: Option<Url>,
}

/// The outcome of some work, in the contract's terms.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkOutput {
    pub success: bool,
    pub output: Option<String>,
    pub stdout: String,
    pub result: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub error: Option<String>,
}

/// A session's URLs. The live-view ones are absent when it streams no web view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUrls {
    pub cdp: String,
    pub live: Option<String>,
    pub control: Option<String>,
}

/// One entry of a session listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub record: InteractRecord,
    /// Present while the session is active.
    pub urls: Option<SessionUrls>,
}

/// What ending a session reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ended {
    pub duration: Duration,
    pub credits: u64,
}

#[derive(Debug, Default)]
struct Registry {
    sessions: HashMap<JobId, Arc<Session>>,
    /// Principals of sessions being opened, which count against the limits.
    starting: Vec<PrincipalId>,
    /// Profile directories sessions are writing to.
    profiles: HashSet<PathBuf>,
}

#[derive(Debug)]
struct Warm {
    trace: ScrapeTrace,
    page: Box<dyn Page>,
    since: Instant,
    job_expires: OffsetDateTime,
}

#[derive(Debug)]
struct Inner {
    parts: InteractParts,
    /// This process, in the session records of a database other processes may share.
    owner: String,
    sealer: ReplaySealer,
    registry: Mutex<Registry>,
    warm: Mutex<Vec<Warm>>,
    /// Serializes session creation per scrape.
    opening: Mutex<HashMap<JobId, Arc<tokio::sync::Mutex<()>>>>,
    closed: AtomicBool,
}

/// The interact service. Cheap to clone.
#[derive(Debug, Clone)]
pub struct InteractService {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn storage(error: StoreError) -> FcError {
    tracing::error!(%error, "interact storage");
    FcError::internal("Internal Server Error")
}

fn elsewhere() -> FcError {
    FcError::new(
        ErrorCode::Conflict,
        "This browser session is held by another ferrocrawl process using the same database. \
         Call the process that created it.",
    )
}

fn gone() -> FcError {
    FcError::new(ErrorCode::Gone, "Browser session has been destroyed.")
}

fn no_session() -> FcError {
    FcError::new(ErrorCode::NotFound, "Browser session not found.")
}

fn no_replay() -> FcError {
    FcError::new(
        ErrorCode::Conflict,
        "Replay context is unavailable for this scrape job. Please rerun the scrape, or pass \
         `url` to open that page in a new session.",
    )
}

fn zdr_rejects(field: &str) -> FcError {
    FcError::bad_request(format!("`{field}` is not available with zeroDataRetention"))
}

fn recordings_unavailable(zdr: bool) -> FcError {
    if zdr {
        zdr_rejects("recordSession")
    } else {
        FcError::not_implemented("recordSession")
    }
}

/// Reject a standalone request's docs-only fields (§2.7).
///
/// # Errors
/// 400 for `recordSession` or `profile` under ZDR, `FEATURE_NOT_IMPLEMENTED` for
/// `recordSession` otherwise.
pub fn check_session_fields(zdr: bool, record_session: bool, has_profile: bool) -> FcResult<()> {
    if record_session {
        return Err(recordings_unavailable(zdr));
    }
    if zdr && has_profile {
        return Err(zdr_rejects("profile"));
    }
    Ok(())
}

/// Frees a reserved session slot when opening fails.
struct Reservation {
    inner: Arc<Inner>,
    principal: PrincipalId,
    profile: Option<PathBuf>,
    open: bool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut registry = lock(&self.inner.registry);
        if let Some(at) = registry.starting.iter().position(|p| *p == self.principal) {
            registry.starting.swap_remove(at);
        }
        if !self.open
            && let Some(profile) = &self.profile
        {
            registry.profiles.remove(profile);
        }
    }
}

/// Where a session starts.
struct Start {
    warm: Option<Warm>,
    spec: PageSpec,
    state: Option<BrowserState>,
    url: Option<Url>,
}

/// Marks an execution's side effects durably.
#[derive(Debug)]
struct DurableMarker {
    store: Store,
    clock: Arc<dyn Clock>,
    execution: JobId,
    session: JobId,
    kind: &'static str,
}

#[async_trait::async_trait]
impl EffectMarker for DurableMarker {
    async fn mark(&self) -> FcResult<()> {
        self.store
            .mark_interact_effects(
                self.execution,
                self.session,
                self.kind,
                self.clock.now_utc(),
            )
            .await
            .map_err(storage)
    }
}

impl InteractService {
    /// Build the service.
    ///
    /// # Errors
    /// When no sealing key can be made.
    pub fn new(parts: InteractParts) -> FcResult<Self> {
        let sealer = ReplaySealer::new(&parts.replay_secret).map_err(storage)?;
        Ok(Self {
            inner: Arc::new(Inner {
                parts,
                owner: format!("{:032x}", rand::random::<u128>()),
                sealer,
                registry: Mutex::default(),
                warm: Mutex::default(),
                opening: Mutex::default(),
                closed: AtomicBool::new(false),
            }),
        })
    }

    /// The browser everything else must use: opening a page through it evicts warm contexts
    /// under pressure and respects the profiles sessions are writing to.
    #[must_use]
    pub fn backend(&self) -> Arc<dyn BrowserBackend> {
        Arc::new(SessionBackend {
            service: self.clone(),
        })
    }

    /// Receives finished scrapes.
    #[must_use]
    pub fn retention(&self) -> Arc<dyn RetentionSink> {
        Arc::new(self.clone())
    }

    fn parts(&self) -> &InteractParts {
        &self.inner.parts
    }

    fn now(&self) -> (OffsetDateTime, Instant) {
        (self.parts().clock.now_utc(), self.parts().clock.instant())
    }

    fn retention_end(&self) -> OffsetDateTime {
        self.parts().clock.now_utc()
            + Duration::from_secs(
                self.parts()
                    .config
                    .storage
                    .job_retention_hours
                    .saturating_mul(3600),
            )
    }

    // ----- warm contexts ---------------------------------------------------------------------

    /// Keep a scrape's replay state. An existing one keeps its expiry.
    async fn persist(
        &self,
        scrape: JobId,
        principal: &PrincipalId,
        state: &ReplayState,
        until: OffsetDateTime,
    ) {
        let Ok(bytes) = serde_json::to_vec(state) else {
            return;
        };
        let stored = self
            .parts()
            .store
            .put_replay(&self.inner.sealer, scrape, principal, &bytes, until)
            .await;
        if let Err(error) = stored {
            tracing::warn!(%error, "a scrape's replay state was not kept");
        }
    }

    /// Serialize a warm context and close it.
    async fn evict(&self, warm: Warm, reason: &str) {
        tracing::debug!(scrape = %warm.trace.scrape_id, reason, "serializing a warm context");
        // A page that can't answer any more leaves the state saved when it was retained.
        if let Ok(state) = warm.page.export_state().await {
            let replay = ReplayState::new(&warm.trace, Some(&state));
            let trace = &warm.trace;
            self.persist(trace.scrape_id, &trace.principal, &replay, warm.job_expires)
                .await;
        }
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, warm.page.close()).await;
    }

    fn take_warm(&self, pick: impl Fn(&Warm) -> bool) -> Option<Warm> {
        let mut warm = lock(&self.inner.warm);
        let at = warm.iter().position(pick)?;
        Some(warm.remove(at))
    }

    /// Make room for a page: warm contexts go first, oldest first.
    async fn make_room(&self, spec: &PageSpec) -> FcResult<()> {
        if let Some(profile) = &spec.profile {
            // A warm context with this profile would hide its changes, or hold its lock.
            while let Some(warm) = self.take_warm(|w| {
                w.trace
                    .spec
                    .profile
                    .as_ref()
                    .is_some_and(|p| p.dir == profile.dir)
            }) {
                self.evict(warm, "profile").await;
            }
        }
        loop {
            let browser = &self.parts().browser;
            let full = browser.free_pages() == Some(0);
            let profiles_full = spec.profile.is_some() && browser.free_profile_pages() == Some(0);
            if !full && !profiles_full {
                return Ok(());
            }
            let victim = self.take_warm(|w| !profiles_full || w.trace.spec.profile.is_some());
            match victim {
                Some(warm) => self.evict(warm, "pressure").await,
                None => return Ok(()),
            }
        }
    }

    // ----- sessions --------------------------------------------------------------------------

    fn reserve(&self, principal: &PrincipalId, spec: &PageSpec) -> FcResult<Reservation> {
        let limits = &self.parts().config.interact;
        // Sessions never take the last page, so scrapes always make progress.
        let pages = self.parts().config.budgets.max_browser_pages;
        let max = limits.max_sessions.min(pages.saturating_sub(1).max(1));
        let mut registry = lock(&self.inner.registry);
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(FcError::unavailable(
                "interact",
                "the server is shutting down",
            ));
        }
        let active = registry.sessions.len() + registry.starting.len();
        let own = registry
            .sessions
            .values()
            .filter(|s| s.principal == *principal)
            .count()
            + registry.starting.iter().filter(|p| *p == principal).count();
        if active >= max || own >= limits.max_sessions_per_principal {
            return Err(FcError::new(
                ErrorCode::ConcurrencyLimited,
                "You have reached the maximum number of active browser sessions.",
            ));
        }
        let profile = spec
            .profile
            .as_ref()
            .filter(|p| p.save_changes)
            .map(|p| p.dir.clone());
        if let Some(profile) = &profile
            && !registry.profiles.insert(profile.clone())
        {
            return Err(profile_in_use());
        }
        registry.starting.push(principal.clone());
        Ok(Reservation {
            inner: self.inner.clone(),
            principal: principal.clone(),
            profile,
            open: false,
        })
    }

    async fn open_page(&self, start: Start) -> FcResult<Arc<dyn Page>> {
        let config = &self.parts().config;
        let limit = Duration::from_millis(config.fetch.timeouts_ms.page_deadline);
        if let Some(warm) = start.warm {
            return Ok(Arc::from(warm.page));
        }
        self.make_room(&start.spec).await?;
        let opening = async {
            let page: Arc<dyn Page> = Arc::from(self.parts().browser.open(&start.spec).await?);
            let prepared = async {
                if let Some(state) = &start.state {
                    page.import_state(state).await?;
                }
                if let Some(url) = &start.url {
                    page.navigate(url, limit).await?;
                    page.settle(SETTLE).await;
                }
                Ok(())
            };
            match prepared.await {
                Ok(()) => Ok(page),
                Err(e) => {
                    page.close().await;
                    Err(e)
                }
            }
        };
        match tokio::time::timeout(limit, opening).await {
            Ok(result) => result,
            Err(_) if start.spec.profile.is_some() => Err(profile_in_use()),
            Err(_) => Err(FcError::new(
                ErrorCode::GatewayTimeout,
                "the browser session could not be opened in time",
            )),
        }
    }

    async fn start_session(
        &self,
        principal: &PrincipalId,
        scrape_id: Option<JobId>,
        options: &NewSession,
        start: Start,
    ) -> FcResult<Arc<Session>> {
        self.prune();
        let mut reservation = match self.reserve(principal, &start.spec) {
            Ok(reservation) => reservation,
            Err(e) => {
                // It stays warm for a later call.
                if let Some(page) = start.warm {
                    lock(&self.inner.warm).push(page);
                }
                return Err(e);
            }
        };
        let page = self.open_page(start).await?;
        let (now, instant) = self.now();
        let activity = Arc::new(Activity::new(self.parts().clock.clone()));
        let closed = CancellationToken::new();
        let touch = activity.clone();
        let gate = page.cdp_access().map(|access| {
            CdpGate::new(
                access,
                self.parts().config.interact.max_pages_per_session,
                closed.clone(),
                Arc::new(move || touch.touch()),
            )
        });
        let session = Arc::new(Session {
            id: JobId::new(),
            principal: principal.clone(),
            scrape_id,
            zero_data_retention: options.zero_data_retention,
            stream_web_view: options.stream_web_view,
            created_at: now,
            expires_at: now + options.ttl,
            started: instant,
            ttl: options.ttl,
            activity_ttl: options.activity_ttl,
            activity,
            page,
            tokens: Tokens::generate(),
            closed,
            ending: AtomicBool::new(false),
            run_lock: tokio::sync::Mutex::default(),
            sandbox: tokio::sync::Mutex::default(),
            prompted: AtomicBool::new(false),
            profile: reservation.profile.clone(),
            gate,
        });
        let record = record_of(&session, &self.inner.owner);
        if let Err(e) = self
            .parts()
            .store
            .put_interact_session(&record, self.retention_end())
            .await
        {
            session.page.close().await;
            return Err(storage(e));
        }
        reservation.open = true;
        lock(&self.inner.registry)
            .sessions
            .insert(session.id, session.clone());
        drop(reservation);
        tracing::info!(session = %session.id, scrape = ?scrape_id, zdr = session.zero_data_retention,
            "interact session started");
        Ok(session)
    }

    /// Create a standalone session.
    ///
    /// # Errors
    /// The session limits, a profile in use, or no isolated browser.
    pub async fn create(
        &self,
        principal: &PrincipalId,
        new: &NewSession,
    ) -> FcResult<Arc<Session>> {
        let start = Start {
            warm: None,
            spec: new.spec.clone(),
            state: None,
            url: None,
        };
        self.start_session(principal, None, new, start).await
    }

    /// The principal's live session `id`. A destroyed one is `410`, one held by another process
    /// `409`; unknown and foreign IDs are the same `404`.
    async fn own_session(&self, principal: &PrincipalId, id: &str) -> FcResult<Arc<Session>> {
        self.prune();
        let id: JobId = id.parse().map_err(|_| no_session())?;
        let found = lock(&self.inner.registry).sessions.get(&id).cloned();
        if let Some(session) = found {
            return if session.principal == *principal {
                Ok(session)
            } else {
                Err(no_session())
            };
        }
        match self
            .parts()
            .store
            .interact_session(id, principal)
            .await
            .map_err(storage)?
        {
            // One of this process's that is no longer registered is being torn down.
            Some(record) if record.active && record.owner != self.inner.owner => Err(elsewhere()),
            Some(_) => Err(gone()),
            None => Err(no_session()),
        }
    }

    fn scrape_session(&self, principal: &PrincipalId, scrape: JobId) -> Option<Arc<Session>> {
        lock(&self.inner.registry)
            .sessions
            .values()
            .find(|s| s.scrape_id == Some(scrape) && s.principal == *principal)
            .cloned()
    }

    /// Run code in a standalone (or scrape-bound) session.
    ///
    /// # Errors
    /// 404/410 for the session, and everything [`InteractService::interact`] documents for work.
    pub async fn execute(
        &self,
        principal: &PrincipalId,
        session: &str,
        work: Work,
    ) -> FcResult<WorkOutput> {
        let session = self.own_session(principal, session).await?;
        self.check_work(&work, session.zero_data_retention).await?;
        self.run(session, work).await
    }

    /// Interact with a scrape, continuing its session or starting one (§2.7).
    ///
    /// `check_url` vets a fresh start URL (policy, robots) before a session is opened on it.
    ///
    /// # Errors
    /// 404 for an unknown, foreign or expired scrape; 409 when there is nothing to continue or
    /// a live session can't switch to ZDR; 400/501 for fields a mode rejects; the work's own
    /// requirements (`SECURITY_PROFILE_FORBIDDEN`, `SANDBOX_UNAVAILABLE`, LLM errors); 429 at
    /// the session limits; 410 when the session is destroyed meanwhile.
    pub async fn interact(
        &self,
        principal: &PrincipalId,
        scrape_id: JobId,
        scrape: &StoredScrape,
        call: ScrapeCall,
        check_url: impl AsyncFnOnce(&Url) -> FcResult<()>,
    ) -> FcResult<(Arc<Session>, WorkOutput)> {
        self.prune();
        let gate = {
            let mut opening = lock(&self.inner.opening);
            opening.retain(|_, gate| Arc::strong_count(gate) > 1);
            opening.entry(scrape_id).or_default().clone()
        };
        let guard = gate.lock().await;
        let existing = self.scrape_session(principal, scrape_id);
        let zdr = call.zero_data_retention
            || scrape.zero_data_retention
            || existing.as_ref().is_some_and(|s| s.zero_data_retention);
        if call.record_session {
            return Err(recordings_unavailable(zdr));
        }
        if call.has_profile {
            return Err(if zdr {
                zdr_rejects("profile")
            } else {
                FcError::bad_request(
                    "`profile` is inherited from the scrape; set it on the scrape request",
                )
            });
        }
        if let Some(session) = &existing
            && call.zero_data_retention
            && !session.zero_data_retention
        {
            return Err(FcError::new(
                ErrorCode::Conflict,
                "This session was started without zero data retention and can't be switched. \
                 Stop it and start a new one with zeroDataRetention: true.",
            ));
        }
        self.check_work(&call.work, zdr).await?;
        let session = match existing {
            Some(session) => session,
            None => {
                self.continue_scrape(principal, scrape_id, scrape, &call, zdr, check_url)
                    .await?
            }
        };
        drop(guard);
        let output = self.run(session.clone(), call.work).await?;
        Ok((session, output))
    }

    async fn continue_scrape(
        &self,
        principal: &PrincipalId,
        scrape_id: JobId,
        scrape: &StoredScrape,
        call: &ScrapeCall,
        zdr: bool,
        check_url: impl AsyncFnOnce(&Url) -> FcResult<()>,
    ) -> FcResult<Arc<Session>> {
        let config = &self.parts().config;
        let mut options = NewSession {
            ttl: Duration::from_secs(config.interact.session_ttl_secs),
            activity_ttl: Duration::from_secs(config.interact.activity_ttl_secs),
            stream_web_view: true,
            zero_data_retention: zdr,
            spec: PageSpec::default(),
        };
        // A ZDR scrape has nothing to continue from, whatever else may be stored.
        let replay = if scrape.zero_data_retention {
            None
        } else {
            let now = self.parts().clock.instant();
            if let Some(cooled) =
                self.take_warm(|w| w.trace.scrape_id == scrape_id && self.cooled(w, now))
            {
                self.evict(cooled, "ttl").await;
            }
            self.replay(principal, scrape_id).await?
        };
        let Some(replay) = replay else {
            let Some(url) = &call.url else {
                return Err(no_replay());
            };
            check_url(url).await?;
            options.spec.user_agent = Some(config.fetch.user_agent.clone());
            options.spec.block_ads = true;
            let start = Start {
                warm: None,
                spec: options.spec.clone(),
                state: None,
                url: Some(url.clone()),
            };
            return self
                .start_session(principal, Some(scrape_id), &options, start)
                .await
                .map_err(not_initialized);
        };
        if zdr && replay.has_profile() {
            return Err(zdr_rejects("profile"));
        }
        options.spec = replay.spec();
        let warm =
            self.take_warm(|w| w.trace.scrape_id == scrape_id && w.trace.principal == *principal);
        // The browser may have been restarted under it.
        let warm = match warm {
            Some(warm) if warm.page.url().await.is_err() => {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, warm.page.close()).await;
                None
            }
            warm => warm,
        };
        tracing::info!(scrape = %scrape_id, mode = if warm.is_some() { "warm" } else { "replay" },
            "continuing a scrape");
        let start = Start {
            warm,
            spec: options.spec.clone(),
            state: replay.browser_state(),
            url: Some(
                Url::parse(&replay.url)
                    .map_err(|_| FcError::internal("stored replay URL is invalid"))?,
            ),
        };
        self.start_session(principal, Some(scrape_id), &options, start)
            .await
            .map_err(not_initialized)
    }

    async fn replay(
        &self,
        principal: &PrincipalId,
        scrape: JobId,
    ) -> FcResult<Option<ReplayState>> {
        let stored = self
            .parts()
            .store
            .get_replay(
                &self.inner.sealer,
                scrape,
                principal,
                self.parts().clock.now_utc(),
            )
            .await
            .map_err(storage)?;
        Ok(stored.and_then(|bytes| serde_json::from_slice(&bytes).ok()))
    }

    // ----- work ------------------------------------------------------------------------------

    /// Refuse work that can't run here, before a session is opened for it.
    async fn check_work(&self, work: &Work, zdr: bool) -> FcResult<()> {
        match work {
            Work::Code(_) => {
                check_code_execution(&self.parts().config.security)?;
                self.parts()
                    .sandbox
                    .availability()
                    .await
                    .map_err(|reason| sandbox_unavailable(&reason))
            }
            Work::Prompt { .. } => {
                let llm = self.llm()?;
                if zdr {
                    llm.require_zdr(&llm.endpoint())?;
                }
                Ok(())
            }
        }
    }

    fn llm(&self) -> FcResult<&LlmRuntime> {
        self.parts()
            .llm
            .as_ref()
            .ok_or_else(|| LlmError::Disabled("no model is configured".into()).into())
    }

    /// Run work in its own task: a caller that disconnects doesn't abandon it half-way.
    async fn run(&self, session: Arc<Session>, work: Work) -> FcResult<WorkOutput> {
        let service = self.clone();
        tokio::spawn(async move { service.run_in(session, work).await })
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "an interact execution task failed");
                FcError::internal("Internal Server Error")
            })?
    }

    async fn run_in(&self, session: Arc<Session>, work: Work) -> FcResult<WorkOutput> {
        let _turn = tokio::select! {
            biased;
            () = session.closed.cancelled() => return Err(gone()),
            turn = session.run_lock.lock() => turn,
        };
        if session.closed.is_cancelled() {
            return Err(gone());
        }
        let _busy = session.activity.busy();
        let execution = JobId::new();
        let result = tokio::select! {
            biased;
            () = session.closed.cancelled() => Err(gone()),
            result = self.perform(&session, execution, work) => result,
        };
        let outcome = match &result {
            Ok(out) if out.killed => "killed",
            Ok(_) => "completed",
            Err(e) if matches!(e.code, ErrorCode::Gone | ErrorCode::ActionOutcomeUnknown) => {
                "unknown"
            }
            Err(_) => "failed",
        };
        if let Err(error) = self
            .parts()
            .store
            .finish_interact_execution(execution, outcome, self.parts().clock.now_utc())
            .await
        {
            tracing::warn!(%error, "recording an execution's outcome");
        }
        result
    }

    async fn perform(
        &self,
        session: &Arc<Session>,
        execution: JobId,
        work: Work,
    ) -> FcResult<WorkOutput> {
        let marker = |kind| DurableMarker {
            store: self.parts().store.clone(),
            clock: self.parts().clock.clone(),
            execution,
            session: session.id,
            kind,
        };
        match work {
            Work::Code(run) => {
                let sandbox = self.sandbox(session).await?;
                // From here on the code may have run, so nothing below is ever repeated.
                marker("code").mark().await?;
                let ran = sandbox.run(&run).await;
                if !sandbox.is_alive() {
                    session.sandbox.lock().await.take();
                    sandbox.stop().await;
                }
                let out = ran?;
                Ok(WorkOutput {
                    success: out.exit_code == Some(0) && out.error.is_none() && !out.killed,
                    output: None,
                    result: out.result.unwrap_or_else(|| out.stdout.clone()),
                    stdout: out.stdout,
                    stderr: out.stderr,
                    exit_code: out.exit_code,
                    killed: out.killed,
                    error: out.error,
                })
            }
            Work::Prompt { task, timeout } => {
                let llm = self.llm()?;
                let limits = &self.parts().config.interact;
                session.prompted.store(true, Ordering::SeqCst);
                let out = prompt::run(
                    session.page.as_ref(),
                    llm.client(&UsageMeter::new()).as_ref(),
                    &llm.settings(),
                    &task,
                    PromptLimits {
                        max_steps: limits.prompt_max_steps,
                        max_tokens: limits.prompt_max_tokens,
                        timeout,
                    },
                    &marker("prompt"),
                )
                .await?;
                let success = out.error.is_none() && !out.killed;
                Ok(WorkOutput {
                    success,
                    output: out.output,
                    stdout: String::new(),
                    result: out.snapshot,
                    stderr: String::new(),
                    exit_code: Some(i32::from(!success)),
                    killed: out.killed,
                    error: out.error,
                })
            }
        }
    }

    /// The session's sandbox, started on first use. Nothing has run yet, so a failed start is
    /// tried once more.
    async fn sandbox(&self, session: &Arc<Session>) -> FcResult<Arc<dyn SandboxHandle>> {
        let mut slot = session.sandbox.lock().await;
        if let Some(sandbox) = slot.as_ref().filter(|s| s.is_alive()) {
            return Ok(sandbox.clone());
        }
        let dialer: Arc<dyn SandboxDialer> = Arc::new(SessionDialer {
            gate: session.gate.clone(),
            egress: self.parts().egress.clone(),
            closed: session.closed.clone(),
        });
        let started = match self.parts().sandbox.start(dialer.clone()).await {
            Ok(handle) => handle,
            Err(_) => self.parts().sandbox.start(dialer).await?,
        };
        let sandbox: Arc<dyn SandboxHandle> = Arc::from(started);
        *slot = Some(sandbox.clone());
        Ok(sandbox)
    }

    // ----- ending ----------------------------------------------------------------------------

    fn ended(&self, session: &Session) -> Ended {
        let duration = self
            .parts()
            .clock
            .instant()
            .saturating_duration_since(session.started);
        // Compute units per minute as documented, prorated by the second, one minute minimum.
        let per_minute = if session.prompted.load(Ordering::SeqCst) {
            7
        } else {
            2
        } + if session.zero_data_retention { 2 } else { 0 };
        let seconds = duration.as_secs().max(60);
        Ended {
            duration,
            credits: (seconds * per_minute).div_ceil(60),
        }
    }

    /// Cut a session off: from here on it can't be found and its clients are disconnected. Only
    /// the first call returns something; its caller must see [`Self::tear_down`] through.
    fn cut_off(&self, session: &Session) -> Option<Ended> {
        if session.ending.swap(true, Ordering::SeqCst) {
            return None;
        }
        lock(&self.inner.registry).sessions.remove(&session.id);
        session.closed.cancel();
        Some(self.ended(session))
    }

    /// What a scrape's session did stays with the scrape when the session was not stopped by its
    /// caller: the next one starts from its cookies, storage and address (§2.7, the serialized
    /// row). This is also what carries a session from one CLI invocation to the next.
    async fn keep_progress(&self, session: &Session) {
        let Some(scrape) = session.scrape_id.filter(|_| !session.zero_data_retention) else {
            return;
        };
        let Ok(Some(mut replay)) = self.replay(&session.principal, scrape).await else {
            return;
        };
        if let Ok(Ok(state)) = tokio::time::timeout(SETTLE, session.page.export_state()).await {
            replay.update(&state);
            self.persist(scrape, &session.principal, &replay, self.retention_end())
                .await;
        }
    }

    async fn tear_down(&self, session: &Session, reason: &str) {
        // Work notices the cancellation; its sandbox is stopped either way.
        let turn = tokio::time::timeout(RUN_DRAIN, session.run_lock.lock()).await;
        if let Some(sandbox) = session.sandbox.lock().await.take() {
            sandbox.stop().await;
        }
        drop(turn);
        if !matches!(reason, "deleted" | "stopped") {
            self.keep_progress(session).await;
        }
        // Closing saves a writable profile.
        if tokio::time::timeout(CLOSE_TIMEOUT, session.page.close())
            .await
            .is_err()
        {
            tracing::warn!(session = %session.id, "a session's page did not close in time");
        }
        if let Some(profile) = &session.profile {
            lock(&self.inner.registry).profiles.remove(profile);
        }
        let now = self.parts().clock.now_utc();
        if let Err(error) = self
            .parts()
            .store
            .end_interact_session(
                session.id,
                reason,
                session.last_activity(),
                now,
                self.retention_end(),
            )
            .await
        {
            tracing::warn!(%error, "recording the end of a session");
        }
        tracing::info!(session = %session.id, reason, "interact session ended");
    }

    async fn end(&self, session: &Session, reason: &str) -> Option<Ended> {
        let ended = self.cut_off(session)?;
        self.tear_down(session, reason).await;
        Some(ended)
    }

    /// Cut off the sessions that have expired.
    fn expire(&self) -> Vec<(Arc<Session>, &'static str)> {
        let now = self.parts().clock.instant();
        let expired: Vec<_> = lock(&self.inner.registry)
            .sessions
            .values()
            .filter_map(|s| s.expired(now).map(|reason| (s.clone(), reason)))
            .collect();
        expired
            .into_iter()
            .filter(|(session, _)| self.cut_off(session).is_some())
            .collect()
    }

    /// Enforce expiry on a request path, without making the request wait for the teardown.
    fn prune(&self) {
        for (session, reason) in self.expire() {
            let service = self.clone();
            tokio::spawn(async move { service.tear_down(&session, reason).await });
        }
    }

    /// Delete a session. Deleting an already destroyed one succeeds again.
    ///
    /// # Errors
    /// 404 for an unknown or foreign ID.
    pub async fn delete(&self, principal: &PrincipalId, id: &str) -> FcResult<Ended> {
        let session = match self.own_session(principal, id).await {
            Ok(session) => session,
            Err(e) if e.code == ErrorCode::Gone => {
                return self.past_end(principal, id).await;
            }
            Err(e) => return Err(e),
        };
        match self.end(&session, "deleted").await {
            Some(ended) => Ok(ended),
            None => Ok(self.ended(&session)),
        }
    }

    async fn past_end(&self, principal: &PrincipalId, id: &str) -> FcResult<Ended> {
        let id: JobId = id.parse().map_err(|_| no_session())?;
        let record = self
            .parts()
            .store
            .interact_session(id, principal)
            .await
            .map_err(storage)?
            .ok_or_else(no_session)?;
        let until = record.destroyed_at.unwrap_or(record.last_activity);
        Ok(Ended {
            duration: Duration::try_from(until - record.created_at).unwrap_or_default(),
            // It was accounted for when it ended.
            credits: 0,
        })
    }

    /// Stop the session bound to a scrape. One that ended by itself (expired, or held by a CLI
    /// command that has exited) can still be stopped, once.
    ///
    /// # Errors
    /// 404 when there is none; 409 when another process holds it.
    pub async fn stop_scrape(&self, principal: &PrincipalId, scrape: JobId) -> FcResult<()> {
        self.prune();
        if let Some(session) = self.scrape_session(principal, scrape) {
            self.end(&session, "stopped").await;
            return Ok(());
        }
        let store = &self.parts().store;
        let last = store
            .interact_sessions(principal)
            .await
            .map_err(storage)?
            .into_iter()
            .find(|record| record.scrape_id == Some(scrape))
            .ok_or_else(no_session)?;
        if last.active && last.owner != self.inner.owner {
            return Err(elsewhere());
        }
        if last.reason.as_deref() == Some("stopped") {
            return Err(no_session());
        }
        let ended = last.destroyed_at.unwrap_or(last.last_activity);
        store
            .end_interact_session(
                last.id,
                "stopped",
                last.last_activity,
                ended,
                self.retention_end(),
            )
            .await
            .map_err(storage)
    }

    /// The principal's sessions, newest first.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn list(
        &self,
        principal: &PrincipalId,
        active: Option<bool>,
    ) -> FcResult<Vec<SessionEntry>> {
        self.prune();
        let records = self
            .parts()
            .store
            .interact_sessions(principal)
            .await
            .map_err(storage)?;
        let live: HashMap<JobId, Arc<Session>> = lock(&self.inner.registry).sessions.clone();
        Ok(records
            .into_iter()
            .map(|mut record| match live.get(&record.id) {
                Some(session) => {
                    record.active = true;
                    record.last_activity = session.last_activity();
                    SessionEntry {
                        record,
                        urls: self.urls(session),
                    }
                }
                // Destroyed, or held by another process: only that one can make its URLs.
                None => {
                    record.active &= record.owner != self.inner.owner;
                    SessionEntry { record, urls: None }
                }
            })
            .filter(|entry| active.is_none_or(|a| a == entry.record.active))
            .collect())
    }

    // ----- access by URL ---------------------------------------------------------------------

    /// The URLs of a session, if this process serves them.
    #[must_use]
    pub fn urls(&self, session: &Session) -> Option<SessionUrls> {
        if !self.parts().serves_urls {
            return None;
        }
        let base = self
            .parts()
            .config
            .server
            .public_base_url
            .trim_end_matches('/');
        // `http` becomes `ws` and `https` becomes `wss`.
        let socket = base.replacen("http", "ws", 1);
        let id = session.id;
        let live = |scope| {
            session.stream_web_view.then(|| {
                format!(
                    "{base}/v2/interact/{id}/live?token={}",
                    session.tokens.get(scope)
                )
            })
        };
        Some(SessionUrls {
            cdp: format!(
                "{socket}/v2/interact/{id}/cdp?token={}",
                session.tokens.get(Scope::Cdp)
            ),
            live: live(Scope::View),
            control: live(Scope::Control),
        })
    }

    /// The live session a URL's token opens, and what it allows. A caller that also presents an
    /// API key must be the session's owner. Every failure is the same 404.
    ///
    /// # Errors
    /// 404.
    pub async fn authorize(
        &self,
        id: &str,
        token: &str,
        caller: Option<&PrincipalId>,
    ) -> FcResult<(Arc<Session>, Scope)> {
        self.prune();
        let session = id
            .parse::<JobId>()
            .ok()
            .and_then(|id| lock(&self.inner.registry).sessions.get(&id).cloned())
            .ok_or_else(no_session)?;
        if caller.is_some_and(|caller| *caller != session.principal) {
            return Err(no_session());
        }
        match session.tokens.scope(token) {
            Some(Scope::View | Scope::Control) if !session.stream_web_view => Err(no_session()),
            Some(scope) => Ok((session, scope)),
            None => Err(no_session()),
        }
    }

    /// Stream a session's live view (see [`live::stream`]).
    ///
    /// # Errors
    /// As [`live::stream`].
    pub async fn live_view(
        &self,
        session: &Arc<Session>,
        control: bool,
        frames: tokio::sync::mpsc::Sender<String>,
        inputs: tokio::sync::mpsc::Receiver<String>,
    ) -> FcResult<()> {
        let access = session.page.cdp_access().ok_or_else(|| {
            FcError::new(
                ErrorCode::BadGateway,
                "the browser offers no DevTools access",
            )
        })?;
        live::stream(&access, control, frames, inputs, &session.closed, &|| {
            session.touch();
        })
        .await
    }

    // ----- housekeeping ----------------------------------------------------------------------

    /// End expired sessions and serialize expired warm contexts.
    pub async fn sweep(&self) {
        let expired = self.expire();
        futures::future::join_all(
            expired
                .iter()
                .map(|(session, reason)| self.tear_down(session, reason)),
        )
        .await;
        let now = self.parts().clock.instant();
        while let Some(warm) = self.take_warm(|w| self.cooled(w, now)) {
            self.evict(warm, "ttl").await;
        }
    }

    fn cooled(&self, warm: &Warm, now: Instant) -> bool {
        now.saturating_duration_since(warm.since)
            >= Duration::from_secs(self.parts().config.interact.resume_ttl_secs)
    }

    /// Tell the processes sharing this database that this one's sessions are alive, and settle
    /// the sessions of processes that stopped saying so. [`Self::run_until`] does this every
    /// ten seconds.
    pub async fn heartbeat(&self) {
        let store = &self.parts().store;
        let now = self.parts().clock.now_utc();
        let live: Vec<JobId> = lock(&self.inner.registry)
            .sessions
            .keys()
            .copied()
            .collect();
        if let Err(error) = store
            .keep_interact_sessions(&self.inner.owner, &live, now)
            .await
        {
            tracing::warn!(%error, "keeping interact sessions alive");
        }
        let settled = store
            .recover_interact(
                &self.inner.owner,
                now - OWNER_GONE_AFTER,
                now,
                self.retention_end(),
            )
            .await;
        match settled {
            Ok((0, 0)) => {}
            Ok((sessions, executions)) => {
                tracing::warn!(
                    sessions,
                    executions,
                    "another process ended with live sessions"
                );
            }
            Err(error) => tracing::warn!(%error, "recovering interact sessions"),
        }
    }

    /// Keep sessions and retention in order until `shutdown` fires, then end everything
    /// gracefully. Containers and session records of processes that are gone are settled on the
    /// way; those of live processes are never touched.
    pub async fn run_until(&self, shutdown: CancellationToken) {
        // A short CLI command is over before any of this is due.
        let mut since_purge = PURGE_EVERY - HEARTBEAT_EVERY;
        let mut since_heartbeat = Duration::ZERO;
        loop {
            if since_heartbeat >= HEARTBEAT_EVERY {
                since_heartbeat = Duration::ZERO;
                self.heartbeat().await;
            }
            if since_purge >= PURGE_EVERY {
                since_purge = Duration::ZERO;
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = self.parts().browser.sweep_stale() => {}
                }
                let now = self.parts().clock.now_utc();
                if let Err(error) = self.parts().store.purge_interact(now).await {
                    tracing::warn!(%error, "interact retention sweep failed");
                }
            }
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = self.parts().clock.sleep(SWEEP_EVERY) => {}
            }
            since_purge += SWEEP_EVERY;
            since_heartbeat += SWEEP_EVERY;
            self.sweep().await;
        }
        self.shutdown().await;
    }

    /// End every session (saving writable profiles) and serialize every warm context. Nothing
    /// can be started afterwards.
    pub async fn shutdown(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        let sessions: Vec<Arc<Session>> = lock(&self.inner.registry)
            .sessions
            .values()
            .cloned()
            .collect();
        futures::future::join_all(sessions.iter().map(|s| self.end(s, "shutdown"))).await;
        let warm = std::mem::take(&mut *lock(&self.inner.warm));
        futures::future::join_all(warm.into_iter().map(|w| self.evict(w, "shutdown"))).await;
    }

    /// Sessions and warm contexts alive now (for metrics and tests).
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        (
            lock(&self.inner.registry).sessions.len(),
            lock(&self.inner.warm).len(),
        )
    }
}

fn record_of(session: &Session, owner: &str) -> InteractRecord {
    InteractRecord {
        id: session.id,
        principal: session.principal.clone(),
        scrape_id: session.scrape_id,
        zero_data_retention: session.zero_data_retention,
        stream_web_view: session.stream_web_view,
        active: true,
        created_at: session.created_at,
        last_activity: session.created_at,
        destroyed_at: None,
        reason: None,
        owner: owner.into(),
    }
}

fn profile_in_use() -> FcError {
    FcError::new(
        ErrorCode::Conflict,
        "Another session is saving to this profile. Use saveChanges: false, or try again later.",
    )
}

/// The documented 409 for a session that could not be opened, keeping errors that say more.
fn not_initialized(error: FcError) -> FcError {
    match error.code {
        ErrorCode::BadGateway | ErrorCode::RequestTimeout | ErrorCode::GatewayTimeout => {
            FcError::new(
                ErrorCode::Conflict,
                format!(
                    "The browser session could not be initialized: {}",
                    error.message
                ),
            )
        }
        _ => error,
    }
}

#[async_trait::async_trait]
impl RetentionSink for InteractService {
    async fn retain(&self, trace: ScrapeTrace, page: Option<Box<dyn Page>>) {
        let until = self.retention_end();
        let exported = match &page {
            Some(page) => page.export_state().await.ok(),
            None => None,
        };
        // Saved now as well, so a crash loses the live page but not the continuation.
        let replay = ReplayState::new(&trace, exported.as_ref());
        self.persist(trace.scrape_id, &trace.principal, &replay, until)
            .await;
        let Some(page) = page else { return };
        let limits = &self.parts().config.interact;
        let keep = limits.max_warm_contexts.min(limits.max_warm_per_principal) > 0
            && limits.resume_ttl_secs > 0
            && !self.inner.closed.load(Ordering::SeqCst);
        if !keep {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, page.close()).await;
            return;
        }
        let principal = trace.principal.clone();
        let mut evicted = Vec::new();
        {
            let mut warm = lock(&self.inner.warm);
            let own = |w: &Warm| w.trace.principal == principal;
            while warm.iter().filter(|w| own(w)).count() >= limits.max_warm_per_principal {
                match warm.iter().position(own) {
                    Some(at) => evicted.push(warm.remove(at)),
                    None => break,
                }
            }
            while warm.len() >= limits.max_warm_contexts {
                evicted.push(warm.remove(0));
            }
            warm.push(Warm {
                trace,
                page,
                since: self.parts().clock.instant(),
                job_expires: until,
            });
        }
        for warm in evicted {
            self.evict(warm, "limit").await;
        }
    }
}

/// See [`InteractService::backend`].
#[derive(Debug)]
struct SessionBackend {
    service: InteractService,
}

#[async_trait::async_trait]
impl BrowserBackend for SessionBackend {
    async fn open(&self, spec: &PageSpec) -> FcResult<Box<dyn Page>> {
        if let Some(profile) = &spec.profile
            && profile.save_changes
            && lock(&self.service.inner.registry)
                .profiles
                .contains(&profile.dir)
        {
            return Err(profile_in_use());
        }
        self.service.make_room(spec).await?;
        self.service.parts().browser.open(spec).await
    }
    async fn availability(&self) -> Result<(), String> {
        self.service.parts().browser.availability().await
    }
    fn free_pages(&self) -> Option<usize> {
        self.service.parts().browser.free_pages()
    }
    fn free_profile_pages(&self) -> Option<usize> {
        self.service.parts().browser.free_profile_pages()
    }
    async fn sweep_stale(&self) {
        self.service.parts().browser.sweep_stale().await;
    }
    async fn shutdown(&self) {
        self.service.parts().browser.shutdown().await;
    }
}
