//! Start, stop and inspect the service.

use std::net::{SocketAddr, TcpListener};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fc_core::config::Config;
use rustix::process::{Pid, Signal};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::record::{is_locked, now_secs, read};
use crate::{
    Agent, LogFile, LogPolicy, Paths, Phase, Record, Result, ServiceError, health, launchd, logs,
    workdir_for,
};

const PROBE: Duration = Duration::from_secs(2);
/// How long a started process may take before `/livez` failing counts as unhealthy.
const STARTUP: u64 = 60;

/// What the service is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Stopped,
    Starting,
    Running,
    Unhealthy,
    Stopping,
}

/// Health endpoint results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Checks {
    pub livez: bool,
    pub readyz: bool,
}

/// Unfinished jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct JobCounts {
    pub running: u64,
    pub queued: u64,
}

/// A snapshot of the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: State,
    pub pid: Option<u32>,
    pub version: Option<String>,
    pub url: Option<String>,
    pub bind: Option<SocketAddr>,
    pub admin_bind: Option<SocketAddr>,
    pub auth: Option<bool>,
    pub uptime_secs: Option<u64>,
    /// The configuration the service runs with, or would start with.
    pub config: PathBuf,
    /// The configuration file changed after the service started.
    pub restart_needed: bool,
    pub checks: Option<Checks>,
    pub jobs: Option<JobCounts>,
    pub start_at_login: bool,
    /// Started by launchd, which restarts it after a crash.
    pub launchd: bool,
    /// The previous run did not stop cleanly.
    pub stale: bool,
    pub log: PathBuf,
    pub problem: Option<String>,
}

/// What `start` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    Started { pid: u32 },
    AlreadyRunning { pid: u32 },
}

/// What `stop` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    Stopped { pid: u32 },
    Killed { pid: u32 },
    NotRunning,
}

/// What to run.
#[derive(Debug, Clone, Copy)]
pub struct Launch<'a> {
    /// An absolute path.
    pub config_path: &'a Path,
    pub config: &'a Config,
}

/// Lowercase hex SHA-256.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// SHA-256 of a configuration file, empty if it can't be read.
#[must_use]
pub fn config_digest(path: &Path) -> String {
    std::fs::read(path).map_or_else(|_| String::new(), |bytes| sha256_hex(&bytes))
}

/// Controls the per-user service.
#[derive(Debug, Clone)]
pub struct Service {
    pub paths: Paths,
    /// The `ferrocrawl` binary.
    pub exe: PathBuf,
    /// The launchd label.
    pub label: String,
}

