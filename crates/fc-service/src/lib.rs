//! Running ferrocrawl as a per-user background service.
//!
//! The `ferrocrawl service` commands and the macOS menu bar app share this crate, so both see
//! the same state and follow the same rules. Everything here is blocking: async callers use
//! `spawn_blocking`.
//!
//! **Single instance.** The service process holds an exclusive lock on `service.lock` for its
//! whole life. The kernel drops the lock when the process dies, however it dies, so a held lock
//! means a live instance and a free lock means none; a leftover `service.json` is only evidence
//! of an unclean exit. A process is signalled only when the lock is held *and* the recorded PID's
//! start time still matches the record.

mod control;
mod health;
mod launchd;
mod logs;
mod paths;
mod record;

pub use control::{
    Checks, JobCounts, Launch, Service, Started, State, Status, Stopped, config_digest, sha256_hex,
};
pub use health::{HttpReply, ProbeError, get, jobs_from_metrics, reachable};
pub use launchd::{Agent, LABEL, MENUBAR_LABEL, run_bounded, valid_label};
pub use logs::{LogFile, LogPolicy, follow, tail};
pub use paths::{Paths, ensure_private_dir, tool_path, write_private};
pub use record::{Phase, Record, RunGuard, fingerprint};

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Why a service operation failed. Messages are for the operator who ran the command.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("ferrocrawl is already running (pid {pid})")]
    AlreadyRunning { pid: u32 },
    #[error(
        "ferrocrawl is already running with {running}; run `ferrocrawl service restart --config {requested}` to switch"
    )]
    DifferentConfig { running: String, requested: String },
    #[error(
        "{addr} (`{key}`) is already in use by another program. Stop that program, or change `{key}` in {config}"
    )]
    PortInUse {
        key: &'static str,
        addr: SocketAddr,
        config: String,
    },
    #[error("cannot listen on {addr} (`{key}` in {config}): {reason}")]
    CannotBind {
        key: &'static str,
        addr: SocketAddr,
        config: String,
        reason: String,
    },
    #[error("`{key}` must name a fixed port so that the service can be found")]
    NoFixedPort { key: &'static str },
    #[error("ferrocrawl exited while starting ({status}). Last log lines from {log}:\n{tail}")]
    StartFailed {
        status: String,
        log: String,
        tail: String,
    },
    #[error("ferrocrawl did not answer /livez within {secs} s; see {log}")]
    StartTimeout { secs: u64, log: String },
    #[error(
        "another process holds {lock}, but it can't be identified as ferrocrawl's service, so it was not signalled"
    )]
    NotOurs { lock: String },
    #[error(
        "ferrocrawl (pid {pid}) did not stop within {secs} s; it may be finishing work. Wait, or run `ferrocrawl service stop --force`"
    )]
    StopTimeout { pid: u32, secs: u64 },
    #[error("{0}")]
    Launchd(String),
    #[error("{0} is available on macOS only")]
    MacOnly(&'static str),
    #[error("{0}")]
    Invalid(String),
}

impl ServiceError {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn path(verb: &str, path: &Path, source: std::io::Error) -> Self {
        Self::io(format!("{verb} {}", path.display()), source)
    }
}

/// Result of a service operation.
pub type Result<T> = std::result::Result<T, ServiceError>;

/// The directory a service runs in, against which relative paths in its configuration resolve:
/// the directory holding the configuration file.
#[must_use]
pub fn workdir_for(config: &Path) -> PathBuf {
    config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// macOS can't create a socket close-on-exec atomically, so a process spawned by one test can
/// inherit another test's listener and keep its port open. Tests that do either take turns.
#[cfg(test)]
pub(crate) fn serial() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
