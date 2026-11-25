//! Where one user's ferrocrawl keeps its files. Pure: the environment is passed in.
//!
//! The command line, the MCP server, the background service and the menu bar app all use these,
//! so that they find the same configuration and the same data.

use std::path::PathBuf;

/// The per-user data directory: `$XDG_DATA_HOME/ferrocrawl`, else `~/.local/share/ferrocrawl`
/// (`%LOCALAPPDATA%\ferrocrawl` on Windows).
#[must_use]
pub fn user_data_dir(env: &[(String, String)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(k, v)| k == name && !v.is_empty())
            .map(|(_, v)| PathBuf::from(v))
    };
    // The XDG rules: a relative path is invalid and ignored.
    if let Some(dir) = var("XDG_DATA_HOME").filter(|d| d.is_absolute()) {
        return Some(dir.join("ferrocrawl"));
    }
    if cfg!(windows) {
        return Some(var("LOCALAPPDATA")?.join("ferrocrawl"));
    }
    Some(
        var("HOME")
            .filter(|d| d.is_absolute())?
            .join(".local/share/ferrocrawl"),
    )
}

/// The per-user configuration file: `$XDG_CONFIG_HOME/ferrocrawl/ferrocrawl.toml`, else
/// `~/.config/ferrocrawl/ferrocrawl.toml`.
#[must_use]
pub fn user_config_file(env: &[(String, String)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| PathBuf::from(v))
            .filter(|d| d.is_absolute())
    };
    let dir = var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))?;
    Some(dir.join("ferrocrawl/ferrocrawl.toml"))
}
