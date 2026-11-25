//! The code-sandbox seam (`PROMPT.md` §1.6, M12).
//!
//! Interact's `node` / `python` / `bash` code runs only inside a [`Sandbox`]. A sandbox has no
//! network of its own: the two services it can reach are opened by the [`SandboxDialer`] it was
//! started with, which is bound to one session.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{FcError, FcResult};

/// Language of a snippet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeLanguage {
    /// JavaScript with Playwright's `page`.
    #[default]
    Node,
    /// Python with Playwright's async `page`.
    Python,
    /// Shell with the `agent-browser` CLI.
    Bash,
}

impl CodeLanguage {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Python => "python",
            Self::Bash => "bash",
        }
    }

    /// Parse a wire name.
    ///
    /// # Errors
    /// 400 for anything else.
    pub fn parse(value: &str) -> FcResult<Self> {
        match value {
            "node" => Ok(Self::Node),
            "python" => Ok(Self::Python),
            "bash" => Ok(Self::Bash),
            _ => Err(FcError::bad_request(
                "language must be one of: python, node, bash",
            )),
        }
    }
}

/// A service a sandbox may connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxService {
    /// The session's filtered CDP endpoint.
    Cdp,
    /// The enforcing egress proxy.
    Egress,
}

/// A byte stream between the sandbox and a service.
pub trait SandboxStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> SandboxStream for T {}

/// Opens the services of one session. Nothing else is reachable from its sandbox.
#[async_trait::async_trait]
pub trait SandboxDialer: Send + Sync + std::fmt::Debug {
    /// Open a connection to `service`.
    ///
    /// # Errors
    /// When the service is gone (the session ended).
    async fn dial(&self, service: SandboxService) -> FcResult<Box<dyn SandboxStream>>;
}

/// One snippet to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeRun {
    pub language: CodeLanguage,
    pub code: String,
    pub timeout: Duration,
}

/// What a snippet did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodeOutput {
    pub stdout: String,
    pub stderr: String,
    /// Value of the last expression (`node`, `python`).
    pub result: Option<String>,
    /// `None` when the process was killed.
    pub exit_code: Option<i32>,
    /// Terminated because it exceeded its timeout.
    pub killed: bool,
    /// The exception message, if the code raised one.
    pub error: Option<String>,
}

/// A running sandbox, owned by one session.
#[async_trait::async_trait]
pub trait SandboxHandle: Send + Sync + std::fmt::Debug {
    /// Run one snippet. Dropping the future stops waiting but does not stop the code; callers
    /// that abandon a run must [`SandboxHandle::stop`] the sandbox.
    ///
    /// # Errors
    /// `ACTION_OUTCOME_UNKNOWN` when the sandbox died while the code may have been running.
    async fn run(&self, run: &CodeRun) -> FcResult<CodeOutput>;
    /// Whether another snippet can run here.
    fn is_alive(&self) -> bool;
    /// Kill everything in the sandbox.
    async fn stop(&self);
}

/// Starts sandboxes.
#[async_trait::async_trait]
pub trait Sandbox: Send + Sync + std::fmt::Debug {
    /// Whether code can run here, and if not, why.
    async fn availability(&self) -> Result<(), String>;
    /// Start a sandbox whose only reachable services are `dialer`'s.
    ///
    /// # Errors
    /// `SANDBOX_UNAVAILABLE` when there is no usable sandbox.
    async fn start(
        &self,
        dialer: std::sync::Arc<dyn SandboxDialer>,
    ) -> FcResult<Box<dyn SandboxHandle>>;
}

/// The documented error when code can't be sandboxed.
#[must_use]
pub fn sandbox_unavailable(reason: &str) -> FcError {
    FcError::new(
        crate::ErrorCode::SandboxUnavailable,
        format!(
            "code execution is unavailable: {reason}. ferrocrawl runs interact code only inside \
             a sandbox; install and start a container runtime (Docker, Podman or Colima), build \
             the image with `just images-sandbox`, then run `ferrocrawl doctor`"
        ),
    )
}
