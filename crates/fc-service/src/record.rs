//! The run record and the single-instance lock.

use std::fs::{File, TryLockError};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Paths, Result, ServiceError, write_private};

/// Where in its life the service is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Running,
    Stopping,
}

/// What a running service says about itself, in `service.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub pid: u32,
    /// The process's start time as the OS reports it, so a reused PID is never mistaken for us.
    pub fingerprint: String,
    /// Seconds since the Unix epoch.
    pub started_at: u64,
    pub version: String,
    pub exe: PathBuf,
    pub config: PathBuf,
    /// SHA-256 of the configuration file when the service started.
    pub config_digest: String,
    pub bind: SocketAddr,
    pub admin_bind: SocketAddr,
    pub base_url: String,
    pub auth: bool,
    /// The launchd label, when launchd started it.
    pub launchd: Option<String>,
    pub phase: Phase,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// An opaque token that differs between two processes that had the same PID. `None` when no such
/// process exists (or it can't be inspected).
#[must_use]
pub fn fingerprint(pid: u32) -> Option<String> {
    let proc_stat = PathBuf::from(format!("/proc/{pid}/stat"));
    if let Ok(stat) = std::fs::read_to_string(proc_stat) {
        // Field 22 (start time in clock ticks); the command name may itself contain spaces.
        let ticks = stat.rsplit_once(") ")?.1.split(' ').nth(19)?;
        return Some(format!("ticks:{ticks}"));
    }
    if cfg!(target_os = "linux") {
        return None;
    }
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .ok()?;
    let started = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !started.is_empty()).then(|| format!("lstart:{started}"))
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

/// Whether an instance holds the lock.
pub(crate) fn is_locked(paths: &Paths) -> Result<bool> {
    let path = paths.lock_file();
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(ServiceError::path("opening", &path, e)),
    };
    // Shared, so that concurrent probes don't see each other.
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(ServiceError::path("locking", &path, e)),
    }
}

pub(crate) fn read(paths: &Paths) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(paths.record_file()).ok()?).ok()
}

impl Record {
    /// Whether the recorded process still exists and is the one that wrote the record.
    #[must_use]
    pub fn is_live(&self) -> bool {
        fingerprint(self.pid).as_deref() == Some(self.fingerprint.as_str())
    }
}

/// Held by the service process for its whole life.
#[derive(Debug)]
pub struct RunGuard {
    _lock: File,
    paths: Paths,
    record: Record,
}

impl RunGuard {
    /// Become the one running instance and publish `record`.
    ///
    /// # Errors
    /// [`ServiceError::AlreadyRunning`] if there is one, or if the state directory isn't writable.
    pub fn acquire(paths: &Paths, record: Record) -> Result<Self> {
        paths.prepare()?;
        let path = paths.lock_file();
        let lock = open_lock(&path).map_err(|e| ServiceError::path("opening", &path, e))?;
        // A status probe holds a shared lock for an instant, so a busy lock is retried briefly.
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    let holder = read(paths).filter(Record::is_live);
                    if holder.is_some() || Instant::now() >= deadline {
                        return Err(ServiceError::AlreadyRunning {
                            pid: holder.map_or(0, |r| r.pid),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(ServiceError::path("locking", &path, e));
                }
            }
        }
        let guard = Self {
            _lock: lock,
            paths: paths.clone(),
            record,
        };
        guard.publish(&guard.record)?;
        Ok(guard)
    }

    fn publish(&self, record: &Record) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|e| ServiceError::Invalid(format!("encoding the run record: {e}")))?;
        write_private(&self.paths.record_file(), &bytes)
    }

    /// Say that a graceful stop has begun.
    ///
    /// # Errors
    /// If the record can't be written.
    pub fn stopping(&self) -> Result<()> {
        self.publish(&Record {
            phase: Phase::Stopping,
            ..self.record.clone()
        })
    }

    /// Remove the record: this was a clean exit.
    pub fn finish(&self) {
        let _ = std::fs::remove_file(self.paths.record_file());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record(pid: u32) -> Record {
        Record {
            pid,
            fingerprint: fingerprint(pid).unwrap_or_default(),
            started_at: now_secs(),
            version: "0.0.0".into(),
            exe: "/bin/ferrocrawl".into(),
            config: "/c/ferrocrawl.toml".into(),
            config_digest: String::new(),
            bind: "127.0.0.1:1".parse().unwrap(),
            admin_bind: "127.0.0.1:2".parse().unwrap(),
            base_url: "http://127.0.0.1:1".into(),
            auth: false,
            launchd: None,
            phase: Phase::Running,
        }
    }

    #[test]
    fn a_fingerprint_identifies_one_process() {
        let _turn = crate::serial();
        let mine = fingerprint(std::process::id()).unwrap();
        assert_eq!(fingerprint(std::process::id()).unwrap(), mine);
        assert_ne!(fingerprint(1).as_deref(), Some(mine.as_str()));
        let mut child = std::process::Command::new("sleep")
            .arg("0")
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(fingerprint(pid), None);
        assert!(record(std::process::id()).is_live());
        assert!(
            !Record {
                fingerprint: "lstart:Thu Jan  1 00:00:00 1970".into(),
                ..record(std::process::id())
            }
            .is_live()
        );
    }

    #[test]
    fn one_instance_at_a_time_and_the_lock_dies_with_its_holder() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::tests::under(dir.path());
        assert!(!is_locked(&paths).unwrap());
        let first = RunGuard::acquire(&paths, record(std::process::id())).unwrap();
        assert!(is_locked(&paths).unwrap());
        assert!(matches!(
            RunGuard::acquire(&paths, record(1)),
            Err(ServiceError::AlreadyRunning { pid }) if pid == std::process::id()
        ));
        // The loser changed nothing.
        assert_eq!(read(&paths).unwrap().pid, std::process::id());
        first.stopping().unwrap();
        assert_eq!(read(&paths).unwrap().phase, Phase::Stopping);
        drop(first);
        // Dropped without finish(): like a crash. The record stays, the lock does not.
        assert!(!is_locked(&paths).unwrap());
        assert!(read(&paths).is_some());
        let second = RunGuard::acquire(&paths, record(std::process::id())).unwrap();
        second.finish();
        assert!(read(&paths).is_none());
    }

    #[test]
    fn a_status_probe_does_not_make_a_starting_instance_fail() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::tests::under(dir.path());
        paths.prepare().unwrap();
        let probe = open_lock(&paths.lock_file()).unwrap();
        probe.try_lock_shared().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(probe);
        });
        RunGuard::acquire(&paths, record(std::process::id())).unwrap();
        release.join().unwrap();
    }

    #[test]
    fn a_damaged_record_is_ignored() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::tests::under(dir.path());
        paths.prepare().unwrap();
        std::fs::write(paths.record_file(), "{").unwrap();
        assert!(read(&paths).is_none());
    }
}
