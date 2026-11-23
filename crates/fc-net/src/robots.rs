//! robots.txt fetch and per-origin cache (rules per RFC 9309, see `fc_policy::robots`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_policy::RobotsRules;
use fc_policy::robots::MAX_ROBOTS_BYTES;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::fetch::{FetchRequest, TargetFetcher};

/// (origin, user agent) → (fetched at, rules).
type RulesTable = HashMap<(String, String), (Instant, Arc<RobotsRules>)>;

/// Cached (origin, user agent) pairs kept at once. Beyond this, expired entries go first and
/// then the least recently fetched, so a long-running process cannot grow the table (and the
/// parsed rule sets it holds) without bound.
pub const DEFAULT_MAX_CACHED_RULES: usize = 4096;

/// Cache of robots rules keyed by (origin, user agent).
#[derive(Debug, Clone)]
pub struct RobotsCache {
    fetcher: TargetFetcher,
    ttl: Duration,
    max_entries: usize,
    entries: Arc<Mutex<RulesTable>>,
}

impl RobotsCache {
    /// Cache entries for `ttl` (typically 24 hours), holding at most
    /// [`DEFAULT_MAX_CACHED_RULES`] pairs.
    #[must_use]
    pub fn new(fetcher: TargetFetcher, ttl: Duration) -> Self {
        Self::with_max_entries(fetcher, ttl, DEFAULT_MAX_CACHED_RULES)
    }

    /// [`RobotsCache::new`] with an explicit bound on cached (origin, user agent) pairs.
    #[must_use]
    pub fn with_max_entries(fetcher: TargetFetcher, ttl: Duration, max_entries: usize) -> Self {
        Self {
            fetcher,
            ttl,
            max_entries,
            entries: Arc::default(),
        }
    }

    /// Rules for `url`'s origin and `user_agent`, fetching `/robots.txt` if not cached.
    pub async fn rules(&self, url: &Url, user_agent: &str) -> Arc<RobotsRules> {
        let origin = url.origin().ascii_serialization();
        let key = (origin.clone(), user_agent.to_string());
        if let Ok(entries) = self.entries.lock()
            && let Some((at, rules)) = entries.get(&key)
            && at.elapsed() < self.ttl
        {
            return rules.clone();
        }
        let rules = Arc::new(self.fetch_rules(&origin, user_agent).await);
        if let Ok(mut entries) = self.entries.lock() {
            evict_beyond(&mut entries, self.ttl, self.max_entries);
            entries.insert(key, (Instant::now(), rules.clone()));
        }
        rules
    }

    async fn fetch_rules(&self, origin: &str, user_agent: &str) -> RobotsRules {
        let Ok(robots_url) = Url::parse(&format!("{origin}/robots.txt")) else {
            return RobotsRules::AllowAll;
        };
        let mut req = FetchRequest::get(robots_url);
        req.deadline = Duration::from_secs(15);
        // RFC 9309 §2.5: a larger file is parsed up to the required floor, not discarded
        // (discarding it would lift the site's restrictions entirely).
        req.max_bytes = Some(MAX_ROBOTS_BYTES as u64);
        req.truncate_at_cap = true;
        req.user_agent = Some(user_agent.to_string());
        match self.fetcher.fetch(&req, &CancellationToken::new()).await {
            Ok(resp) => RobotsRules::from_response(user_agent, Some(resp.status), &resp.body),
            // Unreachable, timed out or policy-blocked: complete disallow (RFC 9309 §2.3.1.4).
            Err(_) => RobotsRules::DisallowAll,
        }
    }
}

/// Keep the table strictly below `max` entries before the next insert: expired entries go
/// first, then the least recently fetched. A no-op below the bound.
fn evict_beyond(entries: &mut RulesTable, ttl: Duration, max: usize) {
    if entries.len() < max {
        return;
    }
    entries.retain(|_, (at, _)| at.elapsed() < ttl);
    while entries.len() >= max {
        let oldest = entries
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(key) => {
                entries.remove(&key);
            }
            None => break,
        }
    }
}
