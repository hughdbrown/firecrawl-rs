//! Configuration structs and validation (`ferrocrawl.toml`).
//!
//! Loading (file + `FERROCRAWL_*` env + CLI) is done by the binary. Every struct has defaults
//! matching `PROMPT.md` §5 so an empty file is a valid local configuration.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// Root configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub fetch: FetchConfig,
    pub proxy: ProxyConfig,
    pub security: SecurityConfig,
    pub budgets: BudgetConfig,
    pub browser: BrowserConfig,
    pub interact: InteractConfig,
    pub adblock: AdblockConfig,
    pub search: SearchConfig,
    pub llm: LlmConfig,
    pub media: MediaConfig,
    pub ocr: OcrConfig,
    pub indexes: IndexesConfig,
    pub tools: ToolsConfig,
    pub mail: MailConfig,
    pub mcp: McpConfig,
    pub storage: StorageConfig,
    pub log: LogConfig,
}

/// One configured API key, bound to a stable principal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyConfig {
    /// Stable principal ID that owns everything created with this key.
    pub principal: String,
    /// Lowercase hex SHA-256 of the raw key. Raw keys are never stored in config.
    pub key_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub admin_bind: SocketAddr,
    pub public_base_url: String,
    pub trusted_proxies: Vec<String>,
    pub artifact_origin: String,
    /// Names clients may address the listeners by, besides their own addresses, loopback names and
    /// the hosts of `public_base_url` and `artifact_origin`.
    pub allowed_hosts: Vec<String>,
    /// Browser origins that may call the API, besides that of `public_base_url`. Requests without
    /// an `Origin` are not from a page.
    pub allowed_origins: Vec<String>,
    pub api_keys: Vec<ApiKeyConfig>,
    pub max_body_bytes: usize,
    /// Requests per minute allowed per principal; 0 disables rate limiting.
    pub rate_limit_per_minute: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 3002)),
            admin_bind: SocketAddr::from(([127, 0, 0, 1], 3003)),
            public_base_url: "http://127.0.0.1:3002".into(),
            trusted_proxies: Vec::new(),
            artifact_origin: String::new(),
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            api_keys: Vec::new(),
            max_body_bytes: 10 * 1024 * 1024,
            rate_limit_per_minute: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TimeoutsMs {
    pub queue: u64,
    pub connect: u64,
    pub response_headers: u64,
    pub body_idle: u64,
    pub page_deadline: u64,
    pub job_deadline: u64,
    pub shutdown_grace: u64,
}

impl Default for TimeoutsMs {
    fn default() -> Self {
        Self {
            queue: 60_000,
            connect: 10_000,
            response_headers: 20_000,
            body_idle: 15_000,
            page_deadline: 60_000,
            job_deadline: 3_600_000,
            shutdown_grace: 30_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct FetchConfig {
    pub user_agent: String,
    pub max_redirects: usize,
    pub max_response_bytes: u64,
    pub respect_robots_default: bool,
    pub per_host_concurrency: usize,
    pub allowed_ports: Vec<u16>,
    pub use_env_proxy: bool,
    pub timeouts_ms: TimeoutsMs,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            user_agent: format!(
                "ferrocrawl/{} (+https://github.com/hughdbrown/ferrocrawl)",
                env!("CARGO_PKG_VERSION")
            ),
            max_redirects: 10,
            max_response_bytes: 50 * 1024 * 1024,
            respect_robots_default: true,
            per_host_concurrency: 2,
            allowed_ports: vec![80, 443, 8080, 8443],
            use_env_proxy: false,
            timeouts_ms: TimeoutsMs::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub basic: Vec<String>,
    pub enhanced: Vec<String>,
    pub by_country: BTreeMap<String, Vec<String>>,
}

/// Security profile (`PROMPT.md` §1.6).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SecurityProfile {
    /// Single trusted user on one machine; loopback bind only. Parity behaviors allowed.
    #[default]
    Local,
    /// Network-exposed; each weakening behavior must be enabled explicitly.
    Shared,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    pub profile: SecurityProfile,
    /// `None` = profile default (`local`: allowed, `shared`: forbidden).
    pub allow_ignore_robots: Option<bool>,
    pub allow_skip_tls_verification: Option<bool>,
    pub allow_code_execution: Option<bool>,
    pub block_private_networks: bool,
    pub target_allowlist_cidrs: Vec<String>,
    pub sandbox: String,
    pub egress_proxy_bind: SocketAddr,
    /// Container image holding the `fc-egress` gateway (built by `just images`).
    pub egress_image: String,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            profile: SecurityProfile::Local,
            allow_ignore_robots: None,
            allow_skip_tls_verification: None,
            allow_code_execution: None,
            block_private_networks: true,
            target_allowlist_cidrs: Vec::new(),
            sandbox: "auto".into(),
            egress_proxy_bind: SocketAddr::from(([127, 0, 0, 1], 3128)),
            egress_image: "ferrocrawl-egress:latest".into(),
        }
    }
}

