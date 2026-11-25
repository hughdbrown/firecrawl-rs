//! Running `ferrocrawl` commands for the menu.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A command the menu can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
    Doctor,
}

impl Job {
    /// What the menu says while it runs.
    #[must_use]
    pub fn progress(self) -> &'static str {
        match self {
            Self::Start => "Starting…",
            Self::Stop => "Stopping…",
            Self::Restart => "Restarting…",
            Self::Enable | Self::Disable => "Changing login item…",
            Self::Doctor => "Running doctor…",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Start => &["service", "start"],
            Self::Stop => &["service", "stop"],
            Self::Restart => &["service", "restart"],
            Self::Enable => &["service", "enable"],
            Self::Disable => &["service", "disable"],
            Self::Doctor => &["doctor"],
        }
    }
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub job: Job,
    pub ok: bool,
    pub output: String,
}

/// Where `ferrocrawl` may be: next to this app's binary, then the usual install directories.
/// `PATH` is not searched, so nothing can be slipped in front of it.
#[must_use]
pub fn find_binary(own_exe: &Path, home: &Path) -> Option<PathBuf> {
    let beside = own_exe.parent().map(|dir| dir.join("ferrocrawl"));
    let usual = [
        home.join(".local/bin/ferrocrawl"),
        home.join(".cargo/bin/ferrocrawl"),
        PathBuf::from("/opt/homebrew/bin/ferrocrawl"),
        PathBuf::from("/usr/local/bin/ferrocrawl"),
    ];
    beside
        .into_iter()
        .chain(usual)
        .find(|path| path.is_absolute() && path.is_file())
}

/// The command for `job`. `config` is passed only if it exists: without one, `start` uses (and
/// if needed creates) the per-user file.
#[must_use]
pub fn command(binary: &Path, config: &Path, label: &str, job: Job) -> Command {
    let mut command = Command::new(binary);
    if config.is_file() {
        command.arg("--config").arg(config);
    }
    command.args(job.args());
    if label != fc_service::LABEL && job != Job::Doctor {
        command.args(["--label", label]);
    }
    // Relative storage paths resolve as they do for the service.
    let dir = fc_service::workdir_for(config);
    if dir.is_dir() {
        command.current_dir(dir);
    }
    if let Some(home) = std::env::home_dir() {
        command.env(
            "PATH",
            fc_service::tool_path(std::env::var_os("PATH"), &home),
        );
    }
    command.stdin(Stdio::null());
    command
}

/// Run `job` to its end. Call off the main thread.
#[must_use]
pub fn run(binary: &Path, config: &Path, label: &str, job: Job) -> Finished {
    match command(binary, config, label, job).output() {
        Ok(output) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Finished {
                job,
                ok: output.status.success(),
                output: text.trim().to_string(),
            }
        }
        Err(e) => Finished {
            job,
            ok: false,
            output: format!("{} could not be run: {e}", binary.display()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_binary_beside_the_app_wins_over_installed_ones() {
        let home = tempfile::tempdir().unwrap();
        let app = home.path().join("app/ferrocrawl-menubar");
        assert!(find_binary(&app, home.path()).is_none_or(|p| !p.starts_with(home.path())));
        let installed = home.path().join(".local/bin/ferrocrawl");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        assert_eq!(find_binary(&app, home.path()), Some(installed));
        let beside = home.path().join("app/ferrocrawl");
        std::fs::create_dir_all(beside.parent().unwrap()).unwrap();
        std::fs::write(&beside, "").unwrap();
        assert_eq!(find_binary(&app, home.path()), Some(beside));
    }

    #[test]
    fn commands_name_the_configuration_only_if_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("f.toml");
        let binary = Path::new("/b/ferrocrawl");
        let start = command(binary, &config, fc_service::LABEL, Job::Start);
        assert_eq!(args(&start), ["service", "start"]);
        std::fs::write(&config, "").unwrap();
        let path = config.display().to_string();
        let stop = command(binary, &config, fc_service::LABEL, Job::Stop);
        assert_eq!(args(&stop), ["--config", &path, "service", "stop"]);
        assert_eq!(stop.get_current_dir(), Some(dir.path()));
        let enable = command(binary, &config, "dev.other.x", Job::Enable);
        assert_eq!(
            args(&enable)[2..],
            ["service", "enable", "--label", "dev.other.x"]
        );
        let doctor = command(binary, &config, "dev.other.x", Job::Doctor);
        assert_eq!(args(&doctor)[2..], ["doctor"]);
    }

    #[test]
    fn output_and_failure_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("ferrocrawl");
        std::fs::write(&binary, "#!/bin/sh\necho out\necho err >&2\nexit 2\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.path().join("none.toml");
        let done = run(&binary, &config, fc_service::LABEL, Job::Stop);
        assert_eq!((done.ok, done.output.as_str()), (false, "out\nerr"));
        let done = run(
            Path::new("/nonexistent/x"),
            &config,
            fc_service::LABEL,
            Job::Stop,
        );
        assert!(!done.ok && done.output.contains("could not be run"));
    }
}
