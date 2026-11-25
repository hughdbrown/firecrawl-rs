//! Per-user launchd agents (macOS): start at login, restart after a crash.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::{Paths, Result, ServiceError};

/// The service's launchd label.
pub const LABEL: &str = "dev.ferrocrawl.service";
/// The menu bar app's launchd label.
pub const MENUBAR_LABEL: &str = "dev.ferrocrawl.menubar";

/// Whether `label` is safe as a launchd label and file name.
#[must_use]
pub fn valid_label(label: &str) -> bool {
    let mut parts = label.split('.');
    label.len() <= 128
        && label.contains('.')
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A launchd agent definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub label: String,
    pub program: Vec<String>,
    pub workdir: PathBuf,
    /// The job's environment.
    pub env: Vec<(String, String)>,
    pub log: PathBuf,
    /// Restart it when it exits with a failure (never after a clean stop).
    pub restart_on_failure: bool,
    /// Seconds launchd waits after SIGTERM before SIGKILL.
    pub exit_timeout: u64,
}

impl Agent {
    /// The property list.
    #[must_use]
    pub fn plist(&self) -> String {
        let args = self
            .program
            .iter()
            .map(|a| format!("    <string>{}</string>\n", escape(a)))
            .collect::<String>();
        let keep_alive = if self.restart_on_failure {
            "  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n  \
             <key>ThrottleInterval</key>\n  <integer>30</integer>\n"
        } else {
            ""
        };
        let env = self
            .env
            .iter()
            .map(|(key, value)| {
                format!(
                    "    <key>{}</key>\n    <string>{}</string>\n",
                    escape(key),
                    escape(value)
                )
            })
            .collect::<String>();
        let log = escape(&self.log.to_string_lossy());
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n  \
             <key>Label</key>\n  <string>{}</string>\n  \
             <key>ProgramArguments</key>\n  <array>\n{args}  </array>\n  \
             <key>WorkingDirectory</key>\n  <string>{}</string>\n  \
             <key>EnvironmentVariables</key>\n  <dict>\n{env}  </dict>\n  \
             <key>RunAtLoad</key>\n  <true/>\n{keep_alive}  \
             <key>ExitTimeOut</key>\n  <integer>{}</integer>\n  \
             <key>ProcessType</key>\n  <string>Interactive</string>\n  \
             <key>StandardOutPath</key>\n  <string>{log}</string>\n  \
             <key>StandardErrorPath</key>\n  <string>{log}</string>\n\
             </dict>\n</plist>\n",
            escape(&self.label),
            escape(&self.workdir.to_string_lossy()),
            self.exit_timeout,
        )
    }

    /// Write the agent so that it starts at the next login. Nothing is started now.
    ///
    /// # Errors
    /// If not on macOS, the label is invalid, or the file can't be written.
    pub fn install(&self, paths: &Paths) -> Result<PathBuf> {
        require_macos("starting at login")?;
        check_label(&self.label)?;
        let file = paths.launch_agent(&self.label);
        let dir = crate::workdir_for(&file);
        std::fs::create_dir_all(&dir).map_err(|e| ServiceError::path("creating", &dir, e))?;
        crate::paths::write_atomic(&file, self.plist().as_bytes(), 0o644)
            .map_err(|e| ServiceError::path("writing", &file, e))?;
        Ok(file)
    }

    /// Whether the installed file is exactly this definition.
    #[must_use]
    pub fn is_installed(&self, paths: &Paths) -> bool {
        std::fs::read_to_string(paths.launch_agent(&self.label))
            .is_ok_and(|text| text == self.plist())
    }
}

fn require_macos(what: &'static str) -> Result<()> {
    if cfg!(target_os = "macos") {
        Ok(())
    } else {
        Err(ServiceError::MacOnly(what))
    }
}

pub(crate) fn check_label(label: &str) -> Result<()> {
    if valid_label(label) {
        Ok(())
    } else {
        Err(ServiceError::Invalid(format!(
            "`{label}` is not a valid launchd label (use dotted letters, digits, `-` and `_`)"
        )))
    }
}

/// Remove the agent file. Returns whether there was one.
///
/// # Errors
/// If not on macOS or it can't be removed.
pub(crate) fn uninstall(paths: &Paths, label: &str) -> Result<bool> {
    require_macos("starting at login")?;
    check_label(label)?;
    let file = paths.launch_agent(label);
    match std::fs::remove_file(&file) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ServiceError::path("removing", &file, e)),
    }
}

/// Run a command, killing it after `timeout`. Meant for commands with little output.
///
/// # Errors
/// If it can't be started or doesn't finish in time.
pub fn run_bounded(mut command: Command, timeout: Duration) -> std::io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the command did not finish in time",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output()
}