impl SecurityConfig {
    fn resolve(&self, explicit: Option<bool>) -> bool {
        explicit.unwrap_or(matches!(self.profile, SecurityProfile::Local))
    }

    /// Whether a request may set `ignoreRobotsTxt: true`.
    #[must_use]
    pub fn ignore_robots_allowed(&self) -> bool {
        self.resolve(self.allow_ignore_robots)
    }

    /// Whether a request may set `skipTlsVerification: true`.
    #[must_use]
    pub fn skip_tls_allowed(&self) -> bool {
        self.resolve(self.allow_skip_tls_verification)
    }

    /// Whether interact code execution is allowed (a sandbox is still required).
    #[must_use]
    pub fn code_execution_allowed(&self) -> bool {
        self.resolve(self.allow_code_execution)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    pub max_active_jobs: usize,
    pub max_active_jobs_per_principal: usize,
    pub max_queued_jobs: usize,
    pub max_browser_pages: usize,
    pub max_parser_processes: usize,
    pub max_llm_concurrency: usize,
    pub max_frontier_urls: usize,
    pub max_job_bytes: u64,
    pub max_disk_bytes: u64,
    pub max_pdf_pages: u32,
    pub max_screenshot_pixels: u64,
    pub max_crawl_limit: usize,
    pub max_batch_urls: usize,
    pub max_sitemap_depth: usize,
    pub max_sitemap_urls: usize,
    /// Pages one `/v2/extract` job may read.
    pub max_extract_urls: usize,
    /// Largest file accepted by `/v2/parse`.
    pub max_upload_bytes: u64,
    /// `/v2/parse` uploads being received at once.
    pub max_concurrent_uploads: usize,
    /// Bytes inflated out of one Office/OpenDocument/EPUB container.
    pub max_document_expanded_bytes: u64,
    /// Address space one parser process may use: in total on Linux, and beyond what it had mapped
    /// before the document on macOS.
    pub max_parser_memory_bytes: u64,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_active_jobs: 32,
            max_active_jobs_per_principal: 8,
            max_queued_jobs: 1000,
            max_browser_pages: 8,
            max_parser_processes: 4,
            max_llm_concurrency: 2,
            max_frontier_urls: 100_000,
            max_job_bytes: 2 * 1024 * 1024 * 1024,
            max_disk_bytes: 20 * 1024 * 1024 * 1024,
            max_pdf_pages: 2000,
            max_screenshot_pixels: 50_000_000,
            max_crawl_limit: 10_000,
            max_batch_urls: 1000,
            max_sitemap_depth: 4,
            max_sitemap_urls: 100_000,
            max_extract_urls: 50,
            max_upload_bytes: 50 * 1024 * 1024,
            max_concurrent_uploads: 8,
            max_document_expanded_bytes: 256 * 1024 * 1024,
            max_parser_memory_bytes: 4 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    pub executable: String,
    pub pool_size: usize,
    pub profiles_dir: String,
    /// Container image holding headless Chromium (built by `just images`).
    pub image: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            executable: String::new(),
            pool_size: 4,
            profiles_dir: "./data/profiles".into(),
            image: "ferrocrawl-browser:latest".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct InteractConfig {
    /// Seconds a browser scrape's context stays warm for interact continuation (§2.7).
    pub resume_ttl_secs: u64,
    /// Warm contexts kept at once, and per principal. 0 disables warm continuation.
    pub max_warm_contexts: usize,
    pub max_warm_per_principal: usize,
    /// Active sessions allowed at once, and per principal.
    pub max_sessions: usize,
    pub max_sessions_per_principal: usize,
    /// Total and inactivity lifetime of a scrape-bound session. Standalone sessions choose
    /// their own; `activity_ttl_secs` is their default too.
    pub session_ttl_secs: u64,
    pub activity_ttl_secs: u64,
    /// Open pages allowed per session.
    pub max_pages_per_session: usize,
    /// Container image for code execution (built by `just images-sandbox`).
    pub sandbox_image: String,
    /// Limits of one code sandbox.
    pub sandbox_memory: String,
    pub sandbox_cpus: f64,
    pub sandbox_pids: u32,
    /// Bytes kept of a snippet's stdout, stderr and result, each.
    pub max_output_bytes: usize,
    /// Model calls and tokens one prompt may use.
    pub prompt_max_steps: usize,
    pub prompt_max_tokens: u64,
}

impl Default for InteractConfig {
    fn default() -> Self {
        Self {
            resume_ttl_secs: 600,
            max_warm_contexts: 4,
            max_warm_per_principal: 2,
            max_sessions: 6,
            max_sessions_per_principal: 4,
            session_ttl_secs: 600,
            activity_ttl_secs: 300,
            max_pages_per_session: 10,
            sandbox_image: "ferrocrawl-sandbox:latest".into(),
            sandbox_memory: "512m".into(),
            sandbox_cpus: 1.0,
            sandbox_pids: 256,
            max_output_bytes: 1024 * 1024,
            prompt_max_steps: 20,
            prompt_max_tokens: 200_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AdblockConfig {
    pub lists: Vec<String>,
    pub refresh_hours: u64,
}

impl Default for AdblockConfig {
    fn default() -> Self {
        Self {
            lists: vec![
                "easylist".into(),
                "easyprivacy".into(),
                "cookie-banners".into(),
            ],
            refresh_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SearchConfig {
    /// Primary provider: `searxng`, `duckduckgo` or `none`.
    pub provider: String,
    pub searxng_url: String,
    /// Provider used when the primary fails or finds nothing: `duckduckgo` or `none`. Off by
    /// default, because it sends queries to a third party.
    pub fallback: String,
    /// The DuckDuckGo HTML endpoint.
    pub duckduckgo_url: String,
    /// Deadline of one provider request.
    pub provider_timeout_ms: u64,
    /// Result pages read from a provider per query.
    pub max_pages: usize,
    /// Concurrent page scrapes per search with `scrapeOptions`.
    pub scrape_concurrency: usize,
    /// Add search-engine results to `/v2/map`. Off by default, because it sends the mapped host
    /// to the search provider.
    pub map_supplement: bool,
    pub map_supplement_timeout_ms: u64,
    /// Operator's statement that the primary provider (and what it queries) retains nothing,
    /// which allows `enterprise: ["zdr"]`.
    pub zdr_safe: bool,
    /// Operator's statement that the primary provider's queries carry nothing that identifies
    /// the user, which allows `enterprise: ["anon"]`.
    pub anon_safe: bool,
    pub feedback_retention_days: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            provider: "searxng".into(),
            searxng_url: "http://localhost:8888".into(),
            fallback: "none".into(),
            duckduckgo_url: "https://html.duckduckgo.com/html/".into(),
            provider_timeout_ms: 15_000,
            max_pages: 5,
            scrape_concurrency: 4,
            map_supplement: false,
            map_supplement_timeout_ms: 5_000,
            zdr_safe: false,
            anon_safe: false,
            feedback_retention_days: 90,
        }
    }
}

impl SearchConfig {
    fn validate(&self) -> Vec<ConfigError> {
        let mut errors = Vec::new();
        if !matches!(self.provider.as_str(), "searxng" | "duckduckgo" | "none") {
            errors.push(ConfigError::new(
                "search.provider",
                "must be `searxng`, `duckduckgo` or `none`",
            ));
        }
        if !matches!(self.fallback.as_str(), "duckduckgo" | "none") {
            errors.push(ConfigError::new(
                "search.fallback",
                "must be `duckduckgo` or `none`",
            ));
        }
        for (key, url) in [
            ("search.searxng_url", &self.searxng_url),
            ("search.duckduckgo_url", &self.duckduckgo_url),
        ] {
            if !url.starts_with("http://") && !url.starts_with("https://") {
                errors.push(ConfigError::new(key, "must be an http(s) URL"));
            }
        }
        if !(1..=20).contains(&self.max_pages) {
            errors.push(ConfigError::new(
                "search.max_pages",
                "must be between 1 and 20",
            ));
        }
        if !(1..=64).contains(&self.scrape_concurrency) {
            errors.push(ConfigError::new(
                "search.scrape_concurrency",
                "must be between 1 and 64",
            ));
        }
        for (key, value) in [
            ("search.provider_timeout_ms", self.provider_timeout_ms),
            (
                "search.map_supplement_timeout_ms",
                self.map_supplement_timeout_ms,
            ),
            (
                "search.feedback_retention_days",
                self.feedback_retention_days,
            ),
        ] {
            if value == 0 {
                errors.push(ConfigError::new(key, "must be greater than zero"));
            }
        }
        errors
    }
}

/// An LLM endpoint override. `base_url` inherits from `[llm]` when empty; `zdr_safe` is never
/// inherited (§5: ZDR approval is per effective endpoint).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelRef {
    pub base_url: String,
    pub model: String,
    pub zdr_safe: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub zdr_safe: bool,
    pub max_repair_attempts: u32,
    pub max_context_tokens: usize,
    /// Output token cap per model call.
    pub max_output_tokens: u32,
    /// Most content chunks one scrape format may send to the model.
    pub max_chunks: usize,
    /// Most content chunks one `/v2/extract` job may send to the model.
    pub max_extract_chunks: usize,
    /// Chunk calls one operation issues at once (`budgets.max_llm_concurrency` still caps the
    /// whole process).
    pub chunk_concurrency: usize,
    /// Seconds one model call may take.
    pub request_timeout_secs: u64,
    /// Seconds of total inference time one scrape (or params preview) may use.
    pub deadline_secs: u64,
    pub agent_models: BTreeMap<String, ModelRef>,
    pub embeddings: ModelRef,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://localhost:11434/v1".into(),
            model: String::new(),
            api_key: String::new(),
            zdr_safe: false,
            max_repair_attempts: 1,
            max_context_tokens: 16_000,
            max_output_tokens: 4096,
            max_chunks: 32,
            max_extract_chunks: 128,
            chunk_concurrency: 4,
            request_timeout_secs: 300,
            deadline_secs: 300,
            agent_models: BTreeMap::new(),
            embeddings: ModelRef::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    /// `yt-dlp` command inside the media image.
    pub yt_dlp: String,
    /// `ffmpeg` command inside the media image.
    pub ffmpeg: String,
    /// Container image holding both (built by `just images`).
    pub image: String,
    /// Hosts (and their subdomains) media may come from: pages and the CDNs behind them.
    pub allowed_hosts: Vec<String>,
    /// Largest media file downloaded or produced.
    pub max_bytes: u64,
    /// Longest one extraction may run, whatever the request's `timeout`.
    pub max_duration_secs: u64,
    /// Extractions running at once.
    pub max_concurrent: usize,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            yt_dlp: "yt-dlp".into(),
            ffmpeg: "ffmpeg".into(),
            image: "ferrocrawl-media:latest".into(),
            allowed_hosts: [
                "youtube.com",
                "youtu.be",
                "youtube-nocookie.com",
                "googlevideo.com",
                "vimeo.com",
                "vimeocdn.com",
                "dailymotion.com",
                "dmcdn.net",
                "soundcloud.com",
                "sndcdn.com",
            ]
            .map(String::from)
            .to_vec(),
            max_bytes: 512 * 1024 * 1024,
            max_duration_secs: 300,
            max_concurrent: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct OcrConfig {
    pub engine: String,
    /// Directory holding the `ocrs` models (`text-detection.onnx`, `text-recognition.onnx`).
    /// Nothing is ever downloaded automatically.
    pub model_dir: String,
    /// `tesseract` binary (`engine = "tesseract"`).
    pub tesseract: String,
    /// Tesseract language codes, `+`-joined.
    pub languages: String,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            // §5 pins `ocrs` (pure Rust) as the default; `tesseract` is the optional feature.
            engine: "ocrs".into(),
            model_dir: "./data/ocr-models".into(),
            tesseract: "tesseract".into(),
            languages: "eng".into(),
        }
    }
}

pub use crate::config_indexes::{IndexesConfig, ToolsConfig};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MailConfig {
    pub smtp_url: String,
    pub from: String,
}

/// The MCP server (`ferrocrawl mcp`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Put before every tool name, so the tools can coexist with another Firecrawl MCP server.
    pub tool_prefix: String,
    /// Leave tools out of `tools/list` when this build does not serve their endpoint.
    pub hide_unavailable: bool,
    /// Address of the streamable HTTP transport (`--transport http`).
    pub bind: SocketAddr,
    /// Names clients may address it by besides its own address (a reverse proxy's host name).
    pub allowed_hosts: Vec<String>,
    /// Browser origins that may call it. Requests without an `Origin` are not from a browser.
    pub allowed_origins: Vec<String>,
    /// Larger messages are refused.
    pub max_message_bytes: usize,
    /// Tool calls that run at once; more wait.
    pub max_concurrent_calls: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            tool_prefix: String::new(),
            hide_unavailable: true,
            bind: SocketAddr::from(([127, 0, 0, 1], 3004)),
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            max_message_bytes: 4 * 1024 * 1024,
            max_concurrent_calls: 16,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub database_url: String,
    pub blob_dir: String,
    pub job_retention_hours: u64,
    /// Retention of principal-scoped past URLs used by map.
    pub past_url_retention_hours: u64,
    /// Retention of artifacts (screenshots, PDFs, media): storage class 4.
    pub artifact_retention_hours: u64,
    pub signed_url_ttl_secs: u64,
    /// ZDR async results (class-2 ciphertext) lifetime, §2.15.4.
    pub zdr_result_ttl_secs: u64,
    /// ZDR agent results: the contract's 24-hour retrieval window, §2.15.4.
    pub zdr_agent_result_ttl_secs: u64,
    pub cache_ttl_default_ms: u64,
    /// Source-cache rows retained per principal (storage class 1).
    pub cache_max_entries: usize,
    /// Change-tracking snapshots retained per principal (storage class 3).
    pub change_history_max_entries: usize,
    /// Seconds a worker holds a job lease before a crashed worker's job is reclaimable.
    pub job_lease_secs: u64,
    /// Lease attempts a job gets before an exhausted, lapsed lease is marked timed out.
    pub job_max_attempts: u32,
    /// Secret that signs webhook deliveries. Empty = unsigned.
    pub webhook_secret: String,
    /// HMAC secret for signed URLs and cache fingerprints. Empty = generated at startup.
    pub signing_secret: String,
    /// Allow cache sharing across principals for credential-free requests.
    pub shared_cache: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            database_url: "sqlite://./data/ferrocrawl.db".into(),
            blob_dir: "./data/blobs".into(),
            job_retention_hours: 24,
            past_url_retention_hours: 168,
            artifact_retention_hours: 24,
            signed_url_ttl_secs: 3600,
            zdr_result_ttl_secs: 600,
            zdr_agent_result_ttl_secs: 86_400,
            cache_ttl_default_ms: 2 * 24 * 3600 * 1000,
            cache_max_entries: 1024,
            change_history_max_entries: 256,
            job_lease_secs: 300,
            job_max_attempts: 3,
            webhook_secret: String::new(),
            signing_secret: String::new(),
            shared_cache: false,
        }
    }
}

/// How much the server logs. `FERROCRAWL_LOG` overrides it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    #[default]
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    /// The level's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// Server log level, and rotation of the background service's log file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    pub level: LogLevel,
    /// The log file is rotated at this size.
    pub max_bytes: u64,
    /// Rotated files kept.
    pub max_files: u32,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: LogLevel::Warn,
            max_bytes: 10 * 1024 * 1024,
            max_files: 5,
        }
    }
}

