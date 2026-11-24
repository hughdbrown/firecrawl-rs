//! Crawl and map logic for ferrocrawl: URL identity, scope rules, the frontier, sitemap
//! discovery, link discovery and map (`PROMPT.md` §2.3, §2.4, §2.15.3).
//!
//! The logic is a small, mostly pure API; [`runner`] drives it over the durable work items in
//! `fc-store`. Job claiming, heartbeats and HTTP routes live elsewhere.
//!
//! 1. [`plan::CrawlPlan::new`] compiles a `CrawlRequest` (scope, dedup policy, budgets,
//!    pacing, robots policy). It fails with a 400 for bad patterns and with
//!    `SECURITY_PROFILE_FORBIDDEN` for robots options the profile forbids.
//! 2. [`plan::seed`] puts the start URL and the in-scope sitemap URLs into a
//!    [`frontier::Frontier`].
//! 3. For each leased entry the runner checks [`plan::RobotsGate::check`], fetches the page
//!    through its scrape pipeline, and calls either [`step::plan_page`] +
//!    [`step::apply_page`], or [`step::classify_failure`] + [`step::apply_failure`].
//! 4. When a step reports [`step::StepOutcome::rebase`] (the start URL redirected), the
//!    runner persists that URL and continues with [`plan::CrawlPlan::rebased`].
//!
//! Map is [`map::Mapper::map`]; its pure core is [`map::assemble`].
//!
//! All target fetches made here (sitemaps, map's start page, robots.txt) go through
//! `fc_net::TargetFetcher` / `fc_net::RobotsCache`.

pub mod discover;
pub mod frontier;
pub mod identity;
pub mod map;
pub mod past_urls;
pub mod plan;
pub mod runner;
pub mod scope;
pub mod sitemap;
pub mod step;

#[cfg(test)]
pub(crate) mod testutil;

pub use frontier::{Frontier, FrontierEntry, InMemoryFrontier, NewEntry};
pub use identity::{DedupPolicy, UrlIdentity};
pub use map::{MapLink, MapSupplement, Mapper, PastUrlStore};
pub use plan::{CrawlPlan, RobotsGate};
pub use runner::{CrawlEngine, PageRequest, PageScraper, RunEnd, RunSettings, ScrapedPage};
pub use scope::{CrawlScope, Decision, SkipReason};
pub use sitemap::SitemapFetcher;
