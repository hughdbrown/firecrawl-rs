//! Configuration loading: file → `FERROCRAWL_*` environment → validation.
//!
//! File lookup order: `--config <path>`, `$FERROCRAWL_CONFIG`, `./ferrocrawl.toml`, defaults.
//! Every key can be overridden with `FERROCRAWL_<SECTION>__<KEY>` (double underscore between
//! path segments), e.g. `FERROCRAWL_SERVER__BIND=127.0.0.1:4000` or
//! `FERROCRAWL_LLM__ENABLED=true`. Values are parsed as TOML when possible (numbers, booleans,
//! arrays, quoted strings) and otherwise taken as plain strings. `FERROCRAWL_CONFIG`,
//! `FERROCRAWL_LOG` and the `FERROCRAWL_*_TESTS` test gates are control variables, not keys.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fc_core::config::Config;

/// Load, apply environment overrides, and validate.
pub fn load(explicit: Option<&Path>) -> Result<Config> {
    load_with_env(explicit, std::env::vars())
}

/// [`load`] with an explicit environment (for tests).
pub fn load_with_env(
    explicit: Option<&Path>,
    env: impl IntoIterator<Item = (String, String)>,
) -> Result<Config> {
    let env: Vec<(String, String)> = env.into_iter().collect();
    let path: Option<PathBuf> = match explicit {
        Some(p) => Some(p.to_path_buf()),
        None => env
            .iter()
            .find(|(k, _)| k == "FERROCRAWL_CONFIG")
            .map(|(_, v)| PathBuf::from(v))
            .or_else(|| Some(PathBuf::from("ferrocrawl.toml")).filter(|p| p.exists())),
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
        if rest.is_empty() || matches!(rest, "CONFIG" | "LOG") || rest.ends_with("_TESTS") {
            continue;
        }
        let segments: Vec<String> = rest.split("__").map(str::to_ascii_lowercase).collect();
        set_path(&mut table, &segments, parse_value(value))
            .with_context(|| format!("applying environment override {key}"))?;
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
            env(&[
                ("FERROCRAWL_LOG", "debug"),
                ("FERROCRAWL_BROWSER_TESTS", "1"),
                ("FERROCRAWL_LLM_TESTS", "1"),
            ]),
        )
        .unwrap();
        assert_eq!(cfg, Config::default());
        // A mistyped override (single underscore) is still an error, not silently ignored.
        assert!(load_with_env(None, env(&[("FERROCRAWL_SERVER_BIND", "127.0.0.1:1")])).is_err());
    }

    #[test]
    fn invalid_values_and_keys_are_reported() {
        let err =
            load_with_env(None, env(&[("FERROCRAWL_SERVER__BIND", "0.0.0.0:3002")])).unwrap_err();
        assert!(format!("{err:#}").contains("security.profile"), "{err:#}");
        let err = load_with_env(None, env(&[("FERROCRAWL_FETCH__NOPE", "1")])).unwrap_err();
        assert!(format!("{err:#}").contains("unknown"), "{err:#}");
    }
}