/// A configuration problem, naming the offending key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid config `{key}`: {reason}")]
pub struct ConfigError {
    pub key: String,
    pub reason: String,
}

impl ConfigError {
    fn new(key: &str, reason: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            reason: reason.into(),
        }
    }
}

impl InteractConfig {
    fn validate(&self) -> Vec<ConfigError> {
        // For the container runtimes, zero means "no limit".
        let memory = self.sandbox_memory.trim_end_matches(['b', 'k', 'm', 'g']);
        let memory_ok = memory.parse::<u64>().is_ok_and(|n| n > 0)
            && self.sandbox_memory.len() <= memory.len() + 1;
        let cpus_ok = self.sandbox_cpus.is_finite() && self.sandbox_cpus > 0.0;
        [
            ("max_sessions", self.max_sessions > 0),
            (
                "max_sessions_per_principal",
                self.max_sessions_per_principal > 0,
            ),
            ("session_ttl_secs", self.session_ttl_secs > 0),
            ("activity_ttl_secs", self.activity_ttl_secs > 0),
            ("max_pages_per_session", self.max_pages_per_session > 0),
            ("sandbox_memory", memory_ok),
            ("sandbox_cpus", cpus_ok),
            ("sandbox_pids", self.sandbox_pids > 0),
            ("max_output_bytes", self.max_output_bytes > 0),
            ("prompt_max_steps", self.prompt_max_steps > 0),
            ("prompt_max_tokens", self.prompt_max_tokens > 0),
        ]
        .into_iter()
        .filter(|(_, ok)| !ok)
        .map(|(key, _)| {
            ConfigError::new(
                &format!("interact.{key}"),
                "must be greater than zero (`sandbox_memory`: a size like `512m`)",
            )
        })
        .collect()
    }
}

