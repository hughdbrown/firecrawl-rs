//! A crawl request compiled into everything the job runner needs: scope, dedup policy,
//! budgets, pacing and robots handling. Immutable and cheap to rebuild from the stored request.

use std::time::Duration;

use fc_core::config::Config;
use fc_core::jobs::{CrawlRequest, SitemapMode};
use fc_core::{ErrorCode, FcError, FcResult};
use fc_net::RobotsCache;
use fc_policy::RobotsVerdict;
use fc_policy::profile::check_ignore_robots;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::frontier::{EnqueueOutcome, Frontier, FrontierBudget, NewEntry};
use crate::identity::{DedupPolicy, UrlIdentity};
use crate::scope::{Candidate, CrawlScope, Decision, SkipReason, Source};
use crate::sitemap::{SitemapFetcher, SitemapReport, SitemapRequest};
use crate::step::SkippedUrl;

/// `delay` and `maxConcurrency`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    /// `delay`: pause between scrapes. A non-zero delay forces concurrency 1.
    pub delay: Duration,
    /// `maxConcurrency`, when the request set one.
    pub max_concurrency: Option<usize>,
}

impl Pacing {
    /// Pages this crawl may fetch at once, given the caller's own ceiling (the principal's
    /// or server's concurrency limit). Always at least 1.
    #[must_use]
    pub fn concurrency(&self, ceiling: usize) -> usize {
        if !self.delay.is_zero() {
            return 1;
        }
        self.max_concurrency.unwrap_or(ceiling).min(ceiling).max(1)
    }

    /// Delay between request starts on one host: the larger of the request's `delay` and the
    /// site's robots.txt `Crawl-delay`.
    #[must_use]
    pub fn host_delay(&self, robots_crawl_delay: Option<Duration>) -> Duration {
        self.delay.max(robots_crawl_delay.unwrap_or_default())
    }
}

/// `ignoreRobotsTxt` and `robotsUserAgent`, after the security-profile check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotsPolicy {
    /// False only when `ignoreRobotsTxt` was requested and the profile allows it.
    pub respect: bool,
    /// `robotsUserAgent`: fetch and evaluate robots.txt as this agent.
    pub user_agent: Option<String>,
}

fn profile_forbidden(option: &str) -> FcError {
    FcError::new(
        ErrorCode::ProfileForbidden,
        format!(
            "`{option}` is not allowed by this server's security profile (operator flag `security.allow_ignore_robots`)"
        ),
    )
    .with_details(serde_json::json!({ "option": option }))
}

impl RobotsPolicy {
    /// Check the request's robots options against the security profile.
    ///
    /// `robotsUserAgent` selects which robots.txt group applies, so it can lift restrictions
    /// just as `ignoreRobotsTxt` does; both are gated by `security.allow_ignore_robots`.
    ///
    /// # Errors
    /// `SECURITY_PROFILE_FORBIDDEN` naming the option. Never a silent downgrade.
    pub fn from_request(req: &CrawlRequest, config: &Config) -> FcResult<Self> {
        check_ignore_robots(&config.security, req.ignore_robots_txt)?;
        let user_agent = req
            .robots_user_agent
            .as_deref()
            .map(str::trim)
            .filter(|ua| !ua.is_empty())
            .map(str::to_string);
        if user_agent.is_some() && !config.security.ignore_robots_allowed() {
            return Err(profile_forbidden("robotsUserAgent"));
        }
        if let Some(ua) = &user_agent
            && (ua.len() > 256 || ua.chars().any(char::is_control))
        {
            return Err(FcError::bad_request(
                "robotsUserAgent must be at most 256 characters with no control characters",
            ));
        }
        Ok(Self {
            respect: !req.ignore_robots_txt,
            user_agent,
        })
    }
}

/// The robots verdict for one URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RobotsCheck {
    pub allowed: bool,
    /// The site's `Crawl-delay` for our agent, if declared.
    pub crawl_delay: Option<Duration>,
}

/// robots.txt gate for a crawl: applies [`RobotsPolicy`] on top of the shared [`RobotsCache`]
/// (which fetches through `TargetFetcher`).
#[derive(Debug, Clone)]
pub struct RobotsGate {
    cache: RobotsCache,
    user_agent: String,
    respect: bool,
}

impl RobotsGate {
    /// `default_user_agent` is the server's configured agent (`TargetFetcher::user_agent`).
    #[must_use]
    pub fn new(cache: RobotsCache, policy: &RobotsPolicy, default_user_agent: &str) -> Self {
        Self {
            cache,
            user_agent: policy
                .user_agent
                .clone()
                .unwrap_or_else(|| default_user_agent.to_string()),
            respect: policy.respect,
        }
    }

