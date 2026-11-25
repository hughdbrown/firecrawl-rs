//! Configuration loading: file → `FERROCRAWL_*` environment → validation.
//!
//! File lookup order: `--config <path>`, `$FERROCRAWL_CONFIG`, `./ferrocrawl.toml` (only for
//! `serve`), `$XDG_CONFIG_HOME/ferrocrawl/ferrocrawl.toml` (default `~/.config`), defaults.
//!
//! Only `serve` reads the current directory. `mcp` and the CLI are started by agents inside
//! whatever project they work on, and a file from that project must not decide which programs
//! ferrocrawl runs or which networks it may reach.
//!
//! Every key can be overridden with `FERROCRAWL_<SECTION>__<KEY>` (double underscore between
//! path segments), e.g. `FERROCRAWL_SERVER__BIND=127.0.0.1:4000` or
//! `FERROCRAWL_LLM__ENABLED=true`. Values are parsed as TOML when possible (numbers, booleans,
//! arrays, quoted strings) and otherwise taken as plain strings. `FERROCRAWL_CONFIG`,
//! `FERROCRAWL_LOG`, `FERROCRAWL_API_URL`, `FERROCRAWL_API_KEY` and the `FERROCRAWL_*_TESTS` test
//! gates are control variables, not keys.
//!
//! Data goes where `storage` says. When it says nothing, see [`DataHome`].

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fc_core::config::Config;

/// Which command the configuration is for: where its file may be, and where data goes when
/// `storage` is not configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataHome {
    /// `mcp` and the CLI run in whatever directory the user or an agent happens to be in: they
    /// neither trust a file they find there nor leave files behind. Data goes to the per-user
    /// directory.
    User,
    /// `serve` is run from its own directory, recognizable by a configuration file or an existing
    /// `./data`, and keeps its data there; otherwise it uses the per-user directory too.
    Server,
}

/// Load, apply environment overrides, and validate.
pub fn load(explicit: Option<&Path>, home: DataHome) -> Result<Config> {
    load_with_env(explicit, home, std::env::vars())
}

/// The per-user data directory: `$XDG_DATA_HOME/ferrocrawl`, else `~/.local/share/ferrocrawl`
/// (`%LOCALAPPDATA%\ferrocrawl` on Windows).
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

fn user_config_file(env: &[(String, String)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| PathBuf::from(v))
            .filter(|d| d.is_absolute())
    };
    let dir = var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))?;
    Some(dir.join("ferrocrawl/ferrocrawl.toml"))
}

/// Point unconfigured storage at `dir`. Configured storage is left alone as a whole, so that the
/// CLI and a server sharing a configuration always agree.
fn default_storage(table: &mut toml::Table, dir: &Path) -> Result<()> {
    let set = |table: &toml::Table, section: &str, key: &str| {
        table
            .get(section)
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key(key))
    };
    let text = |path: PathBuf| toml::Value::String(path.display().to_string());
    if !set(table, "storage", "database_url") && !set(table, "storage", "blob_dir") {
        // `%`, `?` and `#` are URL syntax.
        let path = dir
            .join("ferrocrawl.db")
            .display()
            .to_string()
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let url = toml::Value::String(format!("sqlite://{path}"));
        set_path(table, &["storage".into(), "database_url".into()], url)?;
        set_path(
            table,
            &["storage".into(), "blob_dir".into()],
            text(dir.join("blobs")),
        )?;
    }
    if !set(table, "browser", "profiles_dir") {
        set_path(
            table,
            &["browser".into(), "profiles_dir".into()],
            text(dir.join("profiles")),
        )?;
    }
    Ok(())
}