impl Config {
    /// Validate cross-field invariants. Returns every problem found, not just the first.
    pub fn validate(&self) -> Result<(), Vec<ConfigError>> {
        let mut errors = Vec::new();
        let loopback = self.server.bind.ip().is_loopback();
        match self.security.profile {
            SecurityProfile::Local if !loopback => errors.push(ConfigError::new(
                "security.profile",
                "`local` requires a loopback `server.bind`; use `shared` to expose on a network",
            )),
            SecurityProfile::Shared if self.server.api_keys.is_empty() => {
                errors.push(ConfigError::new(
                    "server.api_keys",
                    "the `shared` profile requires at least one API key",
                ));
            }
            _ => {}
        }
        if self.security.profile == SecurityProfile::Local && !self.mcp.bind.ip().is_loopback() {
            errors.push(ConfigError::new(
                "mcp.bind",
                "`local` requires a loopback address; use `security.profile = \"shared\"` with API keys",
            ));
        }
        for (key, hosts) in [
            ("server.allowed_hosts", &self.server.allowed_hosts),
            ("mcp.allowed_hosts", &self.mcp.allowed_hosts),
        ] {
            if hosts
                .iter()
                .any(|h| h.is_empty() || h.contains(['/', '*', ' ']))
            {
                errors.push(ConfigError::new(
                    key,
                    "must be host names, without a scheme, a path or a wildcard",
                ));
            }
        }
        for (key, origins) in [
            ("server.allowed_origins", &self.server.allowed_origins),
            ("mcp.allowed_origins", &self.mcp.allowed_origins),
        ] {
            let scheme = |o: &String| {
                o.split_once("://")
                    .is_some_and(|(s, h)| !s.is_empty() && !h.is_empty())
            };
            if !origins.iter().all(scheme) {
                errors.push(ConfigError::new(
                    key,
                    "must be origins with a scheme, such as `https://app.example`",
                ));
            }
        }
        let prefix = &self.mcp.tool_prefix;
        if prefix.len() > 24
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            errors.push(ConfigError::new(
                "mcp.tool_prefix",
                "must be at most 24 letters, digits, `_` or `-`",
            ));
        }
        if self.mcp.max_message_bytes < 1024 || self.mcp.max_concurrent_calls == 0 {
            errors.push(ConfigError::new(
                "mcp",
                "max_message_bytes must be at least 1024 and max_concurrent_calls at least 1",
            ));
        }
        for (i, key) in self.server.api_keys.iter().enumerate() {
            let valid_hex = key.key_sha256.len() == 64
                && key
                    .key_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !valid_hex {
                errors.push(ConfigError::new(
                    &format!("server.api_keys[{i}].key_sha256"),
                    "must be 64 lowercase hex characters",
                ));
            }
            if key.principal.trim().is_empty() {
                errors.push(ConfigError::new(
                    &format!("server.api_keys[{i}].principal"),
                    "must not be empty",
                ));
            }
        }
        for (key, message) in self
            .indexes
            .problems()
            .into_iter()
            .chain(self.tools.problems())
        {
            errors.push(ConfigError::new(&key, &message));
        }
        if self.llm.enabled && self.llm.model.trim().is_empty() {
            errors.push(ConfigError::new(
                "llm.model",
                "must be set when `llm.enabled = true`",
            ));
        }
        errors.extend(self.search.validate());
        let l = &self.llm;
        for (key, zero) in [
            ("llm.max_context_tokens", l.max_context_tokens == 0),
            ("llm.max_output_tokens", l.max_output_tokens == 0),
            ("llm.max_chunks", l.max_chunks == 0),
            ("llm.max_extract_chunks", l.max_extract_chunks == 0),
            ("llm.chunk_concurrency", l.chunk_concurrency == 0),
            ("llm.request_timeout_secs", l.request_timeout_secs == 0),
            ("llm.deadline_secs", l.deadline_secs == 0),
            (
                "budgets.max_extract_urls",
                self.budgets.max_extract_urls == 0,
            ),
        ] {
            if zero {
                errors.push(ConfigError::new(key, "must be greater than zero"));
            }
        }
        errors.extend(self.interact.validate());
        if !self.server.public_base_url.starts_with("http://")
            && !self.server.public_base_url.starts_with("https://")
        {
            errors.push(ConfigError::new(
                "server.public_base_url",
                "must be an http(s) URL",
            ));
        }
        if self.fetch.allowed_ports.is_empty() {
            errors.push(ConfigError::new("fetch.allowed_ports", "must not be empty"));
        }
        for (key, value) in [
            ("storage.cache_max_entries", self.storage.cache_max_entries),
            (
                "storage.change_history_max_entries",
                self.storage.change_history_max_entries,
            ),
        ] {
            if value == 0 {
                errors.push(ConfigError::new(key, "must be greater than zero"));
            }
        }
        if !matches!(self.ocr.engine.as_str(), "ocrs" | "tesseract") {
            errors.push(ConfigError::new(
                "ocr.engine",
                "must be `ocrs` or `tesseract`",
            ));
        }
        for (key, zero) in [
            (
                "budgets.max_parser_processes",
                self.budgets.max_parser_processes == 0,
            ),
            (
                "budgets.max_concurrent_uploads",
                self.budgets.max_concurrent_uploads == 0,
            ),
            (
                "budgets.max_upload_bytes",
                self.budgets.max_upload_bytes == 0,
            ),
            ("media.max_concurrent", self.media.max_concurrent == 0),
            ("media.max_bytes", self.media.max_bytes == 0),
            ("media.max_duration_secs", self.media.max_duration_secs == 0),
        ] {
            if zero {
                errors.push(ConfigError::new(key, "must be greater than zero"));
            }
        }
        if self.storage.job_lease_secs == 0 {
            errors.push(ConfigError::new(
                "storage.job_lease_secs",
                "must be greater than zero",
            ));
        }
        if self.storage.job_max_attempts == 0 {
            errors.push(ConfigError::new(
                "storage.job_max_attempts",
                "must be at least one",
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_valid_local() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg, Config::default());
        assert!(cfg.validate().is_ok());
        assert!(cfg.security.ignore_robots_allowed());
        assert!(!cfg.llm.enabled);
        assert!(cfg.llm.model.is_empty());
        assert!(!cfg.llm.zdr_safe, "zdr_safe must never default to true");
        assert_eq!(cfg.interact.resume_ttl_secs, 600);
        assert_eq!(cfg.storage.zdr_agent_result_ttl_secs, 86_400);
    }

    #[test]
    fn interact_limits_can_not_be_lifted() {
        for bad in [
            "sandbox_memory = \"0\"",
            "sandbox_memory = \"0m\"",
            "sandbox_memory = \"512mm\"",
            "sandbox_memory = \"\"",
            "sandbox_cpus = 0.0",
            "sandbox_cpus = nan",
            "sandbox_pids = 0",
            "max_output_bytes = 0",
            "max_sessions = 0",
            "prompt_max_steps = 0",
        ] {
            let cfg: Config = toml::from_str(&format!("[interact]\n{bad}\n")).unwrap();
            let errors = cfg.validate().unwrap_err();
            let key = bad.split(' ').next().unwrap();
            assert_eq!(errors.len(), 1, "{bad}");
            assert_eq!(errors[0].key, format!("interact.{key}"));
        }
        let cfg: Config = toml::from_str(
            "[interact]\nsandbox_memory = \"1g\"\nsandbox_cpus = 0.5\nmax_warm_contexts = 0\n",
        )
        .unwrap();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn local_profile_rejects_public_bind() {
        let cfg: Config = toml::from_str("[server]\nbind = \"0.0.0.0:3002\"\n").unwrap();
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.key == "security.profile"));
    }

