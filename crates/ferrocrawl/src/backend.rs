//! The two ways to reach the API: a server over HTTP, or the router in this process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, header};
use fc_core::callers::Callers;
use fc_core::config::Config;
use fc_mcp::api::{ApiBackend, ApiFailure, ApiRequest, ApiResponse};
use futures::StreamExt as _;
use serde_json::Value;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Mutex, OnceCell};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;
use url::Url;

use crate::engine::Engine;

/// How much longer than the largest configured limit an in-process response may be.
const MAX_RESPONSE: usize = 256 * 1024 * 1024;

/// The extensions of saved artifacts.
const EXTENSIONS: &[&str] = &[
    "png", "jpg", "webp", "pdf", "mp3", "mp4", "webm", "json", "bin",
];

fn retry_after(value: Option<&HeaderValue>) -> Option<Duration> {
    let secs = value?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// A running ferrocrawl (or any Firecrawl-compatible) server.
#[derive(Debug)]
pub struct HttpApi {
    client: reqwest::Client,
    base: String,
    key: Option<String>,
    hosted: bool,
}

impl HttpApi {
    /// Talk to the server at `base`, with `key` when the caller has none of their own.
    pub fn new(base: &str, key: Option<String>, config: &Config) -> Result<Self> {
        // Not shown: it may hold a password.
        let url = Url::parse(base).context("invalid API URL")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            bail!("invalid API URL: it must be an http(s) URL");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("the API URL must not contain credentials; use --api-key");
        }
        let mut client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // A redirect would carry the API key somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(config.fetch.user_agent.clone());
        if !config.fetch.use_env_proxy {
            client = client.no_proxy();
        }
        Ok(Self {
            client: client.build().context("building the API client")?,
            base: base.trim_end_matches('/').to_string(),
            key: key.filter(|k| !k.trim().is_empty()),
            hosted: url
                .host_str()
                .is_some_and(|h| h == "firecrawl.dev" || h.ends_with(".firecrawl.dev")),
        })
    }
}

#[async_trait::async_trait]
impl ApiBackend for HttpApi {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiFailure> {
        let unreachable =
            |e: reqwest::Error| ApiFailure::unreachable(format!("calling {}: {e}", self.base));
        let mut builder = self
            .client
            .request(request.method, format!("{}{}", self.base, request.path));
        if let Some(kind) = request.content_type {
            builder = builder.header(header::CONTENT_TYPE, kind);
        }
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        if let Some(key) = request.bearer.as_ref().or(self.key.as_ref()) {
            builder = builder.bearer_auth(key);
        }
        let response = builder
            .body(request.body)
            .send()
            .await
            .map_err(unreachable)?;
        Ok(ApiResponse {
            status: response.status().as_u16(),
            retry_after: retry_after(response.headers().get(header::RETRY_AFTER)),
            body: response.bytes().await.map_err(unreachable)?,
        })
    }

    fn probes(&self) -> bool {
        // The hosted service has every endpoint, and probing it could cost something.
        !self.hosted
    }
}

/// The service in this process.
pub struct InProcessApi {
    engine: Engine,
    router: axum::Router,
    /// Turn artifact URLs into local files: nothing serves those URLs.
    localize: bool,
    jobs: OnceCell<()>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for InProcessApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessApi").finish_non_exhaustive()
    }
}

impl InProcessApi {
    /// The local user's own service: the caller is whoever runs this process, so there is no key
    /// to check, and what it stores belongs to the local principal.
    pub async fn local(mut config: Config) -> Result<Arc<Self>> {
        config.server.api_keys.clear();
        config.server.rate_limit_per_minute = 0;
        Self::start(config, true).await
    }

    /// A service for network callers, who present their own keys.
    pub async fn keyed(config: Config) -> Result<Arc<Self>> {
        Self::start(config, false).await
    }

    async fn start(config: Config, localize: bool) -> Result<Arc<Self>> {
        // A local service has no listener, so nothing would answer a session's URLs.
        let engine = Engine::build(config, !localize).await?;
        let router = fc_server::router(engine.state.clone());
        let tasks = Mutex::new(vec![engine.spawn_sweeper(), engine.spawn_interact()]);
        let api = Arc::new(Self {
            engine,
            router,
            localize,
            jobs: OnceCell::new(),
            tasks,
        });
        if localize {
            api.forget_old_files();
        }
        Ok(api)
    }

    /// The links a listener exposes.
    pub fn links(&self, callers: Callers) -> axum::Router {
        fc_server::link_router(self.engine.state.clone(), callers)
    }

    /// The API-key check.
    pub fn authenticator(&self) -> Arc<fc_server::Authenticator> {
        self.engine.state.auth.clone()
    }

