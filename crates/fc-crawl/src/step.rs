//! The crawl engine step: what the durable job runner calls after each fetch.
//!
//! The runner owns concurrency, leases and persistence. For each leased
//! [`FrontierEntry`] it fetches the page and then either
//!
//! - calls [`plan_page`] (pure) to learn the page's verdict, the URLs to enqueue with their
//!   depths, and the per-URL skip reasons, then [`apply_page`] to drive the frontier
//!   transitions; or
//! - calls [`classify_failure`] (pure) and [`apply_failure`].
//!
//! [`plan_page`] never touches the frontier, so its output can be persisted and replayed;
//! [`apply_page`] is idempotent for a given entry (aliases are recorded per owner and
//! enqueues are if-new).

use std::collections::HashSet;

use fc_core::jobs::SitemapMode;
use fc_core::{ErrorCode, FcError, FcResult};
use url::Url;

use crate::frontier::{AliasOutcome, EnqueueOutcome, Frontier, FrontierEntry, NewEntry};
use crate::identity::{dedup_key, fetch_url};
use crate::plan::CrawlPlan;
use crate::scope::{Candidate, Decision, SkipReason, Source};

/// A fetched page, as the scrape layer reports it.
#[derive(Debug, Clone, Copy)]
pub struct FetchedPage<'a> {
    /// The leased entry that was fetched.
    pub entry: &'a FrontierEntry,
    /// The URL the response finally came from.
    pub final_url: &'a Url,
    /// Every redirect target followed, in order (empty when not redirected).
    pub redirects: &'a [Url],
    /// HTTP status of the final response. An error status is still a fetched page (its links
    /// are followed like any other page's), but its canonical link is not trusted.
    pub status: u16,
    /// Document links (`<a href>`), absolute, as `fc-extract` returns them for `links`.
    pub links: &'a [String],
    /// `<link rel=canonical>`, when the page declares one.
    pub canonical: Option<&'a str>,
}

/// A URL that will not be crawled, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedUrl {
    pub url: String,
    pub reason: SkipReason,
    /// Fetch URL of the page the URL was found on (or redirected from).
    pub discovered_from: Option<String>,
}

/// An entry for `GET /crawl/{id}/errors` (the runner adds the id and timestamp).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlErrorRecord {
    pub url: String,
    /// Machine-readable code, e.g. `EXTERNAL_LINK`, `ROBOTS_BLOCKED`, `SCRAPE_TIMEOUT`.
    pub code: String,
    pub error: String,
}

impl SkippedUrl {
    /// The error record for skips that are reported to the caller: external homepages
    /// (`EXTERNAL_LINK`) and robots blocks. Other skips are scope, not errors.
    #[must_use]
    pub fn error_record(&self) -> Option<CrawlErrorRecord> {
        let code = self.reason.error_code()?;
        let error = match self.reason {
            SkipReason::ExternalHomepage => {
                "Skipped: links to an external site's homepage are not followed".to_string()
            }
            SkipReason::RobotsDisallowed => "Blocked by robots.txt".to_string(),
            other => format!("Skipped: {}", other.as_str()),
        };
        Some(CrawlErrorRecord {
            url: self.url.clone(),
            code: code.to_string(),
            error,
        })
    }
}

/// Whether the fetched page counts as a crawl result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageVerdict {
    /// Keep the page. `external`: it is a one-hop external page (its links are not followed).
    Accepted { external: bool },
    /// Drop the page: its final URL is out of scope or already crawled.
    Rejected(SkipReason),
}

/// The pure outcome of one fetched page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepPlan {
    pub verdict: PageVerdict,
    /// Dedup key of the final URL when a redirect moved the page to a different key. If the
    /// frontier already knows that key, the page is a duplicate (see [`apply_page`]).
    pub final_key: Option<String>,
    /// Keys proven to name this same page (redirect hops, same-host canonical).
    pub aliases: Vec<String>,
    /// In-scope links, in document order, de-duplicated within the page.
    pub candidates: Vec<NewEntry>,
    /// Links (and a rejected redirect target) that are out of scope.
    pub skipped: Vec<SkippedUrl>,
    /// Set when the *start* URL redirected: the crawl continues from this URL. The runner
    /// persists it and uses [`CrawlPlan::rebased`] for every later step.
    pub rebase: Option<Url>,
}

