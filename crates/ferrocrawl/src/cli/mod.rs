//! Commands mirroring the official Firecrawl CLI, over the same REST API as everything else.
//!
//! Without `--api-url` a command runs the API in its own process; with it, the command is a
//! client. Output rules, for every command: content goes to stdout (or `-o`), everything else to
//! stderr; `--json` prints the REST response; a failure prints `error [CODE]: message` (with
//! `--json`, the REST error on stdout) and exits 1. Arguments that clap can't parse exit 2, an
//! interrupt 130.

pub mod agent;
pub mod download;
pub mod feedback;
pub mod index;
pub mod interact;
pub mod jobs;
pub mod library;
pub mod map;
pub mod monitor;
pub mod parse;
pub mod scrape;
pub mod search;
pub mod usage;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use fc_core::config::Config;
use fc_mcp::api::{ApiBackend, ApiFailure, ApiRequest};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::backend::{HttpApi, InProcessApi};

/// What a command needs to run.
pub struct Ctx {
    pub api: Arc<dyn ApiBackend>,
    /// The service in this process, when there is no `--api-url`.
    pub local: Option<Arc<InProcessApi>>,
    /// Fires on Ctrl-C.
    pub stop: CancellationToken,
}

/// Why a command failed.
#[derive(Debug)]
pub enum Failure {
    Api(Box<ApiFailure>),
    /// Anything the user has to fix: arguments, files.
    Other(anyhow::Error),
    Interrupted,
}

impl From<ApiFailure> for Failure {
    fn from(e: ApiFailure) -> Self {
        Self::Api(Box::new(e))
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

impl From<serde_json::Error> for Failure {
    fn from(e: serde_json::Error) -> Self {
        Self::Other(e.into())
    }
}

/// A command's outcome: its exit code, or why it failed.
pub type Outcome = std::result::Result<ExitCode, Failure>;

impl Ctx {
    /// Connect to `--api-url`, or start the API in this process.
    pub async fn open(
        config: Config,
        api_url: Option<&str>,
        api_key: Option<String>,
    ) -> Result<Self> {
        let stop = crate::mcp::stop_signal()?;
        Ok(match api_url {
            Some(url) => Self {
                api: Arc::new(HttpApi::new(url, api_key, &config)?),
                local: None,
                stop,
            },
            None => {
                let api = InProcessApi::local(config).await?;
                Self {
                    api: api.clone(),
                    local: Some(api),
                    stop,
                }
            }
        })
    }

    pub fn in_process(&self) -> bool {
        self.local.is_some()
    }

    /// Send a request, giving up on Ctrl-C.
    pub async fn call(&self, request: ApiRequest) -> std::result::Result<Value, Failure> {
        tokio::select! {
            () = self.stop.cancelled() => Err(Failure::Interrupted),
            result = self.api.json(request) => Ok(result?),
        }
    }

    /// Do blocking work (reading the terminal or stdin), giving up on Ctrl-C.
    pub async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> std::result::Result<T, Failure> {
        tokio::select! {
            () = self.stop.cancelled() => Err(Failure::Interrupted),
            done = tokio::task::spawn_blocking(work) => Ok(done.context("reading input")??),
        }
    }

    /// Finish running jobs' bookkeeping and stop the browser.
    pub async fn close(self) {
        if let Some(local) = self.local {
            local.stop().await;
        }
    }
}

/// Print a failure. `--json` gets the REST error body, so scripts read one shape.
pub fn report(failure: Failure, as_json: bool) -> ExitCode {
    match failure {
        Failure::Api(e) if as_json => {
            let body = match e.body {
                Some(body) => *body,
                None => {
                    let code = e.code.as_deref().unwrap_or("SERVICE_UNAVAILABLE");
                    json!({ "success": false, "error": e.message, "code": code })
                }
            };
            if let Err(e) = Output::default().json(&body) {
                eprintln!("error: {e:#}");
            }
        }
        Failure::Api(e) => match &e.code {
            Some(code) => eprintln!("error [{code}]: {}", e.message),
            None => eprintln!("error: {}", e.message),
        },
        Failure::Other(e) => eprintln!("error: {e:#}"),
        Failure::Interrupted => {
            eprintln!("interrupted");
            return ExitCode::from(130);
        }
    }
    ExitCode::FAILURE
}

/// Where output goes and how JSON is laid out.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Output {
    /// Write output to a file instead of stdout.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
    /// Pretty-print JSON output.
    #[arg(long)]
    pub pretty: bool,
}

impl Output {
    /// Write `content` with one trailing newline.
    pub fn write(&self, content: &str) -> Result<()> {
        let content = format!("{}\n", content.trim_end_matches('\n'));
        match &self.output {
            Some(path) => write_file(path, content.as_bytes()),
            None => {
                use std::io::Write as _;
                let mut out = std::io::stdout().lock();
                match out.write_all(content.as_bytes()).and_then(|()| out.flush()) {
                    // `ferrocrawl ... | head` is not a failure.
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                    other => other.context("writing to stdout"),
                }
            }
        }
    }

    pub fn json(&self, value: &Value) -> Result<()> {
        self.write(&self.render(value))
    }

    pub fn render(&self, value: &Value) -> String {
        if self.pretty {
            serde_json::to_string_pretty(value).unwrap_or_default()
        } else {
            value.to_string()
        }
    }

