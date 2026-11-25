//! Extract's `enableWebSearch`, answered by the search engine.

use fc_core::{FcResult, WebSearch};
use fc_search::{EngineQuery, SearchEngine};
use tokio_util::sync::CancellationToken;
use url::Url;

/// The longest query `/v2/search` accepts; an extraction prompt can be longer.
const MAX_QUERY_CHARS: usize = 500;

/// Web results of the configured search providers.
#[derive(Debug)]
pub(crate) struct EngineWebSearch(pub SearchEngine);

#[async_trait::async_trait]
impl WebSearch for EngineWebSearch {
    async fn search(&self, query: &str, limit: usize, private: bool) -> FcResult<Vec<Url>> {
        let text: String = query.chars().take(MAX_QUERY_CHARS).collect();
        let mut query = EngineQuery::web(text, limit);
        query.primary_only = private;
        // The caller stops a search by dropping it.
        let found = self.0.search(&query, &CancellationToken::new()).await?;
        Ok(found
            .hits
            .iter()
            .filter_map(|ranked| Url::parse(&ranked.hit.url).ok())
            .collect())
    }
}