    /// Stop running jobs (they go back to the queue) and the browser.
    pub async fn stop(&self) {
        self.engine.shutdown().cancel();
        for task in self.tasks.lock().await.drain(..) {
            let _ = task.await;
        }
        self.engine.stop_browser().await;
    }

    /// Jobs run only in a process that uses them: every agent session has its own `mcp` process,
    /// and most never crawl.
    async fn start_jobs(&self) -> Result<(), ApiFailure> {
        self.jobs
            .get_or_try_init(|| async {
                let task = self
                    .engine
                    .spawn_jobs()
                    .map_err(|e| ApiFailure::unreachable(format!("starting jobs: {e:#}")))?;
                self.tasks.lock().await.push(task);
                Ok(())
            })
            .await
            .map(|_| ())
    }

    fn files_dir(&self) -> PathBuf {
        Path::new(&self.engine.config.storage.blob_dir)
            .parent()
            .unwrap_or(Path::new("."))
            .join("files")
    }

    /// Delete local copies that outlived their artifact.
    fn forget_old_files(&self) {
        let keep = Duration::from_secs(
            self.engine
                .config
                .storage
                .artifact_retention_hours
                .saturating_mul(3600),
        );
        for entry in std::fs::read_dir(self.files_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            // The directory is next to `blob_dir`, wherever that is: it may hold anything else.
            if !is_saved_artifact(&entry.path()) {
                continue;
            }
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > keep));
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    async fn dispatch(&self, request: ApiRequest) -> Result<axum::response::Response, ApiFailure> {
        let failed = |e: axum::http::Error| ApiFailure::unreachable(format!("bad request: {e}"));
        let mut builder = Request::builder()
            .method(request.method)
            .uri(request.path)
            // The router answers only requests that name its host.
            .header(header::HOST, "localhost");
        if let Some(kind) = request.content_type {
            builder = builder.header(header::CONTENT_TYPE, kind);
        }
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        if let Some(key) = request.bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let request = builder.body(Body::from(request.body)).map_err(failed)?;
        match self.router.clone().oneshot(request).await {
            Ok(response) => Ok(response),
            Err(never) => match never {},
        }
    }

    /// Replace artifact URLs in a response with files on this machine. Returns whether any were.
    async fn localize(&self, body: &mut Value) -> bool {
        let mut changed = false;
        let mut urls = Vec::new();
        artifact_urls(body, "", &mut urls);
        for pointer in urls {
            let Some(url) = body.pointer(&pointer).and_then(Value::as_str) else {
                continue;
            };
            if let Some(file) = self.save_artifact(url).await
                && let Some(slot) = body.pointer_mut(&pointer)
            {
                *slot = Value::String(file);
                changed = true;
            }
        }
        changed
    }

    async fn save_artifact(&self, url: &str) -> Option<String> {
        let server = &self.engine.config.server;
        let origin = if server.artifact_origin.is_empty() {
            &server.public_base_url
        } else {
            &server.artifact_origin
        };
        let path = url.strip_prefix(origin.trim_end_matches('/'))?;
        let id = path.strip_prefix("/v2/files/")?.split('?').next()?;
        let id = uuid::Uuid::parse_str(id).ok()?;
        let response = self.dispatch(ApiRequest::get(path)).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let extension = match response
            .headers()
            .get(header::CONTENT_TYPE)?
            .to_str()
            .ok()?
        {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "application/pdf" => "pdf",
            "audio/mpeg" => "mp3",
            "video/mp4" => "mp4",
            "video/webm" => "webm",
            "application/json" => "json",
            _ => "bin",
        };
        let dir = std::path::absolute(self.files_dir()).ok()?;
        tokio::fs::create_dir_all(&dir).await.ok()?;
        let file = dir.join(format!("{id}.{extension}"));
        // Streamed: audio and video can be larger than any response held in memory.
        let copied: std::io::Result<()> = async {
            let mut out = tokio::fs::File::create(&file).await?;
            let mut body = response.into_body().into_data_stream();
            while let Some(chunk) = body.next().await {
                out.write_all(&chunk.map_err(std::io::Error::other)?)
                    .await?;
            }
            out.flush().await
        }
        .await;
        if copied.is_err() {
            let _ = tokio::fs::remove_file(&file).await;
            return None;
        }
        Url::from_file_path(&file).ok().map(String::from)
    }
}

/// Whether a file is named as `save_artifact` names them.
fn is_saved_artifact(path: &Path) -> bool {
    let name = |part: Option<&std::ffi::OsStr>| part.and_then(|p| p.to_str()).map(str::to_string);
    name(path.file_stem()).is_some_and(|stem| uuid::Uuid::parse_str(&stem).is_ok())
        && name(path.extension()).is_some_and(|e| EXTENSIONS.contains(&e.as_str()))
}