impl StepPlan {
    fn rejected(reason: SkipReason, final_url: &Url, from: &FrontierEntry) -> Self {
        Self {
            verdict: PageVerdict::Rejected(reason),
            final_key: None,
            aliases: Vec::new(),
            candidates: Vec::new(),
            skipped: vec![SkippedUrl {
                url: final_url.as_str().to_string(),
                reason,
                discovered_from: Some(from.identity.fetch_url.as_str().to_string()),
            }],
            rebase: None,
        }
    }
}

/// Decide what a fetched page means for the crawl. Pure.
#[must_use]
pub fn plan_page(plan: &CrawlPlan, page: &FetchedPage<'_>) -> StepPlan {
    let entry = page.entry;
    let own_key = entry.identity.dedup_key.as_str();
    let final_url = fetch_url(page.final_url);
    let final_key = dedup_key(&final_url, &plan.dedup);
    let redirected = final_key != own_key;

    // 1. The final URL must itself be in scope: a redirect never widens scope.
    let mut rebase = None;
    let rebased;
    let mut scope = &plan.scope;
    let mut external = entry.external;
    if redirected {
        if entry.source == Source::Start {
            // The caller asked for this page; follow it to where it lives.
            rebased = plan.scope.rebased(&final_url);
            scope = &rebased;
            rebase = Some(final_url.clone());
        }
        let source = if entry.source == Source::Start {
            Source::Start
        } else {
            Source::Redirect
        };
        match scope.decide(&Candidate {
            url: &final_url,
            depth: entry.depth,
            source,
            parent_external: false,
        }) {
            Decision::Allow { external: e } => external = e,
            Decision::Skip(reason) => return StepPlan::rejected(reason, &final_url, entry),
        }
    }

    // 2. Observed equivalences.
    let mut aliases: Vec<String> = Vec::new();
    let mut push_alias = |key: String| {
        if key != own_key && key != final_key && !aliases.contains(&key) {
            aliases.push(key);
        }
    };
    for hop in page.redirects {
        push_alias(dedup_key(&fetch_url(hop), &plan.dedup));
    }
    // A canonical link is evidence for de-duplication only: it must come from a successful
    // response, be same-host and itself in scope, and it never causes a fetch.
    if (200..300).contains(&page.status)
        && let Some(canonical) = page.canonical.and_then(|c| final_url.join(c).ok())
        && canonical.host() == final_url.host()
        && canonical.port() == final_url.port()
        && scope
            .decide(&Candidate {
                url: &canonical,
                depth: entry.depth,
                source: Source::Redirect,
                parent_external: false,
            })
            .is_allowed()
    {
        push_alias(dedup_key(&fetch_url(&canonical), &plan.dedup));
    }

    // 3. Links.
    let from = Some(final_url.as_str().to_string());
    let depth = entry.depth.saturating_add(1);
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in page.links {
        let skip = |reason| SkippedUrl {
            url: raw.clone(),
            reason,
            discovered_from: from.clone(),
        };
        if plan.sitemap == SitemapMode::Only {
            skipped.push(skip(SkipReason::SitemapOnly));
            continue;
        }
        let Ok(url) = Url::parse(raw) else {
            skipped.push(skip(SkipReason::NotHttp));
            continue;
        };
        match scope.decide(&Candidate {
            url: &url,
            depth,
            source: Source::Link,
            parent_external: external,
        }) {
            Decision::Allow { external } => {
                let identity = plan.identity(url);
                let key = &identity.dedup_key;
                if key == own_key || *key == final_key || !seen.insert(key.clone()) {
                    continue;
                }
                candidates.push(NewEntry {
                    identity,
                    depth,
                    source: Source::Link,
                    external,
                    discovered_from: from.clone(),
                });
            }
            Decision::Skip(reason) => {
                if seen.insert(format!("skip:{}", fetch_url(&url))) {
                    skipped.push(skip(reason));
                }
            }
        }
    }

    StepPlan {
        verdict: PageVerdict::Accepted { external },
        final_key: redirected.then_some(final_key),
        aliases,
        candidates,
        skipped,
        rebase,
    }
}