    #[test]
    fn shared_profile_defaults_forbid_weakening_options() {
        let cfg: Config = toml::from_str(
            "[server]\nbind = \"0.0.0.0:3002\"\n[[server.api_keys]]\nprincipal = \"alice\"\n\
             key_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n\
             [security]\nprofile = \"shared\"\nallow_ignore_robots = true\n",
        )
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert!(cfg.security.ignore_robots_allowed());
        assert!(!cfg.security.skip_tls_allowed());
        assert!(!cfg.security.code_execution_allowed());
    }

    #[test]
    fn shared_profile_requires_keys_and_llm_requires_model() {
        let cfg: Config = toml::from_str(
            "[server]\nbind = \"0.0.0.0:3002\"\n[security]\nprofile = \"shared\"\n[llm]\nenabled = true\n",
        )
        .unwrap();
        let keys: Vec<_> = cfg
            .validate()
            .unwrap_err()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert!(keys.contains(&"server.api_keys".to_string()));
        assert!(keys.contains(&"llm.model".to_string()));
    }

    #[test]
    fn api_key_record_missing_a_field_is_an_error_not_no_auth() {
        let missing_hash = "[[server.api_keys]]\nprincipal = \"alice\"\n";
        assert!(toml::from_str::<Config>(missing_hash).is_err());
        let missing_principal = "[[server.api_keys]]\nkey_sha256 = \"00\"\n";
        assert!(toml::from_str::<Config>(missing_principal).is_err());
    }

