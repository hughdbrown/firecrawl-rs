//! robots.txt policy per RFC 9309.
//!
//! - 2xx: parse the rules for our user agent; a body whose rules cannot be
//!   parsed fails closed ("disallow all") so published restrictions are never
//!   silently discarded.
//! - 4xx (including 404): no restrictions ("allow all").
//! - 5xx, timeouts and unreachable hosts: treat as "disallow all" until the next fetch.

use std::time::Duration;

/// The rules governing one origin.
#[derive(Debug)]
pub enum RobotsRules {
    /// No robots.txt restrictions.
    AllowAll,
    /// The site could not be read: unreachable, 5xx, or a 2xx body whose
    /// rules could not be parsed. Crawl nothing for now.
    DisallowAll,
    /// Parsed rules for a user agent.
    Parsed(Box<texting_robots::Robot>),
}

/// Outcome of a robots check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RobotsVerdict {
    Allowed,
    Disallowed,
}

/// Maximum robots.txt size considered (RFC 9309 §2.5: at least 500 KiB must be parsed).
pub const MAX_ROBOTS_BYTES: usize = 512 * 1024;

impl RobotsRules {
    /// Rules from an HTTP fetch of `/robots.txt`. `status` is `None` when the fetch failed.
    #[must_use]
    pub fn from_response(user_agent: &str, status: Option<u16>, body: &[u8]) -> Self {
        match status {
            Some(200..=299) => {
                let body = &body[..body.len().min(MAX_ROBOTS_BYTES)];
                match texting_robots::Robot::new(product_token(user_agent), body) {
                    Ok(robot) => Self::Parsed(Box::new(robot)),
                    // RFC 9309 §2.3.1.5: crawlers must use the parseable rules.
                    // This parser aborts on the first rule it cannot build
                    // (e.g. an oversized wildcard pattern), leaving no partial
                    // parse to fall back on, so fail closed rather than
                    // silently dropping the site's published restrictions.
                    Err(_) => Self::DisallowAll,
                }
            }
            Some(400..=499) => Self::AllowAll,
            _ => Self::DisallowAll,
        }
    }

    /// Whether `url` may be fetched.
    #[must_use]
    pub fn check(&self, url: &str) -> RobotsVerdict {
        let allowed = match self {
            Self::AllowAll => true,
            Self::DisallowAll => false,
            Self::Parsed(robot) => robot.allowed(url),
        };
        if allowed {
            RobotsVerdict::Allowed
        } else {
            RobotsVerdict::Disallowed
        }
    }

    /// `Crawl-delay`, if declared.
    #[must_use]
    pub fn crawl_delay(&self) -> Option<Duration> {
        match self {
            Self::Parsed(robot) => robot
                .delay
                .filter(|d| d.is_finite() && *d >= 0.0)
                .map(|d| Duration::from_secs_f32(d.min(60.0))),
            _ => None,
        }
    }

    /// Sitemap URLs declared in robots.txt.
    #[must_use]
    pub fn sitemaps(&self) -> &[String] {
        match self {
            Self::Parsed(robot) => &robot.sitemaps,
            _ => &[],
        }
    }
}

/// The product token used for group matching: `ferrocrawl/0.1 (+https://...)` → `ferrocrawl`.
#[must_use]
pub fn product_token(user_agent: &str) -> &str {
    user_agent
        .split(['/', ' '])
        .next()
        .filter(|t| !t.is_empty())
        .unwrap_or(user_agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UA: &str = "ferrocrawl/0.1 (+https://github.com/hughdbrown/ferrocrawl)";

    #[test]
    fn parsed_rules_respect_groups_delay_and_sitemaps() {
        let txt = b"User-agent: *\nDisallow: /private\n\nUser-agent: ferrocrawl\nDisallow: /secret\nAllow: /secret/public\nCrawl-delay: 2\n\nSitemap: https://a.example/sitemap.xml\n";
        let rules = RobotsRules::from_response(UA, Some(200), txt);
        assert_eq!(
            rules.check("https://a.example/secret/x"),
            RobotsVerdict::Disallowed
        );
        assert_eq!(
            rules.check("https://a.example/secret/public/x"),
            RobotsVerdict::Allowed
        );
        // Our own group applies, not `*`.
        assert_eq!(
            rules.check("https://a.example/private"),
            RobotsVerdict::Allowed
        );
        assert_eq!(rules.crawl_delay(), Some(Duration::from_secs(2)));
        assert_eq!(
            rules.sitemaps(),
            ["https://a.example/sitemap.xml".to_string()]
        );
    }

    #[test]
    fn status_codes_follow_rfc_9309() {
        assert_eq!(
            RobotsRules::from_response(UA, Some(404), b"").check("https://a.example/x"),
            RobotsVerdict::Allowed
        );
        assert_eq!(
            RobotsRules::from_response(UA, Some(403), b"").check("https://a.example/x"),
            RobotsVerdict::Allowed
        );
        assert_eq!(
            RobotsRules::from_response(UA, Some(503), b"").check("https://a.example/x"),
            RobotsVerdict::Disallowed
        );
        assert_eq!(
            RobotsRules::from_response(UA, None, b"").check("https://a.example/x"),
            RobotsVerdict::Disallowed
        );
    }

    #[test]
    fn unparseable_2xx_body_fails_closed() {
        // One wildcard rule whose compiled regex exceeds texting_robots' size
        // limit aborts the whole parse (RFC 9309 §2.3.1.5), even though the
        // rest of the file is valid. With no partial parse to fall back on,
        // the site's published restrictions must not be silently discarded.
        let mut body = b"Disallow: ".to_vec();
        for _ in 0..5000 {
            body.extend_from_slice(b"a*b");
        }
        body.extend_from_slice(b"$\nDisallow: /private\n");
        let rules = RobotsRules::from_response(UA, Some(200), &body);
        // The valid rule still holds...
        assert_eq!(
            rules.check("https://a.example/private"),
            RobotsVerdict::Disallowed
        );
        // ...and so does everything else: fail closed until a parseable file
        // replaces this one.
        assert_eq!(rules.check("https://a.example/"), RobotsVerdict::Disallowed);
    }

    #[test]
    fn robots_user_agent_override_selects_a_different_group() {
        let txt = b"User-agent: specialbot\nDisallow: /\n";
        assert_eq!(
            RobotsRules::from_response(UA, Some(200), txt).check("https://a.example/"),
            RobotsVerdict::Allowed
        );
        assert_eq!(
            RobotsRules::from_response("specialbot", Some(200), txt).check("https://a.example/"),
            RobotsVerdict::Disallowed
        );
    }

    #[test]
    fn product_token_extraction() {
        assert_eq!(product_token(UA), "ferrocrawl");
        assert_eq!(product_token("Googlebot"), "Googlebot");
    }
}