fn launchctl(args: &[&str]) -> Result<Output> {
    let mut command = Command::new("/bin/launchctl");
    command.args(args);
    run_bounded(command, Duration::from_secs(60))
        .map_err(|e| ServiceError::io("running launchctl", e))
}

fn target(label: &str) -> String {
    format!("gui/{}/{label}", rustix::process::getuid().as_raw())
}

/// Whether launchd knows the job in this login session.
pub(crate) fn is_loaded(label: &str) -> bool {
    cfg!(target_os = "macos")
        && launchctl(&["print", &target(label)]).is_ok_and(|o| o.status.success())
}

fn expect_success(what: &str, output: &Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    Err(ServiceError::Launchd(format!(
        "launchctl {what} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Load the agent into this session, which also starts it.
pub(crate) fn bootstrap(plist: &Path) -> Result<()> {
    let domain = format!("gui/{}", rustix::process::getuid().as_raw());
    let output = launchctl(&["bootstrap", &domain, &plist.to_string_lossy()])?;
    expect_success("bootstrap", &output)
}

/// Start a loaded agent.
pub(crate) fn kickstart(label: &str) -> Result<()> {
    expect_success("kickstart", &launchctl(&["kickstart", &target(label)])?)
}

/// Unload the agent from this session, stopping it if it runs.
pub(crate) fn bootout(label: &str) -> Result<()> {
    expect_success("bootout", &launchctl(&["bootout", &target(label)])?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> Agent {
        Agent {
            label: "dev.ferrocrawl.test".into(),
            program: vec![
                "/Applications/A & B/ferrocrawl".into(),
                "--config".into(),
                "/tmp/<x>.toml".into(),
            ],
            workdir: "/tmp".into(),
            env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("XDG_DATA_HOME".into(), "/d&d".into()),
            ],
            log: "/tmp/l.log".into(),
            restart_on_failure: true,
            exit_timeout: 45,
        }
    }

    #[test]
    fn labels_cannot_escape_the_agents_directory() {
        let _turn = crate::serial();
        for good in [LABEL, MENUBAR_LABEL, "dev.x-y_z.1"] {
            assert!(valid_label(good), "{good}");
        }
        for bad in ["", "nodot", "../x.y", "a..b", "a/b.c", "a.b c", ".a", "a."] {
            assert!(!valid_label(bad), "{bad}");
        }
    }

    #[test]
    fn the_plist_escapes_its_values_and_restarts_only_after_failure() {
        let _turn = crate::serial();
        let text = agent().plist();
        assert!(text.contains("/Applications/A &amp; B/ferrocrawl"));
        assert!(text.contains("/tmp/&lt;x&gt;.toml"));
        assert!(text.contains("<key>SuccessfulExit</key>\n    <false/>"));
        assert!(text.contains("<key>ExitTimeOut</key>\n  <integer>45</integer>"));
        let once = Agent {
            restart_on_failure: false,
            ..agent()
        };
        assert!(!once.plist().contains("KeepAlive"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_plist_is_valid_and_round_trips_through_plutil() {
        let _turn = crate::serial();
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::paths::tests::under(dir.path());
        let file = agent().install(&paths).unwrap();
        assert_eq!(
            file,
            dir.path()
                .join("Library/LaunchAgents/dev.ferrocrawl.test.plist")
        );
        let output = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["Label"], "dev.ferrocrawl.test");
        assert_eq!(json["ProgramArguments"][2], "/tmp/<x>.toml");
        assert_eq!(json["KeepAlive"]["SuccessfulExit"], false);
        assert_eq!(json["EnvironmentVariables"]["PATH"], "/usr/bin:/bin");
        assert_eq!(json["EnvironmentVariables"]["XDG_DATA_HOME"], "/d&d");
        assert!(agent().is_installed(&paths));
        assert!(
            !Agent {
                exit_timeout: 1,
                ..agent()
            }
            .is_installed(&paths)
        );
        assert!(uninstall(&paths, "dev.ferrocrawl.test").unwrap());
        assert!(!uninstall(&paths, "dev.ferrocrawl.test").unwrap());
        assert!(uninstall(&paths, "../evil.x").is_err());
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn login_items_are_macos_only() {
        let _turn = crate::serial();
        let paths = crate::paths::tests::under(Path::new("/nonexistent"));
        assert!(matches!(
            agent().install(&paths),
            Err(ServiceError::MacOnly(_))
        ));
        assert!(matches!(
            uninstall(&paths, LABEL),
            Err(ServiceError::MacOnly(_))
        ));
    }

    #[test]
    fn a_stuck_command_is_killed() {
        let _turn = crate::serial();
        let mut command = Command::new("sleep");
        command.arg("30");
        let started = Instant::now();
        assert!(run_bounded(command, Duration::from_millis(100)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