    /// Whether the output file is named like JSON.
    pub fn wants_json(&self) -> bool {
        self.output
            .as_deref()
            .and_then(Path::extension)
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    }
}

/// Write below a directory that the working directory may already have, without following a link
/// out of it: a project can contain one.
pub fn write_contained(path: &Path, content: &[u8]) -> Result<()> {
    for part in path.ancestors() {
        if std::fs::symlink_metadata(part).is_ok_and(|m| m.is_symlink()) {
            anyhow::bail!(
                "{} is a symbolic link, which is not followed here",
                part.display()
            );
        }
    }
    write_file(path, content)
}

/// Make the paths differ, also where file names ignore case, by numbering later ones.
pub fn distinct(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut taken = std::collections::HashSet::new();
    let mut free = |path: &Path| taken.insert(path.to_string_lossy().to_ascii_lowercase());
    paths
        .into_iter()
        .map(|first| {
            let stem = first.with_extension("").display().to_string();
            let extension = first.extension().unwrap_or_default().to_string_lossy();
            let mut path = first.clone();
            let mut n = 1;
            while !free(&path) {
                n += 1;
                path = PathBuf::from(format!("{stem}-{n}.{extension}"));
            }
            path
        })
        .collect()
}

pub fn write_file(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// `a, b,c` → `["a", "b", "c"]`.
pub fn list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Every comma-separated value of a repeatable flag.
pub fn lists(raw: &[String]) -> Vec<String> {
    raw.iter().flat_map(|r| list(r)).collect()
}

/// Insert `value` when there is one.
pub fn put<T: Into<Value>>(body: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        body.insert(key.into(), value.into());
    }
}

/// A JSON argument, or the JSON in a file.
pub fn json_arg(inline: Option<&str>, file: Option<&Path>, name: &str) -> Result<Option<Value>> {
    let text = match (inline, file) {
        (Some(_), Some(_)) => anyhow::bail!("use either --{name} or --{name}-file, not both"),
        (Some(text), None) => text.to_string(),
        (None, Some(path)) => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
        (None, None) => return Ok(None),
    };
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("--{name} is not valid JSON"))
}

/// A webhook URL, or a webhook object as JSON.
pub fn webhook(raw: Option<&str>) -> Result<Option<Value>> {
    match raw {
        None => Ok(None),
        Some(raw) if raw.trim_start().starts_with('{') => serde_json::from_str(raw)
            .map(Some)
            .context("--webhook is not valid JSON"),
        Some(url) => Ok(Some(json!(url))),
    }
}

/// Firecrawl job IDs are UUIDs.
pub fn is_job_id(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::parse_str(text).is_ok()
}

/// `--only-main-content` / `--full-page` → `onlyMainContent`.
pub fn main_content(only_main: bool, full_page: bool) -> Result<Option<bool>> {
    match (only_main, full_page) {
        (true, true) => {
            anyhow::bail!("use either --only-main-content or --full-page, not both")
        }
        (true, false) => Ok(Some(true)),
        (false, true) => Ok(Some(false)),
        (false, false) => Ok(None),
    }
}

/// Scrape formats by their REST names, whatever their case.
pub fn formats(raw: &[String]) -> Result<Vec<String>> {
    const KNOWN: &[&str] = &[
        "markdown",
        "html",
        "rawHtml",
        "rawBase64",
        "links",
        "images",
        "screenshot",
        "summary",
        "changeTracking",
        "json",
        "attributes",
        "branding",
        "audio",
        "video",
        "product",
        "menu",
        "highlights",
        "question",
    ];
    let mut out: Vec<String> = Vec::new();
    for name in lists(raw) {
        let Some(known) = KNOWN.iter().find(|k| k.eq_ignore_ascii_case(&name)) else {
            anyhow::bail!(
                "unknown format `{name}`; known formats: {}",
                KNOWN.join(", ")
            );
        };
        if !out.iter().any(|f| f == known) {
            out.push((*known).to_string());
        }
    }
    Ok(out)
}

/// Where state that outlives a command is kept.
pub fn state_dir() -> Option<PathBuf> {
    let env: Vec<(String, String)> = std::env::vars().collect();
    crate::config::user_data_dir(&env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_formats() {
        assert_eq!(list(" a, ,b "), ["a", "b"]);
        assert_eq!(
            formats(&["Markdown,links".into(), "RAWHTML".into(), "links".into()]).unwrap(),
            ["markdown", "links", "rawHtml"]
        );
        assert!(formats(&["nope".into()]).is_err());
        assert!(main_content(true, true).is_err());
        assert_eq!(main_content(false, true).unwrap(), Some(false));
    }

    #[test]
    fn json_comes_from_one_place() {
        assert_eq!(
            json_arg(Some("{\"a\":1}"), None, "x").unwrap(),
            Some(json!({"a": 1}))
        );
        assert!(json_arg(Some("{"), None, "x").is_err());
        assert!(json_arg(Some("{}"), Some(Path::new("f")), "x").is_err());
        assert_eq!(
            webhook(Some("https://h")).unwrap(),
            Some(json!("https://h"))
        );
        assert_eq!(
            webhook(Some("{\"url\":\"u\"}")).unwrap(),
            Some(json!({"url": "u"}))
        );
    }

    #[test]
    fn paths_are_numbered_apart() {
        let paths = ["a/x.md", "A/X.md", "a/x-2.md", "a/y.md"].map(PathBuf::from);
        let want = ["a/x.md", "A/X-2.md", "a/x-2-2.md", "a/y.md"].map(PathBuf::from);
        assert_eq!(distinct(paths), want);
    }

    #[test]
    fn only_uuids_are_job_ids() {
        assert!(is_job_id("0197a000-0000-7000-8000-000000000000"));
        for no in ["example.com", "0197a00000007000800000000000000000", "x"] {
            assert!(!is_job_id(no), "{no}");
        }
    }
}
