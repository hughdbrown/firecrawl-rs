//! The developer and gov indexes as `/v2/search` categories.

use async_trait::async_trait;
use fc_core::index::{DeveloperIndex, DeveloperQuery, GovIndex, GovQuery};
use fc_core::search::{SearchHit, SpecializedIndex, SpecializedSearch};
use fc_core::{ErrorCode, FcError, FcResult, PrincipalId};
use tokio_util::sync::CancellationToken;

use crate::Indexes;

/// Both endpoints take at most this many results.
const MAX_RESULTS: usize = 100;

#[async_trait]
impl SpecializedSearch for Indexes {
    async fn search(
        &self,
        index: SpecializedIndex,
        query: &str,
        limit: usize,
        principal: &PrincipalId,
        zero_data_retention: bool,
        cancel: &CancellationToken,
    ) -> FcResult<Vec<SearchHit>> {
        if zero_data_retention {
            // Answers are kept in the upstream cache, and the query goes to public services
            // the operator did not vouch for.
            return Err(FcError::new(
                ErrorCode::Forbidden,
                format!(
                    "The {} category is not available with zero data retention",
                    index.as_str()
                ),
            ));
        }
        let k = limit.clamp(1, MAX_RESULTS);
        let work = async {
            let (hits, issues): (Vec<SearchHit>, _) = match index {
                SpecializedIndex::Developer => {
                    let found = self
                        .search_developer(principal, &DeveloperQuery::new(query, k))
                        .await?;
                    let hits = found.value.results.into_iter().map(|r| SearchHit {
                        title: r.title.unwrap_or_else(|| r.id.clone()),
                        snippet: r.passages.into_iter().next().unwrap_or_default().text,
                        url: r.url,
                        ..SearchHit::default()
                    });
                    (hits.collect(), found.issues)
                }
                SpecializedIndex::Gov => {
                    let q = GovQuery {
                        query: query.to_string(),
                        k,
                        ..GovQuery::default()
                    };
                    let found = self.search_gov(principal, &q).await?;
                    let hits = found.value.into_iter().map(|r| SearchHit {
                        url: r.url,
                        title: r.title,
                        snippet: r.description,
                        ..SearchHit::default()
                    });
                    (hits.collect(), found.issues)
                }
            };
            // Nothing found because a source is off or down is not "no results".
            if hits.is_empty() && !issues.is_empty() {
                let list: Vec<String> = issues
                    .iter()
                    .map(|i| format!("{} {}", i.source, i.reason))
                    .collect();
                return Err(FcError::unavailable(
                    &format!("The {} index", index.as_str()),
                    &list.join(", "),
                ));
            }
            Ok(hits)
        };
        tokio::select! {
            () = cancel.cancelled() => Err(FcError::new(
                ErrorCode::ServiceUnavailable,
                "The search was cancelled",
            )),
            hits = work => hits,
        }
    }
}
