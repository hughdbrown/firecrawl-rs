//! Domain types for crawl, map, batch scrape, search and extract requests.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::scrape::{Location, ScrapeOptions};

/// How sitemaps participate in discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SitemapMode {
    /// Use sitemaps and link discovery.
    #[default]
    Include,
    /// Ignore sitemaps.
    Skip,
    /// Use only sitemap URLs.
    Only,
}

/// Webhook delivery settings for async jobs.
#[derive(Debug, Clone, PartialEq)]
pub struct Webhook {
    pub url: Url,
    pub headers: BTreeMap<String, String>,
    pub metadata: BTreeMap<String, Value>,
    /// Event names to send; empty = all documented events.
    pub events: Vec<String>,
}

/// `POST /v2/crawl`.
#[derive(Debug, Clone, PartialEq)]
pub struct CrawlRequest {
    pub url: Url,
    pub prompt: Option<String>,
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
    pub max_discovery_depth: Option<u32>,
    pub sitemap: SitemapMode,
    pub ignore_query_parameters: bool,
    pub regex_on_full_url: bool,
    pub limit: usize,
    pub crawl_entire_domain: bool,
    pub allow_external_links: bool,
    pub allow_subdomains: bool,
    pub ignore_robots_txt: bool,
    pub robots_user_agent: Option<String>,
    pub delay: Option<Duration>,
    pub max_concurrency: Option<usize>,
    pub webhook: Option<Webhook>,
    pub scrape_options: ScrapeOptions,
    pub zero_data_retention: bool,
}

/// `POST /v2/map`.
#[derive(Debug, Clone, PartialEq)]
pub struct MapRequest {
    pub url: Url,
    pub search: Option<String>,
    pub sitemap: SitemapMode,
    pub include_subdomains: bool,
    pub ignore_query_parameters: bool,
    pub ignore_cache: bool,
    pub limit: usize,
    pub timeout: Option<Duration>,
    pub location: Option<Location>,
}

/// `POST /v2/batch/scrape`.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchScrapeRequest {
    pub urls: Vec<Url>,
    /// URLs that failed validation when `ignoreInvalidURLs` is true (reported back to callers).
    pub invalid_urls: Vec<String>,
    pub max_concurrency: Option<usize>,
    pub webhook: Option<Webhook>,
    pub options: ScrapeOptions,
}

/// Search result sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchSource {
    Web {
        tbs: Option<String>,
        location: Option<String>,
    },
    News,
    Images,
}

/// Retention requested with the search `enterprise` field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchRetention {
    #[default]
    Standard,
    /// `anon`: nothing is kept here; the provider may keep the query but not who asked.
    Anonymized,
    /// `zdr`: nothing is kept anywhere.
    Zero,
}

/// `POST /v2/search`.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub sources: Vec<SearchSource>,
    pub categories: Vec<String>,
    pub include_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub tbs: Option<String>,
    pub location: Option<String>,
    pub country: String,
    pub safe: Option<bool>,
    pub timeout: Duration,
    pub ignore_invalid_urls: bool,
    pub highlights: bool,
    /// `None` when no scraping was requested.
    pub scrape_options: Option<ScrapeOptions>,
    pub retention: SearchRetention,
    /// Tool discovery (`alexandria` source, `domainTools`); `sources` may then be empty.
    pub tools: Option<crate::tools::ToolsWanted>,
}

/// `POST /v2/extract`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractRequest {
    pub urls: Vec<String>,
    pub prompt: Option<String>,
    pub schema: Option<Value>,
    pub enable_web_search: bool,
    pub ignore_sitemap: bool,
    pub include_subdomains: bool,
    pub show_sources: bool,
    pub ignore_invalid_urls: bool,
    pub scrape_options: ScrapeOptions,
    pub webhook: Option<Webhook>,
}