    #[test]
    fn api_key_records_with_malformed_hash_or_blank_principal_are_errors() {
        // Uppercase hex is rejected even at the right length; whitespace is not a principal.
        let cfg: Config = toml::from_str(
            "[[server.api_keys]]\nprincipal = \"   \"\n\
             key_sha256 = \"A1B2C3D4E5F6A7B8C9D0E1F2A3B4C5D6E7F8A9B0C1D2E3F4A5B6C7D8E9F0A1B2\"\n\
             [[server.api_keys]]\nprincipal = \"alice\"\nkey_sha256 = \"abc123\"\n",
        )
        .unwrap();
        let keys: Vec<_> = cfg
            .validate()
            .unwrap_err()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert!(keys.contains(&"server.api_keys[0].key_sha256".to_string()));
        assert!(keys.contains(&"server.api_keys[0].principal".to_string()));
        assert!(keys.contains(&"server.api_keys[1].key_sha256".to_string()));
        assert!(!keys.contains(&"server.api_keys[1].principal".to_string()));
    }

    #[test]
    fn agent_model_overrides_do_not_inherit_zdr_approval() {
        let cfg: Config = toml::from_str(
            "[llm]\nzdr_safe = true\nmodel = \"m\"\n[llm.agent_models.spark-2]\nmodel = \"big\"\n",
        )
        .unwrap();
        assert!(cfg.llm.zdr_safe);
        assert!(!cfg.llm.agent_models["spark-2"].zdr_safe);
    }