/// What actually happened when a [`StepPlan`] met the frontier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    pub verdict: PageVerdict,
    /// Entries newly admitted to the frontier, in order.
    pub enqueued: Vec<NewEntry>,
    /// Everything not enqueued, with the reason (scope skips plus `Duplicate`,
    /// `LimitReached` and `FrontierFull` from the frontier).
    pub skipped: Vec<SkippedUrl>,
    /// Skips that are reported in the crawl's error list (`EXTERNAL_LINK`).
    pub errors: Vec<CrawlErrorRecord>,
    /// See [`StepPlan::rebase`].
    pub rebase: Option<Url>,
}

/// Apply a page's [`StepPlan`]: record aliases, enqueue new URLs and complete the entry.
///
/// A page whose final URL is already known to the frontier under another entry is rejected
/// as a duplicate here (two URLs redirecting to one page yield one result).
///
/// # Errors
/// Frontier (store) failures, or the entry not being leased.
pub async fn apply_page<F: Frontier + ?Sized>(
    frontier: &mut F,
    entry: &FrontierEntry,
    step: StepPlan,
) -> FcResult<StepOutcome> {
    let own_key = entry.identity.dedup_key.as_str();
    let mut outcome = StepOutcome {
        verdict: step.verdict,
        enqueued: Vec::new(),
        skipped: step.skipped,
        errors: Vec::new(),
        rebase: step.rebase,
    };
    if let (PageVerdict::Accepted { .. }, Some(final_key)) = (step.verdict, &step.final_key)
        && frontier.record_alias(final_key, own_key).await? == AliasOutcome::KnownElsewhere
    {
        outcome.verdict = PageVerdict::Rejected(SkipReason::Duplicate);
        outcome.rebase = None;
        outcome.skipped.clear();
    }
    if matches!(outcome.verdict, PageVerdict::Accepted { .. }) {
        for alias in &step.aliases {
            frontier.record_alias(alias, own_key).await?;
        }
        for candidate in step.candidates {
            let reason = match frontier.enqueue_if_new(candidate.clone()).await? {
                EnqueueOutcome::Added { .. } => {
                    outcome.enqueued.push(candidate);
                    continue;
                }
                EnqueueOutcome::Duplicate => SkipReason::Duplicate,
                EnqueueOutcome::LimitReached => SkipReason::LimitReached,
                EnqueueOutcome::FrontierFull => SkipReason::FrontierFull,
            };
            outcome.skipped.push(SkippedUrl {
                url: candidate.identity.fetch_url.into(),
                reason,
                discovered_from: candidate.discovered_from,
            });
        }
    }
    outcome.errors = outcome
        .skipped
        .iter()
        .filter_map(SkippedUrl::error_record)
        .collect();
    frontier.complete(own_key).await?;
    Ok(outcome)
}

/// Broad class of a fetch failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// The page or host timed out.
    Timeout,
    /// Connection, DNS or protocol failure, or an invalid upstream response.
    Network,
    /// The target (or the server's budget) asked us to slow down.
    RateLimited,
    /// A required local component was unavailable.
    Unavailable,
    /// Blocked by the egress policy (SSRF guard) or an unsupported site.
    Blocked,
    /// Disallowed by robots.txt.
    Robots,
    /// The response exceeded a size cap.
    TooLarge,
    /// The crawl was cancelled while the page was in flight.
    Cancelled,
    /// The URL or the request options are invalid for this page.
    Invalid,
    /// Anything else.
    Other,
}

/// What to do with a failed entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDecision {
    pub class: FailureClass,
    /// Return the entry to the queue for another attempt.
    pub retry: bool,
    /// The record for `GET /crawl/{id}/errors` when the failure is final.
    pub record: CrawlErrorRecord,
}

