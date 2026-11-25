//! `ferrocrawl service`: run the server as a per-user background service.
//!
//! The rules (single instance, verified signals, health, logs, launchd) live in `fc-service`,
//! which the macOS menu bar app shares. This module is the command line and the server process.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Subcommand;
use fc_core::config::{Config, LogLevel};
use fc_service::{
    LABEL, Launch, LogFile, LogPolicy, Paths, Phase, Record, RunGuard, Service, ServiceError,
    Started, State, Status, Stopped,
};

use crate::config::DataHome;
use crate::{Cli, Command};

/// Exit code of `service status` when the service isn't running.
const NOT_RUNNING: u8 = 3;

#[derive(Debug, clap::Args)]
pub struct ServiceArgs {
    /// launchd label (to run a second, separate login item).
    #[arg(long, global = true, hide = true, default_value = LABEL)]
    label: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Start in the background and wait until it answers.
    Start {
        /// Seconds to wait for `/livez`.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Stop gracefully: running jobs go back to the queue and resume on the next start.
    Stop(StopArgs),
    /// Stop, then start with the same configuration (or the one given with --config).
    Restart(StopArgs),
    /// Show whether it runs, and how it is doing (exit code 3 when it isn't running).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print the log.
    Logs {
        /// How many lines.
        #[arg(long, short = 'n', default_value_t = 100)]
        lines: usize,
        /// Keep printing as the log grows.
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// Start at login (macOS). Doesn't start it now.
    Enable,
    /// Don't start at login. Doesn't stop it now.
    Disable,
    /// Run in the foreground as the service (used by `start` and launchd).
    #[command(hide = true)]
    Run {
        #[arg(long)]
        launchd: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::Args)]
struct StopArgs {
    /// Seconds to wait for it to stop.
    #[arg(long, default_value_t = 45)]
    timeout: u64,
    /// Kill it if it hasn't stopped by then. Interrupted jobs resume when their lease lapses.
    #[arg(long)]
    force: bool,
}

/// The running service's lock, so that the signal handler can announce the stop.
static GUARD: OnceLock<RunGuard> = OnceLock::new();

/// The log filter for a command: `FERROCRAWL_LOG`, else `log.level` for the server, else `warn`.
pub fn log_filter(cli: &Cli) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("FERROCRAWL_LOG").unwrap_or_else(|_| {
        let home = match &cli.command {
            Command::Serve => Some(DataHome::Server),
            Command::Service(args) if matches!(args.action, Action::Run { .. }) => {
                Some(DataHome::User)
            }
            _ => None,
        };
        let level = home
            .and_then(|home| crate::config::load(cli.config.as_deref(), home).ok())
            .map_or(LogLevel::Warn, |config| config.log.level);
        tracing_subscriber::EnvFilter::new(level.as_str())
    })
}

/// Say that a graceful stop has begun. Does nothing unless this process is the service.
pub fn stopping() {
    tracing::info!("stopping");
    if let Some(guard) = GUARD.get()
        && let Err(e) = guard.stopping()
    {
        tracing::warn!(error = %e, "could not record the stop");
    }
}

/// Run a `service` command. Called before the configuration is loaded, because stopping and
/// inspecting the service must work when the configuration file is broken.
pub async fn run(explicit: Option<&Path>, args: ServiceArgs) -> Result<ExitCode> {
    let service = Service {
        paths: Paths::for_user()?,
        exe: std::env::current_exe()
            .and_then(std::path::absolute)
            .context("finding the ferrocrawl binary")?,
        label: args.label,
    };
    match args.action {
        Action::Run { launchd } => serve(&service, explicit, launchd).await,
        Action::Start { timeout } => start(&service, explicit, timeout),
        Action::Stop(stop_args) => {
            stop(&service, stop_args)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Restart(stop_args) => {
            // The running instance's configuration, unless another is named. Check that it loads
            // before stopping anything.
            let path = match (requested(explicit), service.running_config()) {
                (None, Some(running)) => running,
                _ => config_path(&service, explicit)?,
            };
            let config = load(&path)?;
            stop(&service, stop_args)?;
            let launch = Launch {
                config_path: &path,
                config: &config,
            };
            started(&service, launch, 60)
        }
        Action::Status { json } => status(&service, explicit, json),
        Action::Logs { lines, follow } => logs(&service, lines, follow),
        Action::Enable => enable(&service, explicit),
        Action::Disable => {
            let was = service.disable()?;
            println!(
                "{}",
                if was {
                    "ferrocrawl no longer starts at login"
                } else {
                    "ferrocrawl was not set to start at login"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Load the service's configuration. Like the command line and the MCP server, the service keeps
/// its data in the per-user directory unless the file says otherwise, so that all of them share
/// one database.
fn load(path: &Path) -> Result<Config> {
    crate::config::load(Some(path), DataHome::User)
}

/// The configuration named by `--config` or `FERROCRAWL_CONFIG`.
fn requested(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("FERROCRAWL_CONFIG").map(PathBuf::from))
}

/// The absolute path of the configuration to run with. Unlike the other commands, the service
/// never picks up `./ferrocrawl.toml`: what it runs must not depend on the current directory.
fn config_path(service: &Service, explicit: Option<&Path>) -> Result<PathBuf> {
    let path = match requested(explicit) {
        Some(path) => path,
        None => {
            if service.paths.ensure_config()? {
                eprintln!("created {}", service.paths.config_file.display());
            }
            service.paths.config_file.clone()
        }
    };
    path.canonicalize()
        .with_context(|| format!("reading config {}", path.display()))
}

fn start(service: &Service, explicit: Option<&Path>, timeout: u64) -> Result<ExitCode> {
    let path = config_path(service, explicit)?;
    let config = load(&path)?;
    let launch = Launch {
        config_path: &path,
        config: &config,
    };
    started(service, launch, timeout)
}

fn started(service: &Service, launch: Launch<'_>, timeout: u64) -> Result<ExitCode> {
    let url = &launch.config.server.public_base_url;
    match service.start(launch, Duration::from_secs(timeout))? {
        Started::Started { pid } => println!("ferrocrawl started (pid {pid}) at {url}"),
        Started::AlreadyRunning { pid } => {
            println!("ferrocrawl is already running (pid {pid}) at {url}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn stop(service: &Service, args: StopArgs) -> Result<()> {
    match service.stop(Duration::from_secs(args.timeout), args.force)? {
        Stopped::Stopped { pid } => println!("ferrocrawl stopped (pid {pid})"),
        Stopped::Killed { pid } => {
            println!("ferrocrawl did not stop in time and was killed (pid {pid})")
        }
        Stopped::NotRunning => println!("ferrocrawl is not running"),
    }
    Ok(())
}

fn status(service: &Service, explicit: Option<&Path>, json: bool) -> Result<ExitCode> {
    let config = requested(explicit).unwrap_or_else(|| service.paths.config_file.clone());
    let status = service.status(&config)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print!("{}", describe(&status));
    }
    Ok(if status.state == State::Stopped {
        ExitCode::from(NOT_RUNNING)
    } else {
        ExitCode::SUCCESS
    })
}

fn describe(status: &Status) -> String {
    let mut lines = Vec::new();
    let state = match status.state {
        State::Stopped => "stopped",
        State::Starting => "starting",
        State::Running => "running",
        State::Unhealthy => "unhealthy",
        State::Stopping => "stopping",
    };
    lines.push(match (status.pid, &status.version) {
        (Some(pid), Some(version)) => format!("ferrocrawl {version} is {state} (pid {pid})"),
        _ => format!("ferrocrawl is {state}"),
    });
    if let Some(problem) = &status.problem {
        lines.push(format!("problem: {problem}"));
    }
    if let Some(url) = &status.url {
        lines.push(format!(
            "API:     {url} (API keys {})",
            if status.auth == Some(true) {
                "required"
            } else {
                "off"
            }
        ));
    }
    if let Some(secs) = status.uptime_secs {
        lines.push(format!("uptime:  {}", humantime_secs(secs)));
    }
    if let Some(jobs) = status.jobs {
        lines.push(format!(
            "jobs:    {} running, {} queued",
            jobs.running, jobs.queued
        ));
    }
    lines.push(format!("config:  {}", status.config.display()));
    if status.restart_needed {
        lines.push("         changed since the start; run `ferrocrawl service restart`".into());
    }
    lines.push(format!("log:     {}", status.log.display()));
    lines.push(format!(
        "login:   {}",
        if status.start_at_login {
            "starts at login"
        } else {
            "does not start at login"
        }
    ));
    lines.join("\n") + "\n"
}

fn humantime_secs(secs: u64) -> String {
    let (days, hours, minutes) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, m) => format!("{m}m {}s", secs % 60),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

fn logs(service: &Service, lines: usize, follow: bool) -> Result<ExitCode> {
    let path = service.paths.log_file();
    for line in fc_service::tail(&path, lines, 0)? {
        println!("{line}");
    }
    if follow {
        let mut out = std::io::stdout().lock();
        match fc_service::follow(&path, &mut out, Duration::from_millis(500), || false) {
            // The reader went away (`... | head`).
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            other => other.context("following the log")?,
        }
    } else if !path.exists() && std::io::stderr().is_terminal() {
        eprintln!("no log yet at {}", path.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn enable(service: &Service, explicit: Option<&Path>) -> Result<ExitCode> {
    let path = match (requested(explicit), service.running_config()) {
        (None, Some(running)) => running,
        _ => config_path(service, explicit)?,
    };
    let config = load(&path)?;
    let file = service.enable(Launch {
        config_path: &path,
        config: &config,
    })?;
    println!(
        "ferrocrawl starts at login with {} ({})",
        path.display(),
        file.display()
    );
    if service.exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!(
            "warning: {} looks like a build directory; install the binary (`just deploy`) and enable that one",
            service.exe.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// The service process itself.
async fn serve(service: &Service, explicit: Option<&Path>, launchd: bool) -> Result<ExitCode> {
    service.paths.prepare()?;
    let path = config_path(service, explicit)?;
    let config = load(&path)?;
    let log = LogFile::new(
        service.paths.log_file(),
        LogPolicy {
            max_bytes: config.log.max_bytes,
            max_files: config.log.max_files,
        },
    );
    let pid = std::process::id();
    let record = Record {
        pid,
        fingerprint: fc_service::fingerprint(pid).context("reading this process's start time")?,
        started_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
        version: env!("CARGO_PKG_VERSION").into(),
        exe: service.exe.clone(),
        config_digest: fc_service::config_digest(&path),
        config: path,
        bind: config.server.bind,
        admin_bind: config.server.admin_bind,
        base_url: config.server.public_base_url.clone(),
        auth: !config.server.api_keys.is_empty(),
        launchd: launchd.then(|| service.label.clone()),
        phase: Phase::Running,
    };
    let guard = match RunGuard::acquire(&service.paths, record) {
        Ok(guard) => guard,
        // Success, so that launchd doesn't keep retrying.
        Err(e @ ServiceError::AlreadyRunning { .. }) => {
            eprintln!("{e}");
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => return Err(e.into()),
    };
    let _ = GUARD.set(guard);
    // From here on the log belongs to this process, so it may rotate it.
    log.capture_stdio()?;
    log.maintain(Duration::from_secs(10))
        .context("starting log rotation")?;
    ignore_hangup();
    let result = crate::serve(config).await;
    if result.is_ok()
        && let Some(guard) = GUARD.get()
    {
        guard.finish();
    }
    result
}

/// A closing terminal must not end the service.
fn ignore_hangup() {
    use tokio::signal::unix::{SignalKind, signal};
    if let Ok(mut hangup) = signal(SignalKind::hangup()) {
        tokio::spawn(async move { while hangup.recv().await.is_some() {} });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(humantime_secs(42), "42s");
        assert_eq!(humantime_secs(125), "2m 5s");
        assert_eq!(humantime_secs(3 * 3600 + 61), "3h 1m");
        assert_eq!(humantime_secs(2 * 86_400 + 3700), "2d 1h");
    }
}
