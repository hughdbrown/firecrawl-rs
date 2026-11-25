//! What the service depends on: the container engine, search and the language model.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fc_core::config::Config;

const TIMEOUT: Duration = Duration::from_secs(8);

/// The browser engine's prerequisites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Engine {
    /// Not looked at yet.
    Unknown,
    /// `security.sandbox = "none"`.
    Off,
    NotInstalled,
    NotRunning {
        tool: &'static str,
    },
    MissingImages {
        tool: &'static str,
        images: Vec<String>,
    },
    Ready {
        tool: &'static str,
        version: String,
    },
}

/// Search and language model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Unknown,
    Off,
    Up,
    Down,
}

/// A probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependencies {
    pub engine: Engine,
    pub search: Reach,
    /// The search provider, as the menu names it.
    pub search_name: &'static str,
    pub search_url: String,
    pub llm: Reach,
    pub llm_model: String,
}

impl Default for Dependencies {
    fn default() -> Self {
        Self {
            engine: Engine::Unknown,
            search: Reach::Unknown,
            search_name: "",
            search_url: String::new(),
            llm: Reach::Unknown,
            llm_model: String::new(),
        }
    }
}

impl Dependencies {
    /// Probe everything. Takes up to a few seconds.
    #[must_use]
    pub fn probe(config: &Config, home: &Path) -> Self {
        let reach = |on: bool, url: &str| match on && !url.is_empty() {
            false => Reach::Off,
            true if fc_service::reachable(url, Duration::from_secs(2)) => Reach::Up,
            true => Reach::Down,
        };
        let (search_name, search_url) = match config.search.provider.as_str() {
            "none" => ("", ""),
            "duckduckgo" => ("DuckDuckGo", config.search.duckduckgo_url.as_str()),
            _ => ("SearXNG", config.search.searxng_url.as_str()),
        };
        Self {
            engine: engine(
                config,
                &fc_service::tool_path(std::env::var_os("PATH"), home),
            ),
            search: reach(true, search_url),
            search_name,
            search_url: search_url.into(),
            llm: reach(config.llm.enabled, &config.llm.base_url),
            llm_model: config.llm.model.clone(),
        }
    }
}

fn find(tool: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(tool))
        .find(|file| file.is_file())
}

fn engine(config: &Config, path: &std::ffi::OsStr) -> Engine {
    let tools: &[&'static str] = match config.security.sandbox.as_str() {
        "none" => return Engine::Off,
        "docker" => &["docker"],
        "podman" => &["podman"],
        _ => &["docker", "podman"],
    };
    let run = |program: &Path, args: &[&str]| {
        let mut command = Command::new(program);
        command.args(args).env("PATH", path);
        fc_service::run_bounded(command, TIMEOUT)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let mut stopped = None;
    for tool in tools.iter().copied() {
        let Some(program) = find(tool, path) else {
            continue;
        };
        let Some(version) = run(&program, &["version", "--format", "{{.Server.Version}}"]) else {
            stopped = stopped.or(Some(tool));
            continue;
        };
        let images: Vec<String> = [&config.security.egress_image, &config.browser.image]
            .into_iter()
            .filter(|image| {
                run(
                    &program,
                    &["image", "inspect", "--format", "{{.Id}}", image],
                )
                .is_none()
            })
            .cloned()
            .collect();
        return if images.is_empty() {
            Engine::Ready { tool, version }
        } else {
            Engine::MissingImages { tool, images }
        };
    }
    stopped.map_or(Engine::NotInstalled, |tool| Engine::NotRunning { tool })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// The engine as seen with a fake `docker` as the only tool.
    fn with_docker(script: &str) -> Engine {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("docker");
        std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        engine(&Config::default(), dir.path().as_os_str())
    }

    #[test]
    fn the_engine_is_described_by_what_the_tool_answers() {
        assert_eq!(
            engine(&Config::default(), std::ffi::OsStr::new("/nonexistent")),
            Engine::NotInstalled
        );
        assert_eq!(with_docker("exit 1"), Engine::NotRunning { tool: "docker" });
        assert_eq!(
            with_docker("echo 28.1"),
            Engine::Ready {
                tool: "docker",
                version: "28.1".into()
            }
        );
        let missing = with_docker("case $* in *egress*) exit 1;; esac; echo 28.1");
        assert_eq!(
            missing,
            Engine::MissingImages {
                tool: "docker",
                images: vec!["ferrocrawl-egress:latest".into()]
            }
        );
        let mut config = Config::default();
        config.security.sandbox = "none".into();
        assert_eq!(engine(&config, std::ffi::OsStr::new("/bin")), Engine::Off);
    }

    #[test]
    fn services_are_off_when_not_configured() {
        let mut config = Config::default();
        config.security.sandbox = "none".into();
        config.search.provider = "none".into();
        let found = Dependencies::probe(&config, Path::new("/nonexistent"));
        assert_eq!((found.search, found.llm), (Reach::Off, Reach::Off));
        // The provider in use is the one that is probed, at its own address.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        config.search.provider = "duckduckgo".into();
        config.search.duckduckgo_url.clone_from(&url);
        config.search.searxng_url = "http://127.0.0.1:1".into();
        let found = Dependencies::probe(&config, Path::new("/nonexistent"));
        assert_eq!((found.search, found.search_name), (Reach::Up, "DuckDuckGo"));
        assert_eq!(found.search_url, url);
        config.search.provider = "searxng".into();
        let found = Dependencies::probe(&config, Path::new("/nonexistent"));
        assert_eq!((found.search, found.search_name), (Reach::Down, "SearXNG"));
    }
}