/// Classify a fetch/scrape failure of `entry`. Pure.
///
/// Transient classes (timeouts, network errors, rate limits, missing local components) are
/// retried while `entry.attempts < max_attempts`; everything else is final at once.
/// A cancelled fetch is released for a later resume rather than recorded as an error.
#[must_use]
pub fn classify_failure(
    entry: &FrontierEntry,
    error: &FcError,
    max_attempts: u32,
) -> FailureDecision {
    use ErrorCode as C;
    let class = match error.code {
        C::RequestTimeout | C::GatewayTimeout => FailureClass::Timeout,
        C::BadGateway => FailureClass::Network,
        C::RateLimited | C::ConcurrencyLimited => FailureClass::RateLimited,
        C::ServiceUnavailable => FailureClass::Unavailable,
        C::UrlBlocked | C::UnsupportedSite | C::Forbidden => FailureClass::Blocked,
        C::RobotsBlocked => FailureClass::Robots,
        C::PayloadTooLarge => FailureClass::TooLarge,
        C::Conflict => FailureClass::Cancelled,
        C::InvalidUrl | C::BadRequest | C::Unprocessable | C::ProfileForbidden => {
            FailureClass::Invalid
        }
        _ => FailureClass::Other,
    };
    let transient = matches!(
        class,
        FailureClass::Timeout
            | FailureClass::Network
            | FailureClass::RateLimited
            | FailureClass::Unavailable
    );
    let retry = match class {
        FailureClass::Cancelled => true,
        _ => transient && entry.attempts < max_attempts,
    };
    FailureDecision {
        class,
        retry,
        record: CrawlErrorRecord {
            url: entry.identity.fetch_url.as_str().to_string(),
            code: error.code.as_str().to_string(),
            error: error.message.clone(),
        },
    }
}

/// The decision for a URL robots.txt disallows (final; reported as `ROBOTS_BLOCKED`).
#[must_use]
pub fn robots_blocked(entry: &FrontierEntry) -> FailureDecision {
    classify_failure(
        entry,
        &FcError::new(ErrorCode::RobotsBlocked, "Blocked by robots.txt"),
        0,
    )
}

