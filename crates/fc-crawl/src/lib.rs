//! Crawl and map logic for ferrocrawl: URL identity and scope rules (`PROMPT.md` §2.15.3).

pub mod identity;
pub mod scope;

pub use identity::{DedupPolicy, UrlIdentity};
pub use scope::{CrawlScope, Decision, SkipReason};
