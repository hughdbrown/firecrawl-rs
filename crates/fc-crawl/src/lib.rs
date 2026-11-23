//! Crawl and map logic for ferrocrawl: URL identity, scope rules, the frontier, sitemap
//! discovery and link discovery (`PROMPT.md` §2.3, §2.15.3).

pub mod discover;
pub mod frontier;
pub mod identity;
pub mod scope;
pub mod sitemap;

pub use frontier::{Frontier, FrontierEntry, InMemoryFrontier, NewEntry};
pub use identity::{DedupPolicy, UrlIdentity};
pub use scope::{CrawlScope, Decision, SkipReason};
pub use sitemap::SitemapFetcher;
