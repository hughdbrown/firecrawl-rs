//! robots.txt fetch and per-origin cache (rules per RFC 9309, see `fc_policy::robots`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::ErrorCode;
use fc_policy::RobotsRules;
use fc_policy::robots::MAX_ROBOTS_BYTES;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::fetch::{FetchRequest, TargetFetcher};

/// (origin, user agent) → (fetched at, rules).
type RulesTable = HashMap<(String, String), (Instant, Arc<RobotsRules>)>;

/// Cache of robots rules keyed by (origin, user agent).
#[derive(Debug, Clone)]
pub struct RobotsCache {
    fetcher: TargetFetcher,
    ttl: Duration,
    entries: Arc<Mutex<RulesTable>>,
}

impl RobotsCache {
    /// Cache entries for `ttl` (typically 24 hours).
    #[must_use]
    pub fn new(fetcher: TargetFetcher, ttl: Duration) -> Self {
        Self {
            fetcher,
            ttl,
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
        req.max_bytes = Some(MAX_ROBOTS_BYTES as u64);
        req.user_agent = Some(user_agent.to_string());
        match self.fetcher.fetch(&req, &CancellationToken::new()).await {
            Ok(resp) => RobotsRules::from_response(user_agent, Some(resp.status), &resp.body),
            // An oversized robots.txt: parse what RFC 9309 requires us to consider.
            Err(e) if e.code == ErrorCode::PayloadTooLarge => RobotsRules::AllowAll,
            // Unreachable, timed out or policy-blocked: complete disallow (RFC 9309 §2.3.1.4).
            Err(_) => RobotsRules::DisallowAll,
        }
    }
}
