//! What a scrape leaves behind for interact (`PROMPT.md` §2.7).

use fc_core::{JobId, PrincipalId};

use crate::page::{Page, PageSpec};

/// The state a scrape can be continued from.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeTrace {
    pub scrape_id: JobId,
    pub principal: PrincipalId,
    /// The scraped page's final URL.
    pub url: String,
    /// The scrape's headers, location, profile, device and ad-blocking choices.
    pub spec: PageSpec,
    /// `Set-Cookie` values of an HTTP-engine response.
    pub set_cookies: Vec<String>,
}

/// Receives finished scrapes. Never called for zero-data-retention scrapes.
#[async_trait::async_trait]
pub trait RetentionSink: Send + Sync + std::fmt::Debug {
    /// Take over a finished scrape. `page` is the still-open page of a browser scrape; the sink
    /// must close it when it does not keep it.
    async fn retain(&self, trace: ScrapeTrace, page: Option<Box<dyn Page>>);
}
