//! Fakes for tests here and in other crates.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_core::sandbox::{
    CodeOutput, CodeRun, Sandbox, SandboxDialer, SandboxHandle, sandbox_unavailable,
};
use fc_core::{Clock, ErrorCode, FcError, FcResult};
use time::OffsetDateTime;
use tokio::time::Instant;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A clock that only moves when told to.
#[derive(Debug)]
pub struct TestClock {
    start: (OffsetDateTime, Instant),
    offset: Mutex<Duration>,
}

impl Default for TestClock {
    fn default() -> Self {
        Self {
            start: (
                OffsetDateTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                Instant::now(),
            ),
            offset: Mutex::new(Duration::ZERO),
        }
    }
}

impl TestClock {
    /// Move time forward.
    pub fn advance(&self, by: Duration) {
        *lock(&self.offset) += by;
    }
}

#[async_trait::async_trait]
impl Clock for TestClock {
    fn now_utc(&self) -> OffsetDateTime {
        self.start.0 + *lock(&self.offset)
    }
    fn instant(&self) -> Instant {
        self.start.1 + *lock(&self.offset)
    }
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// What a fake run does.
#[derive(Debug, Clone)]
pub enum Script {
    /// Finish with this output.
    Output(CodeOutput),
    /// Never finish.
    Hang,
    /// The sandbox dies mid-run.
    Die,
}

/// A scripted sandbox. Runs past the script succeed with empty output. Clones share state.
#[derive(Debug, Clone, Default)]
pub struct FakeSandbox {
    inner: Arc<Fake>,
}

#[derive(Debug, Default)]
struct Fake {
    script: Mutex<VecDeque<Script>>,
    runs: Mutex<Vec<CodeRun>>,
    dialers: Mutex<Vec<Arc<dyn SandboxDialer>>>,
    unavailable: Mutex<Option<String>>,
    fail_starts: AtomicUsize,
    started: AtomicUsize,
    stopped: AtomicUsize,
}

impl FakeSandbox {
    /// Queue what the next runs do.
    #[must_use]
    pub fn script(self, steps: impl IntoIterator<Item = Script>) -> Self {
        lock(&self.inner.script).extend(steps);
        self
    }

    /// Queue outputs whose stdout is given.
    #[must_use]
    pub fn stdout(self, text: &str) -> Self {
        self.script([Script::Output(CodeOutput {
            stdout: text.into(),
            exit_code: Some(0),
            ..CodeOutput::default()
        })])
    }

    /// Report the sandbox as unavailable.
    #[must_use]
    pub fn unavailable(self, reason: &str) -> Self {
        *lock(&self.inner.unavailable) = Some(reason.into());
        self
    }

    /// Fail the next `n` starts.
    #[must_use]
    pub fn failing_starts(self, n: usize) -> Self {
        self.inner.fail_starts.store(n, Ordering::SeqCst);
        self
    }

    /// Every snippet run so far.
    #[must_use]
    pub fn runs(&self) -> Vec<CodeRun> {
        lock(&self.inner.runs).clone()
    }

    /// The dialer of the most recently started sandbox.
    #[must_use]
    pub fn dialer(&self) -> Option<Arc<dyn SandboxDialer>> {
        lock(&self.inner.dialers).last().cloned()
    }

    /// Sandboxes `(started, stopped)`.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        (
            self.inner.started.load(Ordering::SeqCst),
            self.inner.stopped.load(Ordering::SeqCst),
        )
    }
}

#[async_trait::async_trait]
impl Sandbox for FakeSandbox {
    async fn availability(&self) -> Result<(), String> {
        lock(&self.inner.unavailable).clone().map_or(Ok(()), Err)
    }

    async fn start(&self, dialer: Arc<dyn SandboxDialer>) -> FcResult<Box<dyn SandboxHandle>> {
        let failing = self
            .inner
            .fail_starts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if failing {
            return Err(sandbox_unavailable("scripted start failure"));
        }
        self.inner.started.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.dialers).push(dialer);
        Ok(Box::new(FakeHandle {
            inner: self.inner.clone(),
            alive: AtomicBool::new(true),
        }))
    }
}

#[derive(Debug)]
struct FakeHandle {
    inner: Arc<Fake>,
    alive: AtomicBool,
}

#[async_trait::async_trait]
impl SandboxHandle for FakeHandle {
    async fn run(&self, run: &CodeRun) -> FcResult<CodeOutput> {
        lock(&self.inner.runs).push(run.clone());
        let step = lock(&self.inner.script).pop_front();
        match step {
            Some(Script::Output(output)) => Ok(output),
            Some(Script::Hang) => std::future::pending().await,
            Some(Script::Die) => {
                self.alive.store(false, Ordering::SeqCst);
                Err(FcError::new(
                    ErrorCode::ActionOutcomeUnknown,
                    "the code sandbox stopped while the code may have been running",
                ))
            }
            None => Ok(CodeOutput {
                exit_code: Some(0),
                ..CodeOutput::default()
            }),
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn stop(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.inner.stopped.fetch_add(1, Ordering::SeqCst);
    }
}