impl Service {
    /// The record of the live instance. `Ok(None)`: none is running. A lock holder that can't be
    /// verified is an error for callers that mean to signal it.
    fn live(&self) -> Result<Option<Record>> {
        // The lock is taken an instant before the record is written.
        for _ in 0..10 {
            if !is_locked(&self.paths)? {
                return Ok(None);
            }
            if let Some(record) = read(&self.paths).filter(Record::is_live) {
                return Ok(Some(record));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(ServiceError::NotOurs {
            lock: self.paths.lock_file().display().to_string(),
        })
    }

    /// The configuration a running instance uses.
    #[must_use]
    pub fn running_config(&self) -> Option<PathBuf> {
        self.live().ok().flatten().map(|r| r.config)
    }

    /// Whether this user's login starts the service.
    #[must_use]
    pub fn starts_at_login(&self) -> bool {
        cfg!(target_os = "macos") && self.paths.launch_agent(&self.label).exists()
    }

    /// Inspect the service. `config` is what it would start with.
    ///
    /// # Errors
    /// If the state directory can't be read.
    pub fn status(&self, config: &Path) -> Result<Status> {
        let mut status = Status {
            state: State::Stopped,
            pid: None,
            version: None,
            url: None,
            bind: None,
            admin_bind: None,
            auth: None,
            uptime_secs: None,
            config: config.to_path_buf(),
            restart_needed: false,
            checks: None,
            jobs: None,
            start_at_login: self.starts_at_login(),
            launchd: false,
            stale: false,
            log: self.paths.log_file(),
            problem: None,
        };
        let record = match self.live() {
            Ok(Some(record)) => record,
            Ok(None) => {
                status.stale = read(&self.paths).is_some();
                if status.stale {
                    status.problem = Some("the last run did not stop cleanly".into());
                }
                return Ok(status);
            }
            Err(e @ ServiceError::NotOurs { .. }) => {
                status.state = State::Unhealthy;
                status.problem = Some(e.to_string());
                return Ok(status);
            }
            Err(e) => return Err(e),
        };
        let uptime = now_secs().saturating_sub(record.started_at);
        let live = health::get(record.bind, "/livez", PROBE);
        let ready = health::get(record.bind, "/readyz", PROBE);
        let ok = |reply: &std::result::Result<health::HttpReply, _>| {
            reply.as_ref().is_ok_and(|r| r.status == 200)
        };
        let checks = Checks {
            livez: ok(&live),
            readyz: ok(&ready),
        };
        status.state = match (record.phase, checks) {
            (Phase::Stopping, _) => State::Stopping,
            (
                _,
                Checks {
                    livez: true,
                    readyz: true,
                },
            ) => State::Running,
            (_, Checks { livez: false, .. }) if uptime < STARTUP => State::Starting,
            _ => State::Unhealthy,
        };
        if status.state == State::Unhealthy {
            status.problem = Some(match (&live, &ready) {
                (Err(e), _) => format!("/livez: {e}"),
                (Ok(r), _) if r.status != 200 => format!("/livez answered {}", r.status),
                (_, Err(e)) => format!("/readyz: {e}"),
                (_, Ok(r)) => format!("/readyz answered {}", r.status),
            });
        }
        status.jobs = health::get(record.admin_bind, "/metrics", PROBE)
            .ok()
            .filter(|r| r.status == 200)
            .and_then(|r| health::jobs_from_metrics(&r.body));
        status.checks = Some(checks);
        status.pid = Some(record.pid);
        status.version = Some(record.version);
        status.url = Some(record.base_url);
        status.bind = Some(record.bind);
        status.admin_bind = Some(record.admin_bind);
        status.auth = Some(record.auth);
        status.uptime_secs = Some(uptime);
        status.launchd = record.launchd.is_some();
        status.restart_needed = config_digest(&record.config) != record.config_digest;
        status.config = record.config;
        Ok(status)
    }

    fn log(&self, config: &Config) -> LogFile {
        LogFile::new(
            self.paths.log_file(),
            LogPolicy {
                max_bytes: config.log.max_bytes,
                max_files: config.log.max_files,
            },
        )
    }

    /// The login agent for `launch`.
    ///
    /// # Errors
    /// If a path isn't valid UTF-8.
    pub fn agent(&self, launch: Launch<'_>) -> Result<Agent> {
        let text = |path: &Path| {
            path.to_str().map(str::to_string).ok_or_else(|| {
                ServiceError::Invalid(format!("{} is not valid UTF-8", path.display()))
            })
        };
        let mut program = vec![
            text(&self.exe)?,
            "--config".into(),
            text(launch.config_path)?,
            "service".into(),
            "run".into(),
            "--launchd".into(),
        ];
        if self.label != launchd::LABEL {
            program.extend(["--label".into(), self.label.clone()]);
        }
        Ok(Agent {
            label: self.label.clone(),
            program,
            workdir: workdir_for(launch.config_path),
            // Fixed rather than inherited, so that the definition doesn't depend on who wrote it.
            env: self.paths.login_env(),
            log: self.paths.log_file(),
            restart_on_failure: true,
            exit_timeout: launch.config.fetch.timeouts_ms.shutdown_grace / 1000 + 15,
        })
    }

    /// Start at login from now on. The running state doesn't change.
    ///
    /// # Errors
    /// If not on macOS or the agent can't be written.
    pub fn enable(&self, launch: Launch<'_>) -> Result<PathBuf> {
        self.paths.prepare()?;
        self.agent(launch)?.install(&self.paths)
    }

    /// Stop starting at login. The running state doesn't change. Returns whether it was enabled.
    ///
    /// # Errors
    /// If not on macOS or the agent can't be removed.
    pub fn disable(&self) -> Result<bool> {
        let removed = launchd::uninstall(&self.paths, &self.label)?;
        // A loaded but idle job would otherwise linger until logout.
        let idle = !is_locked(&self.paths)?;
        if idle && launchd::is_loaded(&self.label) {
            launchd::bootout(&self.label)?;
        }
        Ok(removed)
    }

    fn check_ports(launch: Launch<'_>) -> Result<()> {
        let server = &launch.config.server;
        for (key, addr) in [
            ("server.bind", server.bind),
            ("server.admin_bind", server.admin_bind),
        ] {
            if addr.port() == 0 {
                return Err(ServiceError::NoFixedPort { key });
            }
            let config = launch.config_path.display().to_string();
            match TcpListener::bind(addr) {
                Ok(listener) => drop(listener),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    return Err(ServiceError::PortInUse { key, addr, config });
                }
                Err(e) => {
                    return Err(ServiceError::CannotBind {
                        key,
                        addr,
                        config,
                        reason: e.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Start the service and wait until it answers `/livez`.
    ///
    /// # Errors
    /// If it runs with another configuration, a port is taken, or it doesn't come up.
    pub fn start(&self, launch: Launch<'_>, timeout: Duration) -> Result<Started> {
        self.paths.prepare()?;
        if let Some(record) = self.live()? {
            if record.config != launch.config_path {
                return Err(ServiceError::DifferentConfig {
                    running: record.config.display().to_string(),
                    requested: launch.config_path.display().to_string(),
                });
            }
            return Ok(Started::AlreadyRunning { pid: record.pid });
        }
        Self::check_ports(launch)?;
        let log = self.log(launch.config);
        log.rotate_if_full()?;
        let offset = std::fs::metadata(self.paths.log_file()).map_or(0, |m| m.len());
        let mut child = if self.start_with_launchd(launch)? {
            None
        } else {
            Some(self.spawn(launch, &log)?)
        };
        self.wait_until_live(launch, &mut child, offset, timeout)
    }

    /// Hand the start to launchd when login start is enabled for this exact configuration.
    fn start_with_launchd(&self, launch: Launch<'_>) -> Result<bool> {
        if !cfg!(target_os = "macos") || !self.agent(launch)?.is_installed(&self.paths) {
            return Ok(false);
        }
        let result = if launchd::is_loaded(&self.label) {
            launchd::kickstart(&self.label)
        } else {
            launchd::bootstrap(&self.paths.launch_agent(&self.label))
        };
        // Without a GUI session (ssh) launchd refuses; a plain background process still works.
        Ok(result.is_ok())
    }

    fn spawn(&self, launch: Launch<'_>, log: &LogFile) -> Result<Child> {
        let out = log.open()?;
        let err = out
            .try_clone()
            .map_err(|e| ServiceError::io("duplicating the log handle", e))?;
        let mut command = Command::new(&self.exe);
        command
            .arg("--config")
            .arg(launch.config_path)
            .args(["service", "run"])
            .current_dir(workdir_for(launch.config_path))
            .env(
                "PATH",
                crate::tool_path(std::env::var_os("PATH"), &self.paths.home),
            )
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            // Its own process group, so that the caller's terminal or app can't take it down.
            .process_group(0);
        command
            .spawn()
            .map_err(|e| ServiceError::path("starting", &self.exe, e))
    }

    fn wait_until_live(
        &self,
        launch: Launch<'_>,
        child: &mut Option<Child>,
        offset: u64,
        timeout: Duration,
    ) -> Result<Started> {
        let deadline = Instant::now() + timeout;
        let log = self.paths.log_file();
        loop {
            let record = self.live().ok().flatten();
            let up = health::get(launch.config.server.bind, "/livez", PROBE)
                .is_ok_and(|r| r.status == 200);
            if let (Some(record), true) = (&record, up) {
                if let Some(process) = child.as_mut().filter(|c| c.id() != record.pid) {
                    // Another start won. Ours must not linger and take over later.
                    let _ = process.kill();
                    let _ = process.wait();
                    return Ok(Started::AlreadyRunning { pid: record.pid });
                }
                return Ok(Started::Started { pid: record.pid });
            }
            if let Some(process) = child {
                let exited = process
                    .try_wait()
                    .map_err(|e| ServiceError::io("waiting for ferrocrawl", e))?;
                if let Some(status) = exited {
                    // A process that finds the lock held exits at once. Look for the holder now:
                    // `record` was read before the exit, when the winner may not have had the
                    // lock yet.
                    if record.is_some() || is_locked(&self.paths)? {
                        // Another start won the race; wait for that one instead.
                        *child = None;
                        continue;
                    }
                    return Err(ServiceError::StartFailed {
                        status: status.to_string(),
                        tail: logs::tail(&log, 15, offset)?.join("\n"),
                        log: log.display().to_string(),
                    });
                }
            }
            if Instant::now() >= deadline {
                return Err(ServiceError::StartTimeout {
                    secs: timeout.as_secs(),
                    log: log.display().to_string(),
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Stop the service gracefully and wait until it is gone. With `force`, kill it if it hasn't
    /// stopped in `timeout`.
    ///
    /// # Errors
    /// If the lock holder can't be verified, or it doesn't stop in time.
    pub fn stop(&self, timeout: Duration, force: bool) -> Result<Stopped> {
        let Some(record) = self.live()? else {
            // Leftovers of an unclean exit.
            let _ = std::fs::remove_file(self.paths.record_file());
            self.unload_if_disabled();
            return Ok(Stopped::NotRunning);
        };
        self.signal(&record, Signal::TERM)?;
        if self.wait_until_gone(&record, timeout)? {
            self.unload_if_disabled();
            return Ok(Stopped::Stopped { pid: record.pid });
        }
        if !force {
            return Err(ServiceError::StopTimeout {
                pid: record.pid,
                secs: timeout.as_secs(),
            });
        }
        // launchd would restart a killed job, so unload it first.
        if record.launchd.is_some() && launchd::is_loaded(&self.label) {
            launchd::bootout(&self.label)?;
        }
        // Verified again: the process may have stopped in the meantime.
        if record.is_live() {
            self.signal(&record, Signal::KILL)?;
        }
        if self.wait_until_gone(&record, Duration::from_secs(10))? {
            let _ = std::fs::remove_file(self.paths.record_file());
            return Ok(Stopped::Killed { pid: record.pid });
        }
        Err(ServiceError::StopTimeout {
            pid: record.pid,
            secs: timeout.as_secs(),
        })
    }

    fn signal(&self, record: &Record, signal: Signal) -> Result<()> {
        let pid = i32::try_from(record.pid)
            .ok()
            .and_then(Pid::from_raw)
            .filter(|_| record.pid > 1 && record.is_live())
            .ok_or_else(|| ServiceError::NotOurs {
                lock: self.paths.lock_file().display().to_string(),
            })?;
        match rustix::process::kill_process(pid, signal) {
            // Exited in between.
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(e) => Err(ServiceError::io(
                format!("signalling pid {}", record.pid),
                e.into(),
            )),
        }
    }

    fn wait_until_gone(&self, record: &Record, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            // The lock is released when the process exits, however it exits. A new instance may
            // already hold it again (launchd).
            if !is_locked(&self.paths)? || read(&self.paths).is_some_and(|r| r.pid != record.pid) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// After `disable`, a job that kept running stays loaded until it stops.
    fn unload_if_disabled(&self) {
        if cfg!(target_os = "macos") && !self.starts_at_login() && launchd::is_loaded(&self.label) {
            let _ = launchd::bootout(&self.label);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunGuard;
    use crate::record::tests::record;

    fn service(dir: &Path) -> Service {
        Service {
            paths: crate::paths::tests::under(dir),
            exe: "/nonexistent/ferrocrawl".into(),
            label: format!("dev.ferrocrawl.test-{}", std::process::id()),
        }
    }

    fn free() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[test]
    fn nothing_running_is_stopped_and_stopping_it_is_not_an_error() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let status = service.status(Path::new("/c.toml")).unwrap();
        assert_eq!(status.state, State::Stopped);
        assert!(!status.stale && status.pid.is_none());
        assert_eq!(
            service.stop(Duration::from_secs(1), false).unwrap(),
            Stopped::NotRunning
        );
    }

    #[test]
    fn a_record_without_a_lock_is_stale_and_its_process_is_never_signalled() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        // The record names a live process that isn't ours: its PID was reused, say.
        let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
        drop(RunGuard::acquire(&service.paths, record(bystander.id())).unwrap());
        let status = service.status(Path::new("/c.toml")).unwrap();
        assert_eq!((status.state, status.stale), (State::Stopped, true));
        assert_eq!(
            service.stop(Duration::from_secs(1), true).unwrap(),
            Stopped::NotRunning
        );
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "bystander was killed"
        );
        assert!(!service.status(Path::new("/c.toml")).unwrap().stale);
        bystander.kill().unwrap();
        bystander.wait().unwrap();
    }

    #[test]
    fn a_lock_holder_that_does_not_match_the_record_is_never_signalled() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
        let mut reused = record(bystander.id());
        reused.fingerprint = "lstart:Thu Jan  1 00:00:00 1970".into();
        let _held = RunGuard::acquire(&service.paths, reused).unwrap();
        assert!(matches!(
            service.stop(Duration::from_secs(1), true),
            Err(ServiceError::NotOurs { .. })
        ));
        let status = service.status(Path::new("/c.toml")).unwrap();
        assert_eq!(status.state, State::Unhealthy);
        assert!(bystander.try_wait().unwrap().is_none());
        bystander.kill().unwrap();
        bystander.wait().unwrap();
    }

    #[test]
    fn a_live_instance_that_does_not_answer_is_starting_then_unhealthy() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let mut own = record(std::process::id());
        own.bind = free();
        own.admin_bind = free();
        let guard = RunGuard::acquire(&service.paths, own.clone()).unwrap();
        let status = service.status(Path::new("/c.toml")).unwrap();
        assert_eq!(status.state, State::Starting);
        assert_eq!(status.config, own.config, "the running configuration wins");
        guard.stopping().unwrap();
        assert_eq!(
            service.status(Path::new("/c.toml")).unwrap().state,
            State::Stopping
        );
        drop(guard);
        own.started_at -= 1000;
        let _guard = RunGuard::acquire(&service.paths, own).unwrap();
        let status = service.status(Path::new("/c.toml")).unwrap();
        assert_eq!(status.state, State::Unhealthy);
        assert!(status.problem.unwrap().contains("/livez"));
        assert!(status.uptime_secs.unwrap() >= 1000);
    }

    #[test]
    fn a_taken_port_is_named_with_its_key_before_anything_is_spawned() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = Config::default();
        config.server.bind = free();
        config.server.admin_bind = taken.local_addr().unwrap();
        let path = dir.path().join("c.toml");
        let launch = Launch {
            config_path: &path,
            config: &config,
        };
        let err = service.start(launch, Duration::from_secs(1)).unwrap_err();
        assert!(
            matches!(&err, ServiceError::PortInUse { key: "server.admin_bind", addr, .. } if *addr == config.server.admin_bind),
            "{err}"
        );
        assert!(err.to_string().contains("c.toml"));
        let mut config = config.clone();
        config.server.bind.set_port(0);
        let launch = Launch {
            config_path: &path,
            config: &config,
        };
        assert!(matches!(
            service.start(launch, Duration::from_secs(1)),
            Err(ServiceError::NoFixedPort { key: "server.bind" })
        ));
    }

    #[test]
    fn a_process_that_dies_while_starting_is_reported_with_its_log() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("ferrocrawl");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"args: $*\"\necho boom >&2\nexit 3\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let service = Service {
            exe: script,
            ..service(dir.path())
        };
        let mut config = Config::default();
        config.server.bind = free();
        config.server.admin_bind = free();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "").unwrap();
        service.paths.prepare().unwrap();
        std::fs::write(service.paths.log_file(), "from an earlier run\n").unwrap();
        let err = service
            .start(
                Launch {
                    config_path: &path,
                    config: &config,
                },
                Duration::from_secs(20),
            )
            .unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, ServiceError::StartFailed { .. }), "{text}");
        assert!(
            text.contains("boom") && text.contains("service run"),
            "{text}"
        );
        assert!(!text.contains("earlier run"), "{text}");
    }

    #[test]
    fn starting_with_another_configuration_is_refused() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let _guard = RunGuard::acquire(&service.paths, record(std::process::id())).unwrap();
        let config = Config::default();
        let start = |path: &str| {
            service.start(
                Launch {
                    config_path: Path::new(path),
                    config: &config,
                },
                Duration::from_secs(1),
            )
        };
        assert!(matches!(
            start("/other.toml"),
            Err(ServiceError::DifferentConfig { .. })
        ));
        assert_eq!(
            start("/c/ferrocrawl.toml").unwrap(),
            Started::AlreadyRunning {
                pid: std::process::id()
            }
        );
    }

    #[test]
    fn a_changed_configuration_needs_a_restart() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "a").unwrap();
        let mut own = record(std::process::id());
        own.config = path.clone();
        own.config_digest = config_digest(&path);
        let _guard = RunGuard::acquire(&service.paths, own).unwrap();
        assert!(!service.status(&path).unwrap().restart_needed);
        std::fs::write(&path, "b").unwrap();
        assert!(service.status(&path).unwrap().restart_needed);
    }

    #[test]
    fn the_login_agent_runs_this_binary_with_this_configuration() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path());
        let config = Config::default();
        let launch = Launch {
            config_path: Path::new("/cfg/f.toml"),
            config: &config,
        };
        let agent = service.agent(launch).unwrap();
        assert_eq!(
            agent.program[..6],
            [
                "/nonexistent/ferrocrawl",
                "--config",
                "/cfg/f.toml",
                "service",
                "run",
                "--launchd"
            ]
        );
        assert_eq!(agent.workdir, Path::new("/cfg"));
        assert_eq!(agent.exit_timeout, 45);
        assert!(agent.restart_on_failure);
        #[cfg(target_os = "macos")]
        {
            let file = service.enable(launch).unwrap();
            assert!(file.starts_with(dir.path()));
            assert!(service.starts_at_login());
            assert!(service.disable().unwrap());
            assert!(!service.starts_at_login());
        }
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(
            service.enable(launch),
            Err(ServiceError::MacOnly(_))
        ));
    }
}