    /// The agent robots.txt is fetched and evaluated as.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Whether `url` may be fetched. With `ignoreRobotsTxt`, robots.txt is not consulted.
    pub async fn check(&self, url: &Url) -> RobotsCheck {
        if !self.respect {
            return RobotsCheck {
                allowed: true,
                crawl_delay: None,
            };
        }
        let rules = self.cache.rules(url, &self.user_agent).await;
        RobotsCheck {
            allowed: rules.check(url.as_str()) == RobotsVerdict::Allowed,
            crawl_delay: rules.crawl_delay(),
        }
    }

    /// `Sitemap:` lines of `url`'s origin. Read even with `ignoreRobotsTxt`: they are a
    /// discovery hint, not a restriction.
    pub async fn sitemaps(&self, url: &Url) -> Vec<String> {
        self.cache
            .rules(url, &self.user_agent)
            .await
            .sitemaps()
            .to_vec()
    }
}

/// A compiled crawl.
#[derive(Debug, Clone)]
pub struct CrawlPlan {
    pub scope: CrawlScope,
    pub dedup: DedupPolicy,
    pub sitemap: SitemapMode,
    pub budget: FrontierBudget,
    pub pacing: Pacing,
    pub robots: RobotsPolicy,
}

/// URLs accepted for seeding and the ones turned away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seeds {
    pub entries: Vec<NewEntry>,
    pub skipped: Vec<SkippedUrl>,
}

impl CrawlPlan {
    /// Compile `req` under the server configuration.
    ///
    /// `prompt` is not interpreted here (it needs the LLM; the caller rejects or resolves it
    /// before building a plan).
    ///
    /// # Errors
    /// `BAD_REQUEST` for invalid patterns; `SECURITY_PROFILE_FORBIDDEN` for robots options
    /// the profile forbids.
    pub fn new(req: &CrawlRequest, config: &Config) -> FcResult<Self> {
        Ok(Self {
            scope: CrawlScope::from_request(req)?,
            dedup: DedupPolicy {
                ignore_query_parameters: req.ignore_query_parameters,
                ..DedupPolicy::default()
            },
            sitemap: req.sitemap,
            budget: FrontierBudget::for_crawl(req.limit, &config.budgets),
            pacing: Pacing {
                delay: req.delay.unwrap_or_default(),
                max_concurrency: req.max_concurrency,
            },
            robots: RobotsPolicy::from_request(req, config)?,
        })
    }

    /// Replace the dedup policy (operator opt-ins, v1 `deduplicateSimilarURLs`), keeping the
    /// request's `ignoreQueryParameters`.
    #[must_use]
    pub fn with_dedup(mut self, policy: DedupPolicy) -> Self {
        self.dedup = DedupPolicy {
            ignore_query_parameters: self.dedup.ignore_query_parameters
                || policy.ignore_query_parameters,
            ..policy
        };
        self
    }

    /// The plan re-anchored on the URL the start page redirected to (see
    /// [`crate::step::StepPlan::rebase`]).
    #[must_use]
    pub fn rebased(&self, start: &Url) -> Self {
        Self {
            scope: self.scope.rebased(start),
            ..self.clone()
        }
    }

    /// The identity of `url` under this crawl's dedup policy.
    #[must_use]
    pub fn identity(&self, url: Url) -> UrlIdentity {
        UrlIdentity::new(url, &self.dedup)
    }

    /// The start URL as a frontier entry (depth 0).
    ///
    /// # Errors
    /// The skip reason when the start URL itself is outside the request's own
    /// `includePaths` / `excludePaths` (documented: such a crawl returns 0 pages).
    pub fn start_entry(&self) -> Result<NewEntry, SkipReason> {
        let url = self.scope.start();
        match self.scope.decide(&Candidate {
            url,
            depth: 0,
            source: Source::Start,
            parent_external: false,
        }) {
            Decision::Allow { external } => Ok(NewEntry {
                identity: self.identity(url.clone()),
                depth: 0,
                source: Source::Start,
                external,
                discovered_from: None,
            }),
            Decision::Skip(reason) => Err(reason),
        }
    }