/// Apply a [`FailureDecision`]: release the entry for a retry, or fail it for good.
/// Returns the error record when the failure is final.
///
/// # Errors
/// Frontier (store) failures, or the entry not being leased.
pub async fn apply_failure<F: Frontier + ?Sized>(
    frontier: &mut F,
    entry: &FrontierEntry,
    decision: FailureDecision,
) -> FcResult<Option<CrawlErrorRecord>> {
    let key = entry.identity.dedup_key.as_str();
    if decision.retry {
        frontier.release(key).await?;
        Ok(None)
    } else {
        frontier.fail(key).await?;
        Ok(Some(decision.record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontier::InMemoryFrontier;
    use crate::scope::EXTERNAL_LINK;
    use crate::testutil::request;
    use fc_core::config::Config;
    use fc_core::jobs::CrawlRequest;

    const START: &str = "https://example.com/docs/";

    fn plan(configure: impl FnOnce(&mut CrawlRequest)) -> CrawlPlan {
        let mut req = request(START);
        configure(&mut req);
        CrawlPlan::new(&req, &Config::default()).unwrap()
    }

    async fn seeded(plan: &CrawlPlan) -> (InMemoryFrontier, FrontierEntry) {
        let mut frontier = InMemoryFrontier::new(plan.budget);
        frontier
            .enqueue_if_new(plan.start_entry().unwrap())
            .await
            .unwrap();
        let entry = frontier.lease().await.unwrap().unwrap();
        (frontier, entry)
    }

    fn links(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn page<'a>(entry: &'a FrontierEntry, links: &'a [String]) -> FetchedPage<'a> {
        FetchedPage {
            entry,
            final_url: &entry.identity.fetch_url,
            redirects: &[],
            status: 200,
            links,
            canonical: None,
        }
    }

    fn keys(entries: &[NewEntry]) -> Vec<&str> {
        entries
            .iter()
            .map(|e| e.identity.dedup_key.as_str())
            .collect()
    }

    fn reasons(skipped: &[SkippedUrl]) -> Vec<(&str, SkipReason)> {
        skipped.iter().map(|s| (s.url.as_str(), s.reason)).collect()
    }

    #[tokio::test]
    async fn links_become_depth_one_entries_with_skip_reasons() {
        let plan = plan(|r| r.allow_external_links = true);
        let (mut frontier, entry) = seeded(&plan).await;
        let links = links(&[
            "https://example.com/docs/a#section",
            "https://example.com/docs/a",
            "https://example.com/docs/",
            "https://example.com/blog",
            "https://other.org/page",
            "https://other.org/",
            "https://other.org/#top",
            "mailto:x@example.com",
            "not a url",
        ]);
        let step = plan_page(&plan, &page(&entry, &links));
        assert_eq!(step.verdict, PageVerdict::Accepted { external: false });
        assert_eq!(
            keys(&step.candidates),
            ["https://example.com/docs/a", "https://other.org/page"]
        );
        assert!(
            step.candidates
                .iter()
                .all(|c| c.depth == 1 && c.source == Source::Link)
        );
        assert_eq!(
            step.candidates
                .iter()
                .map(|c| c.external)
                .collect::<Vec<_>>(),
            [false, true]
        );
        assert_eq!(step.candidates[0].discovered_from.as_deref(), Some(START));
        assert_eq!(
            reasons(&step.skipped),
            [
                ("https://example.com/blog", SkipReason::OutsideStartPath),
                ("https://other.org/", SkipReason::ExternalHomepage),
                ("mailto:x@example.com", SkipReason::NotHttp),
                ("not a url", SkipReason::NotHttp),
            ]
        );
        let outcome = apply_page(&mut frontier, &entry, step).await.unwrap();
        assert_eq!(outcome.enqueued.len(), 2);
        assert_eq!(
            outcome.errors,
            [CrawlErrorRecord {
                url: "https://other.org/".into(),
                code: EXTERNAL_LINK.into(),
                error: "Skipped: links to an external site's homepage are not followed".into(),
            }]
        );
        let counts = frontier.counts().await.unwrap();
        assert_eq!((counts.done, counts.pending), (1, 2));
    }

    #[tokio::test]
    async fn links_on_external_pages_are_not_followed() {
        let plan = plan(|r| r.allow_external_links = true);
        let (mut frontier, entry) = seeded(&plan).await;
        let first = links(&["https://other.org/page"]);
        apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &first)),
        )
        .await
        .unwrap();
        let external = frontier.lease().await.unwrap().unwrap();
        assert!(external.external);
        let second = links(&["https://other.org/more", "https://example.com/docs/back"]);
        let step = plan_page(&plan, &page(&external, &second));
        assert_eq!(step.verdict, PageVerdict::Accepted { external: true });
        assert!(step.candidates.is_empty());
        assert_eq!(
            reasons(&step.skipped),
            [
                ("https://other.org/more", SkipReason::BeyondExternalHop),
                (
                    "https://example.com/docs/back",
                    SkipReason::BeyondExternalHop
                ),
            ]
        );
    }

    #[tokio::test]
    async fn depth_limit_stops_link_following_at_the_boundary() {
        let plan = plan(|r| r.max_discovery_depth = Some(1));
        let (mut frontier, entry) = seeded(&plan).await;
        let first = links(&["https://example.com/docs/a"]);
        apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &first)),
        )
        .await
        .unwrap();
        let depth_one = frontier.lease().await.unwrap().unwrap();
        assert_eq!(depth_one.depth, 1);
        let second = links(&["https://example.com/docs/b"]);
        let step = plan_page(&plan, &page(&depth_one, &second));
        assert_eq!(step.verdict, PageVerdict::Accepted { external: false });
        assert_eq!(
            reasons(&step.skipped),
            [("https://example.com/docs/b", SkipReason::TooDeep)]
        );
    }

    #[tokio::test]
    async fn sitemap_only_never_follows_html_links() {
        let plan = plan(|r| r.sitemap = SitemapMode::Only);
        let (_, entry) = seeded(&plan).await;
        let list = links(&["https://example.com/docs/a"]);
        let step = plan_page(&plan, &page(&entry, &list));
        assert!(step.candidates.is_empty());
        assert_eq!(
            reasons(&step.skipped),
            [("https://example.com/docs/a", SkipReason::SitemapOnly)]
        );
    }

    #[tokio::test]
    async fn limit_and_duplicates_are_reported_by_the_frontier() {
        let plan = plan(|r| r.limit = 2);
        let (mut frontier, entry) = seeded(&plan).await;
        let list = links(&["https://example.com/docs/a", "https://example.com/docs/b"]);
        let outcome = apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &list)),
        )
        .await
        .unwrap();
        assert_eq!(keys(&outcome.enqueued), ["https://example.com/docs/a"]);
        assert_eq!(
            reasons(&outcome.skipped),
            [("https://example.com/docs/b", SkipReason::LimitReached)]
        );
        let next = frontier.lease().await.unwrap().unwrap();
        let outcome = apply_page(&mut frontier, &next, plan_page(&plan, &page(&next, &list)))
            .await
            .unwrap();
        assert!(outcome.enqueued.is_empty());
        // `a` is the page itself (dropped silently); `b` is still over the limit.
        assert_eq!(
            reasons(&outcome.skipped),
            [("https://example.com/docs/b", SkipReason::LimitReached)]
        );
    }

    #[tokio::test]
    async fn redirect_within_scope_aliases_every_hop() {
        let plan = plan(|_| {});
        let (mut frontier, entry) = seeded(&plan).await;
        let list = links(&[
            "https://example.com/docs/old",
            "https://example.com/docs/new/",
        ]);
        apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &list)),
        )
        .await
        .unwrap();
        let old = frontier.lease().await.unwrap().unwrap();
        let hops = [
            Url::parse("https://example.com/docs/hop").unwrap(),
            Url::parse("https://example.com/docs/new/").unwrap(),
        ];
        let step = plan_page(
            &plan,
            &FetchedPage {
                entry: &old,
                final_url: &hops[1],
                redirects: &hops,
                status: 200,
                links: &[],
                canonical: None,
            },
        );
        assert_eq!(
            step.final_key.as_deref(),
            Some("https://example.com/docs/new/")
        );
        assert_eq!(step.aliases, ["https://example.com/docs/hop"]);
        // `/docs/new/` is already a pending entry: this fetch is the duplicate, the pending
        // entry stays the one result.
        let outcome = apply_page(&mut frontier, &old, step).await.unwrap();
        assert_eq!(
            outcome.verdict,
            PageVerdict::Rejected(SkipReason::Duplicate)
        );
        let new = frontier.lease().await.unwrap().unwrap();
        assert_eq!(new.identity.dedup_key, "https://example.com/docs/new/");
    }

    #[tokio::test]
    async fn observed_redirect_makes_slash_variants_one_page() {
        let plan = plan(|_| {});
        let (mut frontier, entry) = seeded(&plan).await;
        let list = links(&["https://example.com/docs/page"]);
        apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &list)),
        )
        .await
        .unwrap();
        let leased = frontier.lease().await.unwrap().unwrap();
        let hops = [Url::parse("https://example.com/docs/page/").unwrap()];
        let again = links(&[
            "https://example.com/docs/page/",
            "https://example.com/docs/page",
        ]);
        let step = plan_page(
            &plan,
            &FetchedPage {
                entry: &leased,
                final_url: &hops[0],
                redirects: &hops,
                status: 200,
                links: &again,
                canonical: None,
            },
        );
        // Self-links under either spelling are not candidates.
        assert!(step.candidates.is_empty());
        let outcome = apply_page(&mut frontier, &leased, step.clone())
            .await
            .unwrap();
        assert_eq!(outcome.verdict, PageVerdict::Accepted { external: false });
        // The redirect target is now known: a later link to it is a duplicate, not a fetch.
        let key = "https://example.com/docs/page/";
        assert_eq!(
            frontier
                .record_alias(key, &leased.identity.dedup_key)
                .await
                .unwrap(),
            AliasOutcome::Existing
        );
        let counts = frontier.counts().await.unwrap();
        assert_eq!((counts.pending, counts.aliases), (0, 1));
    }

    #[tokio::test]
    async fn redirect_out_of_scope_rejects_the_page() {
        let plan = plan(|r| r.allow_external_links = true);
        let (mut frontier, entry) = seeded(&plan).await;
        let list = links(&[
            "https://example.com/docs/to-blog",
            "https://example.com/docs/to-home",
            "https://example.com/docs/to-ext",
        ]);
        apply_page(
            &mut frontier,
            &entry,
            plan_page(&plan, &page(&entry, &list)),
        )
        .await
        .unwrap();
        let cases = [
            (
                "https://example.com/blog",
                PageVerdict::Rejected(SkipReason::OutsideStartPath),
                0,
            ),
            (
                "https://other.org/",
                PageVerdict::Rejected(SkipReason::ExternalHomepage),
                1,
            ),
            (
                "https://other.org/landing",
                PageVerdict::Accepted { external: true },
                0,
            ),
        ];
        for (target, verdict, errors) in cases {
            let leased = frontier.lease().await.unwrap().unwrap();
            let hops = [Url::parse(target).unwrap()];
            let found = links(&["https://example.com/docs/found-on-redirected-page"]);
            let step = plan_page(
                &plan,
                &FetchedPage {
                    entry: &leased,
                    final_url: &hops[0],
                    redirects: &hops,
                    status: 200,
                    links: &found,
                    canonical: None,
                },
            );
            assert_eq!(step.verdict, verdict, "{target}");
            // Neither a rejected page nor an external one contributes links.
            assert!(step.candidates.is_empty(), "{target}");
            let outcome = apply_page(&mut frontier, &leased, step).await.unwrap();
            assert_eq!(outcome.errors.len(), errors, "{target}");
            if errors == 1 {
                assert_eq!(outcome.errors[0].code, EXTERNAL_LINK);
                assert_eq!(outcome.errors[0].url, target);
            }
        }
        assert!(frontier.counts().await.unwrap().is_drained());
    }

    #[tokio::test]
    async fn start_redirect_rebases_the_crawl() {
        let plan = plan(|_| {});
        let (mut frontier, entry) = seeded(&plan).await;
        let hops = [Url::parse("https://www.example.org/en/docs/").unwrap()];
        let list = links(&[
            "https://www.example.org/en/docs/a",
            "https://www.example.org/en/other",
            "https://example.com/docs/b",
        ]);
        let step = plan_page(
            &plan,
            &FetchedPage {
                entry: &entry,
                final_url: &hops[0],
                redirects: &hops,
                status: 200,
                links: &list,
                canonical: None,
            },
        );
        assert_eq!(step.verdict, PageVerdict::Accepted { external: false });
        assert_eq!(step.rebase.as_ref(), Some(&hops[0]));
        assert_eq!(
            keys(&step.candidates),
            ["https://www.example.org/en/docs/a"]
        );
        assert_eq!(
            reasons(&step.skipped),
            [
                (
                    "https://www.example.org/en/other",
                    SkipReason::OutsideStartPath
                ),
                ("https://example.com/docs/b", SkipReason::External),
            ]
        );
        let outcome = apply_page(&mut frontier, &entry, step).await.unwrap();
        let rebased = plan.rebased(outcome.rebase.as_ref().unwrap());
        assert_eq!(
            rebased.scope.start().as_str(),
            "https://www.example.org/en/docs/"
        );
        // The request's patterns still apply to the redirected start page.
        let excluded = self::plan(|r| r.exclude_paths = vec!["^/en/".into()]);
        let (_, entry) = seeded(&excluded).await;
        let step = plan_page(
            &excluded,
            &FetchedPage {
                entry: &entry,
                final_url: &hops[0],
                redirects: &hops,
                status: 200,
                links: &[],
                canonical: None,
            },
        );
        assert_eq!(step.verdict, PageVerdict::Rejected(SkipReason::Excluded));
    }

    #[tokio::test]
    async fn canonical_is_dedup_evidence_only_when_same_host_and_in_scope() {
        let plan = plan(|r| r.allow_external_links = true);
        let (mut frontier, entry) = seeded(&plan).await;
        let with = |canonical: &'static str| FetchedPage {
            canonical: Some(canonical),
            ..page(&entry, &[])
        };
        assert_eq!(
            plan_page(&plan, &with("/docs/canonical")).aliases,
            ["https://example.com/docs/canonical"]
        );
        // Out of scope, another host, or the page itself: no alias.
        for canonical in [
            "/blog/elsewhere",
            "https://other.org/docs/canonical",
            "https://sub.example.com/docs/canonical",
            "/docs/",
            "/docs/#top",
        ] {
            assert!(
                plan_page(&plan, &with(canonical)).aliases.is_empty(),
                "{canonical}"
            );
        }
        // An error page's canonical link proves nothing.
        let error_page = FetchedPage {
            status: 404,
            ..with("/docs/canonical")
        };
        assert!(plan_page(&plan, &error_page).aliases.is_empty());
        // The alias suppresses a later fetch of the canonical URL; it never enqueues one.
        let step = plan_page(&plan, &with("/docs/canonical"));
        apply_page(&mut frontier, &entry, step).await.unwrap();
        let counts = frontier.counts().await.unwrap();
        assert_eq!((counts.pending, counts.aliases), (0, 1));
    }

    #[tokio::test]
    async fn apply_page_is_idempotent_until_completion() {
        let plan = plan(|_| {});
        let (mut frontier, entry) = seeded(&plan).await;
        let hops = [Url::parse("https://example.com/docs/index.html").unwrap()];
        let list = links(&["https://example.com/docs/a"]);
        let step = plan_page(
            &plan,
            &FetchedPage {
                entry: &entry,
                final_url: &hops[0],
                redirects: &hops,
                status: 200,
                links: &list,
                canonical: None,
            },
        );
        let first = apply_page(&mut frontier, &entry, step.clone())
            .await
            .unwrap();
        assert_eq!(first.verdict, PageVerdict::Accepted { external: false });
        let before = frontier.snapshot();
        // A replay (e.g. after a crash between the store write and the lease update) finds
        // its own alias and its own enqueues; only the already-done completion is refused.
        let replay = apply_page(&mut frontier, &entry, step).await;
        assert_eq!(replay.unwrap_err().code, ErrorCode::Conflict);
        assert_eq!(frontier.snapshot(), before);
    }

    #[tokio::test]
    async fn failures_are_classified_and_retried_within_the_attempt_budget() {
        let plan = plan(|_| {});
        let (mut frontier, entry) = seeded(&plan).await;
        let timeout = FcError::new(ErrorCode::RequestTimeout, "Request timed out after 50 ms");
        let decision = classify_failure(&entry, &timeout, 2);
        assert_eq!(
            (decision.class, decision.retry),
            (FailureClass::Timeout, true)
        );
        assert_eq!(
            apply_failure(&mut frontier, &entry, decision)
                .await
                .unwrap(),
            None
        );
        let second = frontier.lease().await.unwrap().unwrap();
        assert_eq!(second.attempts, 2);
        let decision = classify_failure(&second, &timeout, 2);
        assert!(!decision.retry);
        let record = apply_failure(&mut frontier, &second, decision)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record,
            CrawlErrorRecord {
                url: START.into(),
                code: "SCRAPE_TIMEOUT".into(),
                error: "Request timed out after 50 ms".into(),
            }
        );
        assert_eq!(frontier.counts().await.unwrap().failed, 1);

        let class = |code| classify_failure(&entry, &FcError::new(code, "x"), 5);
        for (code, expected, retry) in [
            (ErrorCode::BadGateway, FailureClass::Network, true),
            (ErrorCode::GatewayTimeout, FailureClass::Timeout, true),
            (ErrorCode::RateLimited, FailureClass::RateLimited, true),
            (
                ErrorCode::ServiceUnavailable,
                FailureClass::Unavailable,
                true,
            ),
            (ErrorCode::UrlBlocked, FailureClass::Blocked, false),
            (ErrorCode::RobotsBlocked, FailureClass::Robots, false),
            (ErrorCode::PayloadTooLarge, FailureClass::TooLarge, false),
            (ErrorCode::InvalidUrl, FailureClass::Invalid, false),
            (ErrorCode::Internal, FailureClass::Other, false),
            // Cancellation is not a page failure: the entry is released for a resume.
            (ErrorCode::Conflict, FailureClass::Cancelled, true),
        ] {
            let d = class(code);
            assert_eq!((d.class, d.retry), (expected, retry), "{code:?}");
        }
        let blocked = robots_blocked(&entry);
        assert_eq!(
            (blocked.class, blocked.retry),
            (FailureClass::Robots, false)
        );
        assert_eq!(blocked.record.code, "ROBOTS_BLOCKED");
    }
}
