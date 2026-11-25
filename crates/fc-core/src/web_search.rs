//! The web-search seam used by features that look up pages on a caller's behalf (extract's
//! `enableWebSearch`). The search milestone provides the implementation.

use url::Url;

use crate::error::FcResult;

/// Finds pages for a query.
#[async_trait::async_trait]
pub trait WebSearch: Send + Sync + std::fmt::Debug {
    /// Up to `limit` result URLs for `query`, best first. Results are untrusted: the caller
    /// fetches them through its own egress policy.
    ///
    /// # Errors
    /// When the search provider can't be used.
    async fn search(&self, query: &str, limit: usize) -> FcResult<Vec<Url>>;
}
