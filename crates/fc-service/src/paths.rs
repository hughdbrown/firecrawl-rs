//! Per-user locations and private file writes.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::{Result, ServiceError};

/// Where the service keeps its state, logs and default configuration: the same per-user places
/// the command line and the MCP server use, so that all of them share one configuration and one
/// database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
    /// The per-user data directory: lock, run record and, unless the configuration says
    /// otherwise, the database and blobs.
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    /// The configuration used when none is named explicitly.
    pub config_file: PathBuf,
}

impl Paths {
    /// Locations for the current user.
    ///
    /// # Errors
    /// If the home directory is unknown or not absolute.
    pub fn for_user() -> Result<Self> {
        let env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Self::resolve(&env)
    }

    /// Locations for the user whose environment is `env` (`HOME` and the XDG variables).
    ///
    /// # Errors
    /// If `HOME` is missing or not absolute.
    pub fn resolve(env: &[(String, String)]) -> Result<Self> {
        let unknown = || ServiceError::Invalid("the home directory is unknown (set HOME)".into());
        let home = env
            .iter()
            .find(|(k, _)| k == "HOME")
            .map(|(_, v)| PathBuf::from(v))
            .filter(|h| h.is_absolute())
            .ok_or_else(unknown)?;
        let state_dir = fc_core::dirs::user_data_dir(env).ok_or_else(unknown)?;
        Ok(Self {
            log_dir: state_dir.join("logs"),
            config_file: fc_core::dirs::user_config_file(env).ok_or_else(unknown)?,
            state_dir,
            home,
        })
    }

    /// The environment of a login item: the usual places for Docker, yt-dlp and ffmpeg, the home
    /// directory, and the data and configuration directories when they aren't the default ones,
    /// because launchd doesn't know the shell's variables. A job must find the files of whoever
    /// enabled it, not those of the session's own `HOME`.
    #[must_use]
    pub fn login_env(&self) -> Vec<(String, String)> {
        let path = tool_path(None, &self.home).to_string_lossy().into_owned();
        let home = self.home.to_string_lossy().into_owned();
        let mut env = vec![("PATH".to_string(), path), ("HOME".to_string(), home)];
        if self.state_dir != self.home.join(".local/share/ferrocrawl")
            && let Some(dir) = self.state_dir.parent()
        {
            env.push(("XDG_DATA_HOME".into(), dir.to_string_lossy().into_owned()));
        }
        if self.config_file != self.home.join(".config/ferrocrawl/ferrocrawl.toml")
            && let Some(dir) = self.config_file.parent().and_then(Path::parent)
        {
            env.push(("XDG_CONFIG_HOME".into(), dir.to_string_lossy().into_owned()));
        }
        env
    }

    #[must_use]
    pub fn lock_file(&self) -> PathBuf {
        self.state_dir.join("service.lock")
    }

    #[must_use]
    pub fn record_file(&self) -> PathBuf {
        self.state_dir.join("service.json")
    }

    #[must_use]
    pub fn log_file(&self) -> PathBuf {
        self.log_dir.join("ferrocrawl.log")
    }

    #[must_use]
    pub fn launch_agent(&self, label: &str) -> PathBuf {
        self.home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    }

    /// Create the state and log directories, readable only by this user.
    ///
    /// # Errors
    /// If a directory can't be created.
    pub fn prepare(&self) -> Result<()> {
        ensure_private_dir(&self.state_dir)?;
        ensure_private_dir(&self.log_dir)
    }

    /// Create the default configuration file if it doesn't exist.
    ///
    /// # Errors
    /// If it can't be written.
    pub fn ensure_config(&self) -> Result<bool> {
        if self.config_file.exists() {
            return Ok(false);
        }
        ensure_private_dir(&crate::workdir_for(&self.config_file))?;
        write_private(&self.config_file, default_config_text().as_bytes())?;
        Ok(true)
    }
}

/// Create `dir` (and parents) with mode 0700. An existing directory is left as it is.
///
/// # Errors
/// If it can't be created.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| ServiceError::path("creating", dir, e))
}

/// Atomically replace `path` with `bytes`, mode 0600: readers see the old or the new file, never
/// a mixture.
///
/// # Errors
/// If the file can't be written or renamed.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic(path, bytes, 0o600).map_err(|e| ServiceError::path("writing", path, e))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = crate::workdir_for(path);
    let mut file = tempfile::Builder::new()
        .prefix(".ferrocrawl-")
        .permissions(std::fs::Permissions::from_mode(mode))
        .tempfile_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The configuration written for a first start: the defaults, spelled out where the service
/// needs them. Storage is left out on purpose: every command then keeps its data in the per-user
/// data directory.
fn default_config_text() -> &'static str {
    "# ferrocrawl configuration, created on the first start. Every key is optional; the\n\
     # defaults suit one user on this machine. Restart the service after editing:\n\
     #   ferrocrawl service restart\n\
     \n\
     [server]\n\
     # `bind` must stay on loopback under the `local` security profile.\n\
     bind = \"127.0.0.1:3002\"\n\
     admin_bind = \"127.0.0.1:3003\"\n\
     public_base_url = \"http://127.0.0.1:3002\"\n"
}

