//! Threat protection: a local policy engine with the documented rule precedence.
//!
//! Precedence (pinned threat-protection docs): **whitelist wins** over every rule; then the
//! custom blacklist (exact domains or `*.` globs); then blocked TLDs (label boundaries); then the
//! classifier, whose 0–100 risk score blocks at or above `risk_score_threshold` (default 75).
//! ferrocrawl's classifier is local: lexical heuristics plus an optional threat-feed host set
//! (e.g. URLhaus) loaded by the operator. If a configured feed is unavailable, `failure_policy`
//! decides (`closed` blocks, `open` allows). Verdicts are never cached.

use std::collections::HashSet;

use url::{Host, Url};

/// Policy mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThreatMode {
    #[default]
    Off,
    Normal,
}

/// Classifier failure handling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FailurePolicy {
    Open,
    #[default]
    Closed,
}

/// An organization policy or a per-request override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreatPolicy {
    pub mode: ThreatMode,
    pub risk_score_threshold: u8,
    pub blacklist: Vec<String>,
    pub whitelist: Vec<String>,
    pub blocked_tlds: Vec<String>,
    pub failure_policy: FailurePolicy,
    pub allow_request_overrides: bool,
}

impl Default for ThreatPolicy {
    fn default() -> Self {
        Self {
            mode: ThreatMode::Off,
            risk_score_threshold: 75,
            blacklist: Vec::new(),
            whitelist: Vec::new(),
            blocked_tlds: Vec::new(),
            failure_policy: FailurePolicy::Closed,
            allow_request_overrides: false,
        }
    }
}

/// Why a URL was allowed or blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreatVerdict {
    Allowed,
    Whitelisted,
    Blacklisted(String),
    BlockedTld(String),
    RiskScore(u8),
    ClassifierUnavailable,
}

impl ThreatVerdict {
    /// Whether the verdict blocks the fetch.
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        !matches!(self, Self::Allowed | Self::Whitelisted)
    }
}

/// Optional operator-loaded threat feed (known-bad hosts).
#[derive(Debug, Clone, Default)]
pub struct ThreatFeed {
    hosts: HashSet<String>,
    available: bool,
}

impl ThreatFeed {
    /// A loaded feed.
    #[must_use]
    pub fn from_hosts(hosts: impl IntoIterator<Item = String>) -> Self {
        Self {
            hosts: hosts.into_iter().map(|h| h.to_ascii_lowercase()).collect(),
            available: true,
        }
    }

    /// A feed that is configured but currently unavailable (download failed, stale).
    #[must_use]
    pub fn unavailable() -> Self {
        Self {
            hosts: HashSet::new(),
            available: false,
        }
    }
}

fn domain_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(base) => host == base || host.ends_with(&format!(".{base}")),
        None => host == pattern,
    }
}

/// Lexical risk heuristics, 0–100.
#[must_use]
pub fn heuristic_risk(url: &Url) -> u8 {
    let mut score: u32 = 0;
    match url.host() {
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => score += 35,
        Some(Host::Domain(d)) => {
            if d.split('.').any(|l| l.starts_with("xn--")) {
                score += 30; // punycode / possible homoglyph
            }
            if d.split('.').count() > 5 {
                score += 15;
            }
            if d.len() > 60 {
                score += 10;
            }
            if d.chars().filter(|c| *c == '-').count() > 4 {
                score += 10;
            }
            let lures = [
                "login",
                "verify",
                "secure-update",
                "account-update",
                "wallet-connect",
            ];
            if lures.iter().any(|l| d.contains(l)) {
                score += 20;
            }
        }
        None => score += 50,
    }
    if url.as_str().contains('@') {
        score += 20;
    }
    if url.scheme() == "http" {
        score += 5;
    }
    u8::try_from(score.min(100)).unwrap_or(100)
}

impl ThreatPolicy {
    /// Evaluate one URL.
    #[must_use]
    pub fn evaluate(&self, url: &Url, feed: Option<&ThreatFeed>) -> ThreatVerdict {
        if self.mode == ThreatMode::Off {
            return ThreatVerdict::Allowed;
        }
        let host = url
            .host_str()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if self.whitelist.iter().any(|p| domain_matches(p, &host)) {
            return ThreatVerdict::Whitelisted;
        }
        if let Some(p) = self.blacklist.iter().find(|p| domain_matches(p, &host)) {
            return ThreatVerdict::Blacklisted(p.clone());
        }
        if let Some(tld) = self
            .blocked_tlds
            .iter()
            .map(|t| t.trim_start_matches('.').to_ascii_lowercase())
            .find(|t| host == *t || host.ends_with(&format!(".{t}")))
        {
            return ThreatVerdict::BlockedTld(tld);
        }
        if let Some(feed) = feed {
            if !feed.available {
                return match self.failure_policy {
                    FailurePolicy::Closed => ThreatVerdict::ClassifierUnavailable,
                    FailurePolicy::Open => ThreatVerdict::Allowed,
                };
            }
            if feed.hosts.contains(&host) {
                return ThreatVerdict::RiskScore(100);
            }
        }
        let score = heuristic_risk(url);
        if score >= self.risk_score_threshold {
            ThreatVerdict::RiskScore(score)
        } else {
            ThreatVerdict::Allowed
        }
    }