    #[test]
    fn log_settings_parse_and_bad_levels_are_rejected() {
        let cfg: Config = toml::from_str("[log]\nlevel = \"debug\"\nmax_files = 2\n").unwrap();
        assert_eq!(cfg.log.level.as_str(), "debug");
        assert_eq!(
            (cfg.log.max_bytes, cfg.log.max_files),
            (10 * 1024 * 1024, 2)
        );
        assert_eq!(Config::default().log.level, LogLevel::Warn);
        assert!(toml::from_str::<Config>("[log]\nlevel = \"loud\"\n").is_err());
    }

    #[test]
    fn llm_budgets_must_be_positive() {
        let cfg: Config = toml::from_str(
            "[llm]\nmax_chunks = 0\ndeadline_secs = 0\n[budgets]\nmax_extract_urls = 0\n",
        )
        .unwrap();
        let keys: Vec<_> = cfg
            .validate()
            .unwrap_err()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(
            keys,
            [
                "llm.max_chunks",
                "llm.deadline_secs",
                "budgets.max_extract_urls"
            ]
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("[server]\nbindd = \"x\"\n").is_err());
    }

    #[test]
    fn mcp_settings_are_checked() {
        for (toml, key) in [
            ("bind = \"0.0.0.0:3004\"", "mcp.bind"),
            ("tool_prefix = \"a b\"", "mcp.tool_prefix"),
            (
                "tool_prefix = \"abcdefghijklmnopqrstuvwxyz\"",
                "mcp.tool_prefix",
            ),
            ("max_message_bytes = 10", "mcp"),
            ("max_concurrent_calls = 0", "mcp"),
            ("allowed_hosts = [\"http://x\"]", "mcp.allowed_hosts"),
            ("allowed_origins = [\"x.test\"]", "mcp.allowed_origins"),
        ] {
            let cfg: Config = toml::from_str(&format!("[mcp]\n{toml}\n")).unwrap();
            assert_eq!(cfg.validate().unwrap_err()[0].key, key, "{toml}");
        }
        let cfg: Config = toml::from_str("[mcp]\ntool_prefix = \"local_\"\n").unwrap();
        assert!(cfg.validate().is_ok() && cfg.mcp.hide_unavailable);
        assert!(toml::from_str::<Config>("[mcp]\nbnd = 1\n").is_err());
    }

