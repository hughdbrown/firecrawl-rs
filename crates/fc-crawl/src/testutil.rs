//! Shared test helpers.

use fc_core::jobs::{CrawlRequest, SitemapMode};
use fc_core::scrape::ScrapeOptions;
use url::Url;

/// A crawl request for `url` with the contract defaults.
pub(crate) fn request(url: &str) -> CrawlRequest {
    CrawlRequest {
        url: Url::parse(url).unwrap(),
        prompt: None,
        include_paths: vec![],
        exclude_paths: vec![],
        max_discovery_depth: None,
        sitemap: SitemapMode::Include,
        ignore_query_parameters: false,
        regex_on_full_url: false,
        limit: 10_000,
        crawl_entire_domain: false,
        allow_external_links: false,
        allow_subdomains: false,
        ignore_robots_txt: false,
        robots_user_agent: None,
        delay: None,
        max_concurrency: None,
        webhook: None,
        scrape_options: ScrapeOptions::default(),
        zero_data_retention: false,
    }
}
