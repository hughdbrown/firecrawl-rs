//! The service log: append, rotate by size, tail and follow.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Result, ServiceError};

/// When to rotate and how many old files to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPolicy {
    pub max_bytes: u64,
    pub max_files: u32,
}

/// The service's log file. The process's stdout and stderr go to it, so it also catches panics.
#[derive(Debug, Clone)]
pub struct LogFile {
    path: PathBuf,
    policy: LogPolicy,
}

fn numbered(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

impl LogFile {
    #[must_use]
    pub fn new(path: PathBuf, policy: LogPolicy) -> Self {
        Self { path, policy }
    }

    /// Open for appending, readable only by this user.
    ///
    /// # Errors
    /// If it can't be opened.
    pub fn open(&self) -> Result<File> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|e| ServiceError::path("opening", &self.path, e))
    }

    /// Move the log aside if it has reached its size limit. Returns whether it did.
    ///
    /// # Errors
    /// If a file can't be renamed.
    pub fn rotate_if_full(&self) -> Result<bool> {
        let size = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if size < self.policy.max_bytes.max(1) {
            return Ok(false);
        }
        let keep = self.policy.max_files;
        if keep == 0 {
            std::fs::remove_file(&self.path)
                .map_err(|e| ServiceError::path("removing", &self.path, e))?;
            return Ok(true);
        }
        for n in (1..keep).rev() {
            let from = numbered(&self.path, n);
            if from.exists() {
                std::fs::rename(&from, numbered(&self.path, n + 1))
                    .map_err(|e| ServiceError::path("renaming", &from, e))?;
            }
        }
        std::fs::rename(&self.path, numbered(&self.path, 1))
            .map_err(|e| ServiceError::path("renaming", &self.path, e))?;
        Ok(true)
    }

    /// Point this process's stdout and stderr at the log.
    ///
    /// # Errors
    /// If it can't be opened or the descriptors can't be replaced.
    pub fn capture_stdio(&self) -> Result<()> {
        let file = self.open()?;
        rustix::stdio::dup2_stdout(&file)
            .and_then(|()| rustix::stdio::dup2_stderr(&file))
            .map_err(|e| ServiceError::path("redirecting output to", &self.path, e.into()))
    }

    /// Rotate on size and keep capturing, until the process exits. Nothing written is lost:
    /// output goes to the renamed file until the new one is in place.
    pub fn maintain(self, every: Duration) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("log-rotation".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(every);
                    match self.rotate_if_full() {
                        // Also recreates the log if someone deleted it.
                        Ok(rotated) if rotated || !self.path.exists() => {
                            if let Err(e) = self.capture_stdio() {
                                eprintln!("log rotation: {e}");
                            }
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("log rotation: {e}"),
                    }
                }
            })
    }
}

/// The last `lines` lines at or after byte `from`, reading at most 1 MiB.
///
/// # Errors
/// If the file exists but can't be read.
pub fn tail(path: &Path, lines: usize, from: u64) -> Result<Vec<String>> {
    const WINDOW: u64 = 1024 * 1024;
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let start = if from > len { 0 } else { from }.max(len.saturating_sub(WINDOW));
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(WINDOW).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = match read() {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(ServiceError::path("reading", path, e)),
    };
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    let skip = all.len().saturating_sub(lines);
    Ok(all.into_iter().skip(skip).map(str::to_string).collect())
}

/// Copy what is appended to `path` into `out` until `stop` says so, following rotation.
///
/// # Errors
/// If writing to `out` fails.
pub fn follow(
    path: &Path,
    out: &mut dyn Write,
    every: Duration,
    mut stop: impl FnMut() -> bool,
) -> std::io::Result<()> {
    let mut open = File::open(path).ok();
    if let Some(file) = &mut open {
        file.seek(SeekFrom::End(0))?;
    }
    while !stop() {
        if let Some(file) = &mut open {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            out.write_all(&bytes)?;
            out.flush()?;
        }
        let current = std::fs::metadata(path).ok().map(|m| m.ino());
        let held = open
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.ino());
        if current.is_some() && current != held {
            // Rotated: drain what is left in the old file, then start the new one.
            if let Some(file) = &mut open {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                out.write_all(&bytes)?;
            }
            open = File::open(path).ok();
            continue;
        }
        std::thread::sleep(every);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(dir: &Path, max_bytes: u64, max_files: u32) -> LogFile {
        LogFile::new(
            dir.join("f.log"),
            LogPolicy {
                max_bytes,
                max_files,
            },
        )
    }

    #[test]
    fn rotation_shifts_files_and_drops_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let log = log(dir.path(), 4, 2);
        assert!(!log.rotate_if_full().unwrap(), "no file yet");
        for text in ["one!", "two!", "three"] {
            log.open().unwrap().write_all(text.as_bytes()).unwrap();
            assert!(log.rotate_if_full().unwrap());
        }
        let read = |n| std::fs::read_to_string(dir.path().join(n)).ok();
        assert_eq!(read("f.log"), None);
        assert_eq!(read("f.log.1").as_deref(), Some("three"));
        assert_eq!(read("f.log.2").as_deref(), Some("two!"));
        assert_eq!(read("f.log.3"), None);
        log.open().unwrap().write_all(b"abc").unwrap();
        assert!(!log.rotate_if_full().unwrap(), "below the limit");
    }

    #[test]
    fn tail_returns_the_last_lines_after_an_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.log");
        assert!(
            tail(&path, 5, 0).unwrap().is_empty(),
            "a missing log is empty"
        );
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();
        assert_eq!(tail(&path, 2, 0).unwrap(), ["c", "d"]);
        assert_eq!(tail(&path, 9, 4).unwrap(), ["c", "d"]);
        // The log was rotated after the offset was taken.
        assert_eq!(tail(&path, 9, 400).unwrap(), ["a", "b", "c", "d"]);
    }

    #[test]
    fn follow_continues_across_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let log = log(dir.path(), 1, 2);
        let path = dir.path().join("f.log");
        std::fs::write(&path, "old\n").unwrap();
        let mut out = Vec::new();
        let mut step = 0;
        follow(&path, &mut out, Duration::from_millis(1), || {
            step += 1;
            match step {
                2 => log.open().unwrap().write_all(b"first\n").unwrap(),
                4 => {
                    log.open().unwrap().write_all(b"last-in-old\n").unwrap();
                    log.rotate_if_full().unwrap();
                    log.open().unwrap().write_all(b"new\n").unwrap();
                }
                _ => {}
            }
            step > 8
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "first\nlast-in-old\nnew\n");
    }
}
