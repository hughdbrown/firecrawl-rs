//! Web search: providers (SearXNG JSON, DuckDuckGo HTML), the `tbs` grammar, and the engine that
//! selects a provider, filters, de-duplicates and ranks.
//!
//! **Provider policy.** `search.provider` is asked first; `search.fallback` (off by default) is
//! asked when the first one fails, or answers with nothing usable after filtering, or can't answer
//! that kind of query (DuckDuckGo HTML has no news or image search). When no provider could answer, the search fails
//! with `SERVICE_UNAVAILABLE` naming each provider's problem. Under zero data retention only the
//! first provider is asked, because that is the one the operator vouched for.

mod duckduckgo;
mod engine;
mod locale;
mod query;
mod searxng;
pub mod tbs;

pub use duckduckgo::DuckDuckGo;
pub use engine::{EngineQuery, EngineResults, RankedHit, SearchEngine, WebCategory};
pub use query::check_domains;
pub use searxng::Searxng;
pub use tbs::Tbs;
