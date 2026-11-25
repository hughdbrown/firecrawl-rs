//! The web-search seam used by features that look up pages on a caller's behalf (extract's
//! `enableWebSearch`). `fc-server` implements it over the search engine.

use url::Url;

use crate::error::FcResult;

/// Finds pages for a query.
#[async_trait::async_trait]
pub trait WebSearch: Send + Sync + std::fmt::Debug {
    /// Up to `limit` result URLs for `query`, best first. Results are untrusted: the caller
    /// fetches them through its own egress policy. A `private` search (zero data retention) asks
    /// only the provider the operator vouched for.
    ///
    /// # Errors
    /// When the search provider can't be used.
    async fn search(&self, query: &str, limit: usize, private: bool) -> FcResult<Vec<Url>>;
}