    #[test]
    fn document_and_media_settings_are_checked() {
        for (text, key) in [
            ("[ocr]\nengine = \"cloud\"\n", "ocr.engine"),
            (
                "[budgets]\nmax_parser_processes = 0\n",
                "budgets.max_parser_processes",
            ),
            (
                "[budgets]\nmax_concurrent_uploads = 0\n",
                "budgets.max_concurrent_uploads",
            ),
            (
                "[budgets]\nmax_upload_bytes = 0\n",
                "budgets.max_upload_bytes",
            ),
            ("[media]\nmax_concurrent = 0\n", "media.max_concurrent"),
            ("[media]\nmax_bytes = 0\n", "media.max_bytes"),
            (
                "[media]\nmax_duration_secs = 0\n",
                "media.max_duration_secs",
            ),
        ] {
            let cfg: Config = toml::from_str(text).unwrap();
            let keys: Vec<_> = cfg
                .validate()
                .unwrap_err()
                .into_iter()
                .map(|e| e.key)
                .collect();
            assert_eq!(keys, [key]);
        }
        assert_eq!(Config::default().ocr.engine, "ocrs");
    }

    #[test]
    fn storage_bounds_must_be_positive() {
        let cfg: Config = toml::from_str("[storage]\ncache_max_entries = 0\n").unwrap();
        let keys: Vec<_> = cfg
            .validate()
            .unwrap_err()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(keys, ["storage.cache_max_entries"]);
        let cfg: Config = toml::from_str("[storage]\nchange_history_max_entries = 0\n").unwrap();
        assert_eq!(
            cfg.validate().unwrap_err()[0].key,
            "storage.change_history_max_entries"
        );
        let cfg: Config = toml::from_str("[storage]\njob_lease_secs = 0\n").unwrap();
        assert_eq!(cfg.validate().unwrap_err()[0].key, "storage.job_lease_secs");
        let cfg: Config = toml::from_str("[storage]\njob_max_attempts = 0\n").unwrap();
        assert_eq!(
            cfg.validate().unwrap_err()[0].key,
            "storage.job_max_attempts"
        );
    }

    #[test]
    fn search_settings_are_validated() {
        let mut cfg = Config::default();
        cfg.validate().unwrap();
        // Nothing is sent to a third party unless the operator asks for it.
        assert_eq!(cfg.search.fallback, "none");
        assert!(!cfg.search.map_supplement);
        cfg.search.provider = "google".into();
        cfg.search.fallback = "searxng".into();
        cfg.search.searxng_url = "localhost:8888".into();
        cfg.search.max_pages = 0;
        cfg.search.scrape_concurrency = 0;
        cfg.search.provider_timeout_ms = 0;
        assert_eq!(cfg.validate().unwrap_err().len(), 6);
    }
}