/// `PATH` for the service: what the caller has, then the usual places for Docker, yt-dlp and
/// ffmpeg. launchd and apps started from Finder get only the system directories.
#[must_use]
pub fn tool_path(existing: Option<OsString>, home: &Path) -> OsString {
    let mut dirs: Vec<PathBuf> = existing
        .as_deref()
        .map(|p| {
            std::env::split_paths(p)
                .filter(|d| d.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let extra = [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".local/bin"),
        home.join(".docker/bin"),
        home.join(".orbstack/bin"),
        PathBuf::from("/Applications/Docker.app/Contents/Resources/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/sbin"),
        PathBuf::from("/sbin"),
    ];
    for dir in extra {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    std::env::join_paths(dirs).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The locations of a user whose home is `home`.
    pub(crate) fn under(home: &Path) -> Paths {
        Paths::resolve(&env(&[("HOME", &home.display().to_string())])).unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn locations_are_the_ones_the_command_line_uses() {
        let paths = Paths::resolve(&env(&[("HOME", "/home/a")])).unwrap();
        assert_eq!(
            paths.state_dir,
            Path::new("/home/a/.local/share/ferrocrawl")
        );
        assert_eq!(
            paths.config_file,
            Path::new("/home/a/.config/ferrocrawl/ferrocrawl.toml")
        );
        assert_eq!(
            paths.log_file(),
            Path::new("/home/a/.local/share/ferrocrawl/logs/ferrocrawl.log")
        );
        assert_eq!(
            paths.launch_agent("dev.x"),
            Path::new("/home/a/Library/LaunchAgents/dev.x.plist")
        );
        let login = paths.login_env();
        assert_eq!(login.len(), 2, "only PATH and HOME: {paths:?}");
        assert_eq!(login[1], ("HOME".into(), "/home/a".into()));
        let xdg = Paths::resolve(&env(&[
            ("HOME", "/home/a"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_CONFIG_HOME", "relative"),
        ]))
        .unwrap();
        assert_eq!(xdg.state_dir, Path::new("/data/ferrocrawl"));
        assert_eq!(
            xdg.config_file,
            Path::new("/home/a/.config/ferrocrawl/ferrocrawl.toml")
        );
        // A login item must find the same data as the shell that enabled it.
        assert!(
            xdg.login_env()
                .contains(&("XDG_DATA_HOME".into(), "/data".into()))
        );
        let custom_config = Paths::resolve(&env(&[
            ("HOME", "/home/a"),
            ("XDG_CONFIG_HOME", "/settings"),
        ]))
        .unwrap();
        assert!(
            custom_config
                .login_env()
                .contains(&("XDG_CONFIG_HOME".into(), "/settings".into(),))
        );
        for bad in [env(&[]), env(&[("HOME", "relative")])] {
            assert!(Paths::resolve(&bad).is_err());
        }
    }

    #[test]
    fn writes_are_atomic_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temporary file is left behind, and a missing directory is an error.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(write_private(&dir.path().join("no/f"), b"x").is_err());
    }

    #[test]
    fn the_first_configuration_is_valid_and_leaves_storage_to_the_per_user_default() {
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        assert!(paths.ensure_config().unwrap());
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        let config: fc_core::config::Config = toml::from_str(&text).unwrap();
        config.validate().unwrap();
        assert_eq!(config, fc_core::config::Config::default());
        assert!(!text.contains("storage"), "{text}");
        // An existing file is never overwritten.
        std::fs::write(&paths.config_file, "# mine\n").unwrap();
        assert!(!paths.ensure_config().unwrap());
        assert_eq!(
            std::fs::read_to_string(&paths.config_file).unwrap(),
            "# mine\n"
        );
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&paths.config_file), 0o600);
        paths.prepare().unwrap();
        assert_eq!(mode(&paths.state_dir), 0o700);
    }

    #[test]
    fn tool_path_keeps_the_callers_order_and_adds_missing_directories_once() {
        let path = tool_path(
            Some("/usr/bin:/custom:relative:/usr/bin".into()),
            Path::new("/h"),
        );
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(
            dirs[..2],
            [PathBuf::from("/usr/bin"), PathBuf::from("/custom")]
        );
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(
            !dirs.contains(&PathBuf::from("relative")),
            "relative PATH entries are dropped"
        );
        assert_eq!(
            dirs.iter().filter(|d| *d == Path::new("/usr/bin")).count(),
            1
        );
        assert!(
            std::env::split_paths(&tool_path(None, Path::new("/h")))
                .any(|d| d == Path::new("/usr/bin"))
        );
    }
}