/// JSON pointers of the response fields that hold artifact URLs. Page content is never a match:
/// only the fields the API itself fills are looked at.
fn artifact_urls(value: &Value, at: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                let here = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                match (key.as_str(), inner) {
                    ("screenshot" | "audio" | "video", Value::String(_)) => found.push(here),
                    ("screenshots" | "pdfs", Value::Array(items)) => {
                        found.extend((0..items.len()).map(|i| format!("{here}/{i}")));
                    }
                    // Search results are grouped by source below `data`.
                    ("data" | "actions" | "web" | "news" | "images", _) => {
                        artifact_urls(inner, &here, found)
                    }
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            for (i, inner) in items.iter().enumerate() {
                artifact_urls(inner, &format!("{at}/{i}"), found);
            }
        }
        _ => {}
    }
}

/// Paths whose requests create or follow background jobs.
fn needs_jobs(path: &str) -> bool {
    [
        "crawl",
        "batch",
        "extract",
        "agent",
        "monitor",
        "deep-research",
    ]
    .iter()
    .any(|kind| {
        ["/v1/", "/v2/"].iter().any(|version| {
            path.strip_prefix(version)
                .and_then(|p| p.strip_prefix(kind))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
        })
    })
}

#[async_trait::async_trait]
impl ApiBackend for InProcessApi {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiFailure> {
        if request.method != axum::http::Method::OPTIONS && needs_jobs(&request.path) {
            self.start_jobs().await?;
        }
        let response = self.dispatch(request).await?;
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers().get(header::RETRY_AFTER));
        let mut body = to_bytes(response.into_body(), MAX_RESPONSE)
            .await
            .map_err(|e| ApiFailure::unreachable(format!("reading the response: {e}")))?;
        if self.localize
            && (200..300).contains(&status)
            && let Ok(mut value) = serde_json::from_slice::<Value>(&body)
            && self.localize(&mut value).await
        {
            body = value.to_string().into();
        }
        Ok(ApiResponse {
            status,
            retry_after,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_fields_the_api_fills_are_artifacts() {
        let mut found = Vec::new();
        artifact_urls(
            &json!({"data": [{"screenshot": "u", "links": ["u"], "markdown": "u", "metadata": {"screenshot": "u"},
                "json": {"screenshot": "u"}, "actions": {"screenshots": ["a", "b"], "pdfs": ["c"]}}]}),
            "",
            &mut found,
        );
        found.sort();
        assert_eq!(
            found,
            [
                "/data/0/actions/pdfs/0",
                "/data/0/actions/screenshots/0",
                "/data/0/actions/screenshots/1",
                "/data/0/screenshot"
            ]
        );
    }

    #[test]
    fn search_results_carry_artifacts_too() {
        let mut found = Vec::new();
        artifact_urls(
            &json!({"success": true, "data": {
                "web": [{"url": "u", "screenshot": "a"}], "news": [{"screenshot": "b"}]}}),
            "",
            &mut found,
        );
        found.sort();
        assert_eq!(found, ["/data/news/0/screenshot", "/data/web/0/screenshot"]);
    }

    #[test]
    fn jobs_start_for_the_operations_that_have_them() {
        for yes in [
            "/v2/crawl",
            "/v2/crawl/x?skip=1",
            "/v1/batch/scrape",
            "/v2/agent",
            "/v2/monitor/a/run",
        ] {
            assert!(needs_jobs(yes), "{yes}");
        }
        for no in [
            "/v2/scrape",
            "/v2/map",
            "/v2/search",
            "/v2/crawler",
            "/v2/team/credit-usage",
        ] {
            assert!(!needs_jobs(no), "{no}");
        }
    }

    #[test]
    fn api_urls_are_checked() {
        let config = Config::default();
        for bad in ["nope", "ftp://x", "http://user:pw@x", "file:///x"] {
            assert!(HttpApi::new(bad, None, &config).is_err(), "{bad}");
        }
        for secret in [
            "ftp://user:hunter2@x",
            "http://user:hunter2@x",
            "http://user:hunter2@x y",
        ] {
            let said = format!("{:#}", HttpApi::new(secret, None, &config).unwrap_err());
            assert!(!said.contains("hunter2"), "{said}");
        }
        let api = HttpApi::new("http://127.0.0.1:3002/", Some(" ".into()), &config).unwrap();
        assert_eq!(api.base, "http://127.0.0.1:3002");
        assert!(api.key.is_none() && api.probes());
        let hosted = HttpApi::new("https://api.firecrawl.dev", None, &config).unwrap();
        assert!(!hosted.probes());
    }
}