    /// Apply a per-request override on top of the organization policy, if overrides are allowed.
    ///
    /// # Errors
    /// When the organization disallows request overrides.
    pub fn with_override(&self, over: &ThreatPolicyOverride) -> Result<Self, &'static str> {
        if !self.allow_request_overrides {
            return Err("this server does not allow per-request threatProtection overrides");
        }
        let mut merged = self.clone();
        if let Some(m) = over.mode {
            merged.mode = m;
        }
        if let Some(t) = over.risk_score_threshold {
            merged.risk_score_threshold = t;
        }
        if let Some(f) = over.failure_policy {
            merged.failure_policy = f;
        }
        merged.blacklist.extend(over.blacklist.iter().cloned());
        merged.whitelist.extend(over.whitelist.iter().cloned());
        merged
            .blocked_tlds
            .extend(over.blocked_tlds.iter().cloned());
        Ok(merged)
    }
}

/// Per-request `threatProtection` override.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreatPolicyOverride {
    pub mode: Option<ThreatMode>,
    pub risk_score_threshold: Option<u8>,
    pub blacklist: Vec<String>,
    pub whitelist: Vec<String>,
    pub blocked_tlds: Vec<String>,
    pub failure_policy: Option<FailurePolicy>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal() -> ThreatPolicy {
        ThreatPolicy {
            mode: ThreatMode::Normal,
            ..ThreatPolicy::default()
        }
    }

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn off_mode_allows_everything() {
        let p = ThreatPolicy {
            blacklist: vec!["bad.example".into()],
            ..ThreatPolicy::default()
        };
        assert_eq!(
            p.evaluate(&u("https://bad.example/"), None),
            ThreatVerdict::Allowed
        );
    }

    #[test]
    fn precedence_whitelist_then_blacklist_then_tld() {
        let p = ThreatPolicy {
            blacklist: vec!["*.example.com".into()],
            whitelist: vec!["good.example.com".into()],
            blocked_tlds: vec!["zip".into()],
            ..normal()
        };
        assert_eq!(
            p.evaluate(&u("https://good.example.com/"), None),
            ThreatVerdict::Whitelisted
        );
        assert!(p.evaluate(&u("https://a.example.com/"), None).is_blocked());
        assert!(p.evaluate(&u("https://example.com/"), None).is_blocked());
        assert_eq!(
            p.evaluate(&u("https://files.zip/x"), None),
            ThreatVerdict::BlockedTld("zip".into())
        );
        // Label boundaries: "notzip" is not the "zip" TLD.
        assert_eq!(
            p.evaluate(&u("https://a.notzip/"), None),
            ThreatVerdict::Allowed
        );
    }

    #[test]
    fn feed_and_failure_policy() {
        let p = normal();
        let feed = ThreatFeed::from_hosts(["malware.example".to_string()]);
        assert_eq!(
            p.evaluate(&u("https://malware.example/"), Some(&feed)),
            ThreatVerdict::RiskScore(100)
        );
        assert_eq!(
            p.evaluate(&u("https://fine.example/"), Some(&feed)),
            ThreatVerdict::Allowed
        );
        let down = ThreatFeed::unavailable();
        assert!(
            p.evaluate(&u("https://fine.example/"), Some(&down))
                .is_blocked()
        );
        let open = ThreatPolicy {
            failure_policy: FailurePolicy::Open,
            ..normal()
        };
        assert_eq!(
            open.evaluate(&u("https://fine.example/"), Some(&down)),
            ThreatVerdict::Allowed
        );
    }

    #[test]
    fn heuristics_flag_risky_urls_at_low_thresholds() {
        let strict = ThreatPolicy {
            risk_score_threshold: 30,
            ..normal()
        };
        assert!(
            strict
                .evaluate(&u("http://xn--pple-43d.com/login"), None)
                .is_blocked()
        );
        assert!(
            strict
                .evaluate(&u("http://203.0.113.7/"), None)
                .is_blocked()
        );
        assert_eq!(
            normal().evaluate(&u("https://docs.rs/"), None),
            ThreatVerdict::Allowed
        );
    }

    #[test]
    fn overrides_require_permission() {
        let over = ThreatPolicyOverride {
            blacklist: vec!["x.example".into()],
            ..Default::default()
        };
        assert!(normal().with_override(&over).is_err());
        let p = ThreatPolicy {
            allow_request_overrides: true,
            ..normal()
        };
        assert!(
            p.with_override(&over)
                .unwrap()
                .evaluate(&u("https://x.example/"), None)
                .is_blocked()
        );
    }
}