/// [`load`] with an explicit environment (for tests).
pub fn load_with_env(
    explicit: Option<&Path>,
    home: DataHome,
    env: impl IntoIterator<Item = (String, String)>,
) -> Result<Config> {
    let env: Vec<(String, String)> = env.into_iter().collect();
    let path: Option<PathBuf> = match explicit {
        Some(p) => Some(p.to_path_buf()),
        None => env
            .iter()
            .find(|(k, _)| k == "FERROCRAWL_CONFIG")
            .map(|(_, v)| PathBuf::from(v))
            .or_else(|| {
                let here = PathBuf::from("ferrocrawl.toml");
                if home == DataHome::Server {
                    return Some(here).filter(|p| p.exists());
                }
                if here.exists() {
                    eprintln!(
                        "note: ./ferrocrawl.toml is not read here; pass --config ferrocrawl.toml \
                         to use it"
                    );
                }
                None
            })
            .or_else(|| user_config_file(&env).filter(|p| p.exists())),
    };
    let mut table: toml::Table = match &path {
        Some(p) => {
            let text = std::fs::read_to_string(p)
                .with_context(|| format!("reading config {}", p.display()))?;
            text.parse()
                .with_context(|| format!("parsing config {}", p.display()))?
        }
        None => toml::Table::new(),
    };
    for (key, value) in &env {
        let Some(rest) = key.strip_prefix("FERROCRAWL_") else {
            continue;
        };
        // Control variables share the prefix but are not configuration keys.
        if rest.is_empty()
            || matches!(rest, "CONFIG" | "LOG" | "API_URL" | "API_KEY")
            || rest.ends_with("_TESTS")
        {
            continue;
        }
        let segments: Vec<String> = rest.split("__").map(str::to_ascii_lowercase).collect();
        set_path(&mut table, &segments, parse_value(value))
            .with_context(|| format!("applying environment override {key}"))?;
    }
    let own_directory = path.is_some() && path != user_config_file(&env)
        || Path::new("./data/ferrocrawl.db").exists();
    if (home == DataHome::User || !own_directory)
        && let Some(dir) = user_data_dir(&env)
    {
        default_storage(&mut table, &dir)?;
    }
    let config: Config = toml::Value::Table(table)
        .try_into()
        .context("invalid configuration (unknown or mistyped key)")?;
    if let Err(problems) = config.validate() {
        let list: Vec<String> = problems.iter().map(ToString::to_string).collect();
        bail!("configuration is invalid:\n  {}", list.join("\n  "));
    }
    Ok(config)
}