    /// Scope-filter sitemap URLs into depth-0 entries (empty with `sitemap: skip`).
    /// Duplicates within `urls` are dropped; frontier-level dedup happens on enqueue.
    #[must_use]
    pub fn sitemap_entries(&self, urls: impl IntoIterator<Item = Url>) -> Seeds {
        let mut seeds = Seeds::default();
        if self.sitemap == SitemapMode::Skip {
            return seeds;
        }
        let mut seen = std::collections::HashSet::new();
        for url in urls {
            match self.scope.decide(&Candidate {
                url: &url,
                depth: 0,
                source: Source::Sitemap,
                parent_external: false,
            }) {
                Decision::Allow { external } => {
                    let identity = self.identity(url);
                    if seen.insert(identity.dedup_key.clone()) {
                        seeds.entries.push(NewEntry {
                            identity,
                            depth: 0,
                            source: Source::Sitemap,
                            external,
                            discovered_from: None,
                        });
                    }
                }
                Decision::Skip(reason) => seeds.skipped.push(SkippedUrl {
                    url: url.into(),
                    reason,
                    discovered_from: None,
                }),
            }
        }
        seeds
    }
}

/// What [`seed`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedOutcome {
    /// Entries admitted to the frontier, in order (the start URL first).
    pub enqueued: Vec<NewEntry>,
    /// URLs turned away, with reasons (scope skips, duplicates, budgets).
    pub skipped: Vec<SkippedUrl>,
    /// The sitemap discovery report, unless `sitemap: skip`.
    pub sitemap: Option<SitemapReport>,
}

