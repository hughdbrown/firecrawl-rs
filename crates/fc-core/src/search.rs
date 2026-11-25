//! Search seams: web-search providers and the specialized (developer / gov) indexes.
//!
//! `fc-search` implements [`SearchProvider`]; `fc-index` can implement [`SpecializedSearch`] and
//! hand it to the server's search service.

use time::{Date, OffsetDateTime};
use tokio_util::sync::CancellationToken;

use crate::{FcResult, PrincipalId};

/// What kind of results a provider is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vertical {
    Web,
    News,
    Images,
    /// Academic engines, as a supplement to the `research` category.
    Science,
}

impl Vertical {
    /// Lowercase name for messages.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::News => "news",
            Self::Images => "images",
            Self::Science => "science",
        }
    }
}

/// A predefined time range (`tbs=qdr:*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Past {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

/// Which publication times are wanted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TimeRange {
    #[default]
    Any,
    Past(Past),
    /// Inclusive dates (`tbs=cdr:1`); at least one bound is set.
    Between {
        from: Option<Date>,
        to: Option<Date>,
    },
}

/// One provider request. `text` already carries every operator (`site:`, `filetype:`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuery {
    pub text: String,
    pub vertical: Vertical,
    pub time: TimeRange,
    /// ISO 3166-1 alpha-2, uppercase.
    pub country: String,
    pub safe: bool,
    /// How many results are wanted; providers may return fewer or more.
    pub limit: usize,
}

/// One raw result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub published: Option<OffsetDateTime>,
    /// The date as the source words it ("6 days ago"), when there is no exact one.
    pub published_text: Option<String>,
    pub image_url: Option<String>,
    pub image_size: Option<(u32, u32)>,
}

/// A provider's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderResults {
    pub hits: Vec<SearchHit>,
    /// Whether the provider itself restricted results to the requested time range, so that
    /// results without a date can be trusted.
    pub time_applied: bool,
    pub warnings: Vec<String>,
}

/// A web-search backend.
#[async_trait::async_trait]
pub trait SearchProvider: Send + Sync + std::fmt::Debug {
    /// Short name for warnings and `doctor`.
    fn name(&self) -> &'static str;
    /// Whether this provider can answer `vertical` queries at all.
    fn supports(&self, vertical: Vertical) -> bool;
    /// Run one query. An empty result is not an error; being blocked or unreachable is.
    async fn search(
        &self,
        query: &ProviderQuery,
        cancel: &CancellationToken,
    ) -> FcResult<ProviderResults>;
    /// Check that the provider is usable; the text describes what was found.
    async fn health(&self, cancel: &CancellationToken) -> FcResult<String>;
}

/// The indexes behind the `developer` and `gov` search categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpecializedIndex {
    Developer,
    Gov,
}

impl SpecializedIndex {
    /// The category name on the wire.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Developer => "developer",
            Self::Gov => "gov",
        }
    }
}

/// A specialized index usable as a search category. Only the query and a result count are
/// passed on: the contract gives these categories no other filter.
#[async_trait::async_trait]
pub trait SpecializedSearch: Send + Sync + std::fmt::Debug {
    /// The best `limit` results, best first. Under `zero_data_retention` nothing about the
    /// request may be stored; an index that can't promise that must return an error.
    async fn search(
        &self,
        index: SpecializedIndex,
        query: &str,
        limit: usize,
        principal: &PrincipalId,
        zero_data_retention: bool,
        cancel: &CancellationToken,
    ) -> FcResult<Vec<SearchHit>>;
}