fn parse_value(raw: &str) -> toml::Value {
    format!("v = {raw}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut t| t.remove("v"))
        .unwrap_or_else(|| toml::Value::String(raw.to_string()))
}

fn set_path(table: &mut toml::Table, segments: &[String], value: toml::Value) -> Result<()> {
    match segments {
        [] => bail!("empty key"),
        [last] => {
            table.insert(last.clone(), value);
            Ok(())
        }
        [first, rest @ ..] => {
            let entry = table
                .entry(first.clone())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            match entry {
                toml::Value::Table(inner) => set_path(inner, rest, value),
                _ => bail!("`{first}` is not a table"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn precedence_file_then_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(
            &path,
            "[fetch]\nper_host_concurrency = 3\nmax_redirects = 4\n",
        )
        .unwrap();
        let cfg = load_with_env(
            Some(&path),
            DataHome::Server,
            env(&[("FERROCRAWL_FETCH__MAX_REDIRECTS", "7")]),
        )
        .unwrap();
        assert_eq!(cfg.fetch.per_host_concurrency, 3);
        assert_eq!(cfg.fetch.max_redirects, 7);
    }

    #[test]
    fn env_values_parse_as_toml_or_string() {
        let cfg = load_with_env(
            None,
            DataHome::Server,
            env(&[
                ("FERROCRAWL_SEARCH__SEARXNG_URL", "http://searx:8080"),
                ("FERROCRAWL_FETCH__ALLOWED_PORTS", "[80, 443, 9000]"),
                ("FERROCRAWL_FETCH__USE_ENV_PROXY", "true"),
                ("UNRELATED", "x"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg.search.searxng_url, "http://searx:8080");
        assert_eq!(cfg.fetch.allowed_ports, vec![80, 443, 9000]);
        assert!(cfg.fetch.use_env_proxy);
    }

    #[test]
    fn control_variables_are_not_configuration_keys() {
        // FERROCRAWL_LOG selects the log filter and the *_TESTS variables gate test suites;
        // a server started with them set must still load its configuration.
        let cfg = load_with_env(
            None,
            DataHome::Server,
            env(&[
                ("FERROCRAWL_LOG", "debug"),
                ("FERROCRAWL_BROWSER_TESTS", "1"),
                ("FERROCRAWL_LLM_TESTS", "1"),
                ("FERROCRAWL_API_URL", "http://127.0.0.1:3002"),
                ("FERROCRAWL_API_KEY", "fc-x"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg, Config::default());
        // A mistyped override (single underscore) is still an error, not silently ignored.
        assert!(
            load_with_env(
                None,
                DataHome::Server,
                env(&[("FERROCRAWL_SERVER_BIND", "127.0.0.1:1")])
            )
            .is_err()
        );
    }

    #[test]
    fn invalid_values_and_keys_are_reported() {
        let err = load_with_env(
            None,
            DataHome::Server,
            env(&[("FERROCRAWL_SERVER__BIND", "0.0.0.0:3002")]),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("security.profile"), "{err:#}");
        let err = load_with_env(
            None,
            DataHome::Server,
            env(&[("FERROCRAWL_FETCH__NOPE", "1")]),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("unknown"), "{err:#}");
    }

    #[test]
    fn unconfigured_data_goes_to_the_user_directory() {
        let xdg = [("XDG_DATA_HOME", "/x d%"), ("HOME", "/home/u")];
        for home in [DataHome::User, DataHome::Server] {
            let cfg = load_with_env(None, home, env(&xdg)).unwrap();
            assert_eq!(
                cfg.storage.database_url,
                "sqlite:///x d%25/ferrocrawl/ferrocrawl.db"
            );
            assert_eq!(cfg.storage.blob_dir, "/x d%/ferrocrawl/blobs");
            assert_eq!(cfg.browser.profiles_dir, "/x d%/ferrocrawl/profiles");
        }
        // A relative XDG directory is invalid, and no home at all leaves the old default.
        let cfg = load_with_env(
            None,
            DataHome::User,
            env(&[("XDG_DATA_HOME", "rel"), ("HOME", "/home/u")]),
        )
        .unwrap();
        assert_eq!(
            cfg.storage.blob_dir,
            "/home/u/.local/share/ferrocrawl/blobs"
        );
        let cfg = load_with_env(None, DataHome::User, env(&[])).unwrap();
        assert_eq!(cfg.storage.blob_dir, "./data/blobs");
    }

    #[test]
    fn the_per_user_file_is_read_when_no_other_is_named() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join(".config/ferrocrawl/ferrocrawl.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "[fetch]\nmax_redirects = 4\n").unwrap();
        let vars = env(&[("HOME", home.path().to_str().unwrap())]);
        for mode in [DataHome::User, DataHome::Server] {
            let cfg = load_with_env(None, mode, vars.clone()).unwrap();
            assert_eq!(cfg.fetch.max_redirects, 4);
            // It is not a directory of its own, so data still goes to the user directory.
            assert!(
                cfg.storage
                    .blob_dir
                    .ends_with(".local/share/ferrocrawl/blobs")
            );
        }
    }

    #[test]
    fn configured_storage_always_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "[storage]\ndatabase_url = \"sqlite://./mine.db\"\n").unwrap();
        let home = [("HOME", "/home/u")];
        for mode in [DataHome::User, DataHome::Server] {
            let cfg = load_with_env(Some(&path), mode, env(&home)).unwrap();
            assert_eq!(cfg.storage.database_url, "sqlite://./mine.db");
            assert_eq!(cfg.storage.blob_dir, "./data/blobs");
        }
        let cfg = load_with_env(
            None,
            DataHome::User,
            env(&[("HOME", "/home/u"), ("FERROCRAWL_STORAGE__BLOB_DIR", "/b")]),
        )
        .unwrap();
        assert_eq!(cfg.storage.blob_dir, "/b");
        assert_eq!(cfg.storage.database_url, "sqlite://./data/ferrocrawl.db");
        // A file that says nothing about storage: a server keeps ./data, the CLI does not use it.
        std::fs::write(&path, "[fetch]\nmax_redirects = 4\n").unwrap();
        let server = load_with_env(Some(&path), DataHome::Server, env(&home)).unwrap();
        assert_eq!(server.storage.blob_dir, "./data/blobs");
        let cli = load_with_env(Some(&path), DataHome::User, env(&home)).unwrap();
        assert_eq!(
            cli.storage.blob_dir,
            "/home/u/.local/share/ferrocrawl/blobs"
        );
    }
}