/// Seed a new crawl's frontier: the start URL, then (unless `sitemap: skip`) the in-scope
/// URLs of the site's sitemaps, all at depth 0.
///
/// Idempotent (enqueues are if-new), so a runner that crashes while seeding can simply seed
/// again.
///
/// # Errors
/// Frontier (store) failures and cancellation.
pub async fn seed<F: Frontier + ?Sized>(
    plan: &CrawlPlan,
    gate: &RobotsGate,
    sitemaps: &SitemapFetcher,
    frontier: &mut F,
    cancel: &CancellationToken,
) -> FcResult<SeedOutcome> {
    let mut outcome = SeedOutcome::default();
    let start = plan.scope.start().clone();
    let mut seeds = Seeds::default();
    match plan.start_entry() {
        Ok(entry) => seeds.entries.push(entry),
        Err(reason) => seeds.skipped.push(SkippedUrl {
            url: start.as_str().to_string(),
            reason,
            discovered_from: None,
        }),
    }
    if plan.sitemap != SitemapMode::Skip {
        let request = SitemapRequest {
            declared: gate.sitemaps(&start).await,
            ..SitemapRequest::default()
        };
        let report = sitemaps.discover(&start, &request, cancel).await?;
        let found = plan.sitemap_entries(report.urls.iter().cloned());
        seeds.entries.extend(found.entries);
        seeds.skipped.extend(found.skipped);
        outcome.sitemap = Some(report);
    }
    outcome.skipped = seeds.skipped;
    for entry in seeds.entries {
        let reason = match frontier.enqueue_if_new(entry.clone()).await? {
            EnqueueOutcome::Added { .. } => {
                outcome.enqueued.push(entry);
                continue;
            }
            EnqueueOutcome::Duplicate => SkipReason::Duplicate,
            EnqueueOutcome::LimitReached => SkipReason::LimitReached,
            EnqueueOutcome::FrontierFull => SkipReason::FrontierFull,
        };
        outcome.skipped.push(SkippedUrl {
            url: entry.identity.fetch_url.into(),
            reason,
            discovered_from: None,
        });
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::request;

    fn shared() -> Config {
        toml_free_config(false)
    }

    fn toml_free_config(allow_ignore_robots: bool) -> Config {
        let mut config = Config::default();
        config.security.allow_ignore_robots = Some(allow_ignore_robots);
        config
    }

    #[test]
    fn delay_forces_concurrency_one_and_max_concurrency_is_clamped() {
        let pacing = |delay_ms, max| Pacing {
            delay: Duration::from_millis(delay_ms),
            max_concurrency: max,
        };
        assert_eq!(pacing(0, None).concurrency(8), 8);
        assert_eq!(pacing(0, Some(3)).concurrency(8), 3);
        assert_eq!(pacing(0, Some(50)).concurrency(8), 8);
        assert_eq!(pacing(1, Some(50)).concurrency(8), 1);
        assert_eq!(pacing(0, None).concurrency(0), 1);
        assert_eq!(
            pacing(500, None).host_delay(Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            pacing(500, None).host_delay(None),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn plan_carries_request_options_and_clamps_the_limit() {
        let mut req = request("https://example.com/docs/#intro");
        req.limit = 1_000_000;
        req.ignore_query_parameters = true;
        req.delay = Some(Duration::from_secs(1));
        req.max_concurrency = Some(4);
        req.sitemap = SitemapMode::Only;
        let config = shared();
        let plan = CrawlPlan::new(&req, &config).unwrap();
        assert_eq!(plan.budget.limit, config.budgets.max_crawl_limit);
        assert_eq!(plan.budget.max_urls, config.budgets.max_frontier_urls);
        assert!(plan.dedup.ignore_query_parameters);
        assert_eq!(plan.pacing.concurrency(16), 1);
        assert_eq!(plan.sitemap, SitemapMode::Only);
        assert!(plan.robots.respect);
        let start = plan.start_entry().unwrap();
        assert_eq!(
            start.identity.fetch_url.as_str(),
            "https://example.com/docs/"
        );
        assert_eq!((start.depth, start.source), (0, Source::Start));
    }

    #[test]
    fn robots_options_are_gated_by_the_security_profile() {
        let mut ignore = request("https://example.com/");
        ignore.ignore_robots_txt = true;
        let mut agent = request("https://example.com/");
        agent.robots_user_agent = Some("Googlebot".into());

        for (req, option) in [(&ignore, "ignoreRobotsTxt"), (&agent, "robotsUserAgent")] {
            let err = CrawlPlan::new(req, &toml_free_config(false)).unwrap_err();
            assert_eq!(err.code, ErrorCode::ProfileForbidden);
            assert!(err.message.contains(option), "{}", err.message);
        }
        let allowed = toml_free_config(true);
        assert!(!CrawlPlan::new(&ignore, &allowed).unwrap().robots.respect);
        let plan = CrawlPlan::new(&agent, &allowed).unwrap();
        assert!(plan.robots.respect);
        assert_eq!(plan.robots.user_agent.as_deref(), Some("Googlebot"));

        agent.robots_user_agent = Some("bad\r\nagent".into());
        assert_eq!(
            CrawlPlan::new(&agent, &allowed).unwrap_err().code,
            ErrorCode::BadRequest
        );
        // A blank agent is "not set", not an override.
        agent.robots_user_agent = Some("  ".into());
        assert_eq!(
            CrawlPlan::new(&agent, &toml_free_config(false))
                .unwrap()
                .robots
                .user_agent,
            None
        );
    }

    #[test]
    fn start_url_outside_its_own_patterns_yields_no_seed() {
        let mut req = request("https://example.com/docs/");
        req.include_paths = vec!["^/blog".into()];
        let plan = CrawlPlan::new(&req, &shared()).unwrap();
        assert_eq!(plan.start_entry().unwrap_err(), SkipReason::NotIncluded);
    }

    #[test]
    fn sitemap_entries_are_scope_filtered_depth_zero_and_deduplicated() {
        let mut req = request("https://example.com/docs/");
        req.allow_external_links = true;
        req.exclude_paths = vec!["private".into()];
        let plan = CrawlPlan::new(&req, &shared()).unwrap();
        let urls = [
            "https://example.com/docs/a",
            "https://example.com/docs/a#again",
            "https://example.com/docs/private/x",
            "https://example.com/blog/b",
            "https://other.org/page",
        ]
        .map(|u| Url::parse(u).unwrap());
        let seeds = plan.sitemap_entries(urls.clone());
        assert_eq!(seeds.entries.len(), 1);
        assert_eq!(
            seeds.entries[0].identity.dedup_key,
            "https://example.com/docs/a"
        );
        assert_eq!(
            (seeds.entries[0].depth, seeds.entries[0].source),
            (0, Source::Sitemap)
        );
        let skipped: Vec<(&str, SkipReason)> = seeds
            .skipped
            .iter()
            .map(|s| (s.url.as_str(), s.reason))
            .collect();
        assert_eq!(
            skipped,
            [
                ("https://example.com/docs/private/x", SkipReason::Excluded),
                ("https://example.com/blog/b", SkipReason::OutsideStartPath),
                // Sitemap entries are never followed as external links.
                ("https://other.org/page", SkipReason::External),
            ]
        );

        req.sitemap = SitemapMode::Skip;
        let plan = CrawlPlan::new(&req, &shared()).unwrap();
        assert_eq!(plan.sitemap_entries(urls), Seeds::default());
    }

    #[test]
    fn with_dedup_keeps_the_request_flag() {
        let mut req = request("https://example.com/");
        req.ignore_query_parameters = true;
        let plan = CrawlPlan::new(&req, &shared())
            .unwrap()
            .with_dedup(DedupPolicy {
                similar_urls: true,
                ..DedupPolicy::default()
            });
        assert!(plan.dedup.ignore_query_parameters && plan.dedup.similar_urls);
        assert_eq!(
            plan.identity(Url::parse("http://www.example.com/a/?x=1").unwrap())
                .dedup_key,
            "https://example.com/a"
        );
    }
}
