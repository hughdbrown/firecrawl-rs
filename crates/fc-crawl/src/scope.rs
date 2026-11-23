//! Crawl scope: a pure decision over one candidate URL (`PROMPT.md` §2.3, §2.15.3).
//!
//! # Rules, in the order they are applied
//!
//! 1. Only `http(s)` URLs are candidates.
//! 2. Links found on a page that was itself reached as an external link are never followed
//!    (`allowExternalLinks` is one hop).
//! 3. `maxDiscoveryDepth`: the start URL and sitemap URLs are depth 0, a link is one deeper
//!    than the page it was found on, and a candidate deeper than the maximum is skipped (so
//!    pages *at* the maximum are fetched but their links are not followed).
//! 4. Site class, relative to the start URL:
//!    - **same site**: same host (a leading `www.` and the scheme are ignored) and same
//!      explicit port;
//!    - **subdomain**: a different host under the same registrable domain (public-suffix
//!      list), same explicit port. Followed with `allowSubdomains`;
//!    - **external**: anything else, and subdomains when `allowSubdomains` is off. Followed
//!      one hop with `allowExternalLinks`, except an external *homepage* (path `/`, no
//!      query), which is skipped and reported with the `EXTERNAL_LINK` code. Sitemap entries
//!      never count as external links.
//! 5. Same-site and subdomain URLs must be *children of the start path* (segment-aware:
//!    `/docs/start` covers `/docs/start` and `/docs/start/...`, not `/docs/startup`) unless
//!    `crawlEntireDomain` (v1 `allowBackwardLinks`) is set. The start URL itself is exempt.
//! 6. `excludePaths`, then `includePaths` (unanchored Rust regexes, matched against the
//!    pathname, or against the full fetch URL with `regexOnFullURL`). The start URL is checked
//!    too, as documented.
//!
//! Redirects are judged by the same function with [`Source::Redirect`]: the *final* URL of a
//! page must itself be in scope, so a redirect never grants scope the link would not have had.
//!
//! Evidence for each rule is the pinned `features-crawl.mdx` ("What the crawler is scoped to
//! reach", "External links") and the `POST /crawl` field descriptions in `v2-openapi.json`.

use fc_core::jobs::CrawlRequest;
use fc_core::{FcError, FcResult};
use regex::{RegexSet, RegexSetBuilder};
use url::{Host, Url};

use crate::identity::{fetch_url, is_http, strip_www};

/// Limits on untrusted path patterns (the documented contract limits).
pub const MAX_PATTERNS_PER_FIELD: usize = 1000;
/// Combined `includePaths` + `excludePaths` pattern count.
pub const MAX_PATTERNS_TOTAL: usize = 1000;
/// Characters per pattern.
pub const MAX_PATTERN_CHARS: usize = 2000;
/// Combined characters over both fields.
pub const MAX_PATTERN_CHARS_TOTAL: usize = 100_000;
/// Compiled-program budget for each field's pattern set (bytes). Rust regexes match in linear
/// time; this bounds the memory a hostile pattern list can make us allocate.
pub const REGEX_SIZE_LIMIT: usize = 8 * 1024 * 1024;
/// Lazy-DFA cache budget for each field's pattern set (bytes).
pub const REGEX_DFA_SIZE_LIMIT: usize = 8 * 1024 * 1024;
/// Maximum nesting depth of a pattern's syntax tree.
pub const REGEX_NEST_LIMIT: u32 = 64;

/// How a candidate URL was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The crawl's start URL.
    Start,
    /// Listed in a sitemap.
    Sitemap,
    /// A document link on a fetched page.
    Link,
    /// The final URL of a fetched page whose request was redirected.
    Redirect,
}

/// Why a URL is not crawled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// Not an `http(s)` URL (or unparseable).
    NotHttp,
    /// Off-site and `allowExternalLinks` is off.
    External,
    /// An external site's homepage; reported with the `EXTERNAL_LINK` error code.
    ExternalHomepage,
    /// Found on an external page (external links are followed one hop only).
    BeyondExternalHop,
    /// A subdomain, with neither `allowSubdomains` nor `allowExternalLinks`.
    Subdomain,
    /// Same site but not a child of the start path, and `crawlEntireDomain` is off.
    OutsideStartPath,
    /// Matched an `excludePaths` pattern.
    Excluded,
    /// `includePaths` is set and none matched.
    NotIncluded,
    /// Deeper than `maxDiscoveryDepth`.
    TooDeep,
    /// `sitemap: only` — links found in HTML are not followed.
    SitemapOnly,
    /// Already known to the frontier under the same dedup key.
    Duplicate,
    /// The crawl `limit` (or the operator's `max_crawl_limit`) is reached.
    LimitReached,
    /// The operator's `max_frontier_urls` budget is exhausted.
    FrontierFull,
    /// Disallowed by robots.txt.
    RobotsDisallowed,
}

impl SkipReason {
    /// Stable identifier for logs and error records.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotHttp => "not_http",
            Self::External => "external",
            Self::ExternalHomepage => "external_homepage",
            Self::BeyondExternalHop => "beyond_external_hop",
            Self::Subdomain => "subdomain",
            Self::OutsideStartPath => "outside_start_path",
            Self::Excluded => "excluded",
            Self::NotIncluded => "not_included",
            Self::TooDeep => "too_deep",
            Self::SitemapOnly => "sitemap_only",
            Self::Duplicate => "duplicate",
            Self::LimitReached => "limit_reached",
            Self::FrontierFull => "frontier_full",
            Self::RobotsDisallowed => "robots_disallowed",
        }
    }

    /// The code shown in `GET /crawl/{id}/errors` when a skip is reported there.
    /// Only intentionally skipped external homepages and robots blocks are reported.
    #[must_use]
    pub fn error_code(self) -> Option<&'static str> {
        match self {
            Self::ExternalHomepage => Some(EXTERNAL_LINK),
            Self::RobotsDisallowed => Some(fc_core::ErrorCode::RobotsBlocked.as_str()),
            _ => None,
        }
    }
}

/// Error code for skipped external homepages (`features-crawl.mdx`, "External links").
pub const EXTERNAL_LINK: &str = "EXTERNAL_LINK";

/// The scope verdict for one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Crawl it. `external` marks a one-hop external page whose links are not followed.
    Allow { external: bool },
    /// Do not crawl it.
    Skip(SkipReason),
}

impl Decision {
    /// Whether the candidate may be crawled.
    #[must_use]
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allow { .. })
    }
}

/// One URL to judge.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub url: &'a Url,
    /// Discovery depth the URL would have.
    pub depth: u32,
    pub source: Source,
    /// For [`Source::Link`]: the page the link was found on is an external (one-hop) page.
    pub parent_external: bool,
}

/// Relationship of a URL's site to the crawl's start site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteClass {
    Same,
    Subdomain,
    External,
}

/// Scope options in domain terms (see [`ScopeOptions::from_request`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopeOptions {
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
    pub regex_on_full_url: bool,
    pub max_discovery_depth: Option<u32>,
    /// `crawlEntireDomain` (v1 `allowBackwardLinks`).
    pub crawl_entire_domain: bool,
    pub allow_subdomains: bool,
    pub allow_external_links: bool,
}

impl ScopeOptions {
    /// The scope-relevant fields of a crawl request.
    #[must_use]
    pub fn from_request(req: &CrawlRequest) -> Self {
        Self {
            include_paths: req.include_paths.clone(),
            exclude_paths: req.exclude_paths.clone(),
            regex_on_full_url: req.regex_on_full_url,
            max_discovery_depth: req.max_discovery_depth,
            crawl_entire_domain: req.crawl_entire_domain,
            allow_subdomains: req.allow_subdomains,
            allow_external_links: req.allow_external_links,
        }
    }
}

/// A compiled, immutable crawl scope. Cheap to query; holds no mutable state.
#[derive(Debug, Clone)]
pub struct CrawlScope {
    start: Url,
    /// Start path without a trailing slash (`""` for the root).
    base_path: String,
    include: Option<RegexSet>,
    exclude: Option<RegexSet>,
    options: ScopeOptions,
}

fn compile(field: &str, patterns: &[String]) -> FcResult<Option<RegexSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    if patterns.len() > MAX_PATTERNS_PER_FIELD {
        return Err(FcError::bad_request(format!(
            "{field} accepts at most {MAX_PATTERNS_PER_FIELD} patterns"
        )));
    }
    let build = |subset: &[String]| {
        RegexSetBuilder::new(subset)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
            .nest_limit(REGEX_NEST_LIMIT)
            .build()
    };
    for (index, pattern) in patterns.iter().enumerate() {
        if pattern.chars().count() > MAX_PATTERN_CHARS {
            return Err(FcError::bad_request(format!(
                "{field}[{index}] is longer than {MAX_PATTERN_CHARS} characters"
            )));
        }
    }
    match build(patterns) {
        Ok(set) => Ok(Some(set)),
        Err(set_error) => {
            // Name the offending pattern when a single one is at fault.
            for (index, pattern) in patterns.iter().enumerate() {
                if let Err(e) = build(std::slice::from_ref(pattern)) {
                    return Err(FcError::bad_request(format!(
                        "{field}[{index}] is not a valid regex: {}",
                        first_line(&e.to_string())
                    )));
                }
            }
            Err(FcError::bad_request(format!(
                "{field} patterns are too complex together: {}",
                first_line(&set_error.to_string())
            )))
        }
    }
}

/// Regex errors are multi-line and echo the pattern; keep the message compact.
fn first_line(message: &str) -> String {
    let line = message
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(message)
        .trim();
    line.chars().take(200).collect()
}

/// Registrable domain of a host name, when the public-suffix list yields one.
fn registrable(host: &str) -> Option<&str> {
    psl::domain_str(host)
}

impl CrawlScope {
    /// Compile a scope for a crawl starting at `start`.
    ///
    /// # Errors
    /// `BAD_REQUEST` for a non-`http(s)` start URL, a pattern that does not compile, or
    /// patterns beyond the documented count/length/complexity limits.
    pub fn new(start: &Url, options: ScopeOptions) -> FcResult<Self> {
        if !is_http(start) {
            return Err(FcError::bad_request("the crawl url must be http or https"));
        }
        let total = options.include_paths.len() + options.exclude_paths.len();
        if total > MAX_PATTERNS_TOTAL {
            return Err(FcError::bad_request(format!(
                "includePaths and excludePaths together accept at most {MAX_PATTERNS_TOTAL} patterns"
            )));
        }
        let chars: usize = options
            .include_paths
            .iter()
            .chain(&options.exclude_paths)
            .map(|p| p.chars().count())
            .sum();
        if chars > MAX_PATTERN_CHARS_TOTAL {
            return Err(FcError::bad_request(format!(
                "includePaths and excludePaths together accept at most {MAX_PATTERN_CHARS_TOTAL} characters"
            )));
        }
        let include = compile("includePaths", &options.include_paths)?;
        let exclude = compile("excludePaths", &options.exclude_paths)?;
        let start = fetch_url(start);
        let base_path = start.path().trim_end_matches('/').to_string();
        Ok(Self {
            start,
            base_path,
            include,
            exclude,
            options,
        })
    }

    /// Compile the scope of a crawl request.
    ///
    /// # Errors
    /// See [`CrawlScope::new`].
    pub fn from_request(req: &CrawlRequest) -> FcResult<Self> {
        Self::new(&req.url, ScopeOptions::from_request(req))
    }

    /// The same options re-anchored on `start`. Used when the start URL itself redirects:
    /// the caller asked for that page, so the crawl continues from where it actually lives.
    /// The runner persists the new start URL and rebuilds the scope from it on restart.
    #[must_use]
    pub fn rebased(&self, start: &Url) -> Self {
        let start = fetch_url(start);
        Self {
            base_path: start.path().trim_end_matches('/').to_string(),
            start,
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            options: self.options.clone(),
        }
    }

    /// The (fragment-free) start URL the scope is anchored on.
    #[must_use]
    pub fn start(&self) -> &Url {
        &self.start
    }

    /// The options the scope was compiled from.
    #[must_use]
    pub fn options(&self) -> &ScopeOptions {
        &self.options
    }

    /// How `url`'s site relates to the start site.
    #[must_use]
    pub fn site_class(&self, url: &Url) -> SiteClass {
        site_class(&self.start, url)
    }

    /// Whether `path` is the start path or below it (segment-aware).
    #[must_use]
    pub fn is_child_path(&self, path: &str) -> bool {
        match path.strip_prefix(self.base_path.as_str()) {
            Some(rest) => rest.is_empty() || rest.starts_with('/'),
            None => false,
        }
    }

    fn pattern_haystack<'a>(&self, url: &'a Url) -> &'a str {
        if self.options.regex_on_full_url {
            url.as_str()
        } else {
            url.path()
        }
    }

    /// Judge one candidate. Pure: depends only on the scope and the candidate.
    #[must_use]
    pub fn decide(&self, candidate: &Candidate<'_>) -> Decision {
        let url = candidate.url;
        if !is_http(url) {
            return Decision::Skip(SkipReason::NotHttp);
        }
        if candidate.source == Source::Link && candidate.parent_external {
            return Decision::Skip(SkipReason::BeyondExternalHop);
        }
        if let Some(max) = self.options.max_discovery_depth
            && candidate.depth > max
        {
            return Decision::Skip(SkipReason::TooDeep);
        }
        let external = match self.site_class(url) {
            SiteClass::Same => false,
            SiteClass::Subdomain if self.options.allow_subdomains => false,
            class => {
                let followable = self.options.allow_external_links
                    && matches!(candidate.source, Source::Link | Source::Redirect);
                if !followable {
                    return Decision::Skip(if class == SiteClass::Subdomain {
                        SkipReason::Subdomain
                    } else {
                        SkipReason::External
                    });
                }
                if is_homepage(url) {
                    return Decision::Skip(SkipReason::ExternalHomepage);
                }
                true
            }
        };
        if !external
            && !self.options.crawl_entire_domain
            && candidate.source != Source::Start
            && !self.is_child_path(url.path())
        {
            return Decision::Skip(SkipReason::OutsideStartPath);
        }
        // Patterns see the URL we would fetch (no fragment).
        let fetched;
        let subject = if url.fragment().is_some() {
            fetched = fetch_url(url);
            &fetched
        } else {
            url
        };
        let haystack = self.pattern_haystack(subject);
        if let Some(exclude) = &self.exclude
            && exclude.is_match(haystack)
        {
            return Decision::Skip(SkipReason::Excluded);
        }
        if let Some(include) = &self.include
            && !include.is_match(haystack)
        {
            return Decision::Skip(SkipReason::NotIncluded);
        }
        Decision::Allow { external }
    }
}

/// A root URL with no path and no query.
#[must_use]
pub fn is_homepage(url: &Url) -> bool {
    matches!(url.path(), "" | "/") && url.query().is_none_or(str::is_empty)
}

/// Classify `url`'s site relative to `start` (see the module docs for the definitions).
#[must_use]
pub fn site_class(start: &Url, url: &Url) -> SiteClass {
    // `Url::port` is `None` for a scheme's default port, so http/https variants of a site on
    // its default ports compare equal while distinct explicit ports do not.
    if start.port() != url.port() {
        return SiteClass::External;
    }
    match (start.host(), url.host()) {
        (Some(Host::Domain(a)), Some(Host::Domain(b))) => {
            let (a, b) = (strip_www(a), strip_www(b));
            if a == b {
                return SiteClass::Same;
            }
            let related = match (registrable(a), registrable(b)) {
                (Some(ra), Some(rb)) => ra == rb,
                // No public-suffix answer (e.g. single-label hosts): fall back to a strict
                // label-suffix relationship with the start host.
                _ => b.strip_suffix(a).is_some_and(|head| head.ends_with('.')),
            };
            if related {
                SiteClass::Subdomain
            } else {
                SiteClass::External
            }
        }
        (Some(a), Some(b)) if a == b => SiteClass::Same,
        _ => SiteClass::External,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "https://example.com/docs/start";

    fn scope(configure: impl FnOnce(&mut ScopeOptions)) -> CrawlScope {
        let mut options = ScopeOptions::default();
        configure(&mut options);
        CrawlScope::new(&Url::parse(START).unwrap(), options).unwrap()
    }

    fn link(scope: &CrawlScope, target: &str) -> Decision {
        decide_as(scope, target, Source::Link)
    }

    fn decide_as(scope: &CrawlScope, target: &str, source: Source) -> Decision {
        let url = Url::parse(START).unwrap().join(target).unwrap();
        scope.decide(&Candidate {
            url: &url,
            depth: 1,
            source,
            parent_external: false,
        })
    }

    const OK: Decision = Decision::Allow { external: false };
    const EXT: Decision = Decision::Allow { external: true };
    const fn no(reason: SkipReason) -> Decision {
        Decision::Skip(reason)
    }

    /// Truth-table targets, in column order.
    const TARGETS: [&str; 9] = [
        "/docs/start/child",
        "/docs/other",
        "/docs",
        "/documentation",
        "/docs/startup",
        "/blog",
        "https://sub.example.com/docs",
        "https://other.org/x",
        "https://other.org/",
    ];

    struct Row {
        name: &'static str,
        configure: fn(&mut ScopeOptions),
        expected: [Decision; 9],
    }

    use SkipReason::{
        Excluded, External, ExternalHomepage, NotIncluded, OutsideStartPath, Subdomain,
    };

    /// The §2.15.3 scope truth table: start `https://example.com/docs/start`, one row per
    /// option combination, one column per target.
    fn truth_table() -> Vec<Row> {
        let path = no(OutsideStartPath);
        vec![
            Row {
                name: "default (children of the start path only)",
                configure: |_| {},
                expected: [
                    OK,
                    path,
                    path,
                    path,
                    path,
                    path,
                    no(Subdomain),
                    no(External),
                    no(External),
                ],
            },
            Row {
                name: "crawlEntireDomain",
                configure: |o| o.crawl_entire_domain = true,
                expected: [
                    OK,
                    OK,
                    OK,
                    OK,
                    OK,
                    OK,
                    no(Subdomain),
                    no(External),
                    no(External),
                ],
            },
            Row {
                name: "allowSubdomains (start-path rule still applies)",
                configure: |o| o.allow_subdomains = true,
                expected: [
                    OK,
                    path,
                    path,
                    path,
                    path,
                    path,
                    path,
                    no(External),
                    no(External),
                ],
            },
            Row {
                name: "allowExternalLinks (one hop; subdomains count as external)",
                configure: |o| o.allow_external_links = true,
                expected: [
                    OK,
                    path,
                    path,
                    path,
                    path,
                    path,
                    EXT,
                    EXT,
                    no(ExternalHomepage),
                ],
            },
            Row {
                name: "crawlEntireDomain + allowSubdomains",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                },
                expected: [OK, OK, OK, OK, OK, OK, OK, no(External), no(External)],
            },
            Row {
                name: "crawlEntireDomain + allowExternalLinks",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_external_links = true;
                },
                expected: [OK, OK, OK, OK, OK, OK, EXT, EXT, no(ExternalHomepage)],
            },
            Row {
                name: "allowSubdomains + allowExternalLinks",
                configure: |o| {
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                },
                expected: [
                    OK,
                    path,
                    path,
                    path,
                    path,
                    path,
                    path,
                    EXT,
                    no(ExternalHomepage),
                ],
            },
            Row {
                name: "crawlEntireDomain + allowSubdomains + allowExternalLinks",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                },
                expected: [OK, OK, OK, OK, OK, OK, OK, EXT, no(ExternalHomepage)],
            },
            Row {
                name: "includePaths on the pathname (unanchored)",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                    o.include_paths = vec!["^/docs".into()];
                },
                // `^/docs` also matches `/docs/startup`: patterns are regexes, not
                // segment-aware prefixes.
                expected: [
                    OK,
                    OK,
                    OK,
                    no(NotIncluded),
                    OK,
                    no(NotIncluded),
                    OK,
                    no(NotIncluded),
                    no(ExternalHomepage),
                ],
            },
            Row {
                name: "includePaths never widens the default scope",
                configure: |o| o.include_paths = vec!["blog|docs".into()],
                expected: [
                    OK,
                    path,
                    path,
                    path,
                    path,
                    path,
                    no(Subdomain),
                    no(External),
                    no(External),
                ],
            },
            Row {
                name: "excludePaths on the pathname",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_external_links = true;
                    o.exclude_paths = vec!["^/docs/(start/|other$)".into(), "^/x$".into()];
                },
                expected: [
                    no(Excluded),
                    no(Excluded),
                    OK,
                    OK,
                    OK,
                    OK,
                    EXT,
                    no(Excluded),
                    no(ExternalHomepage),
                ],
            },
            Row {
                name: "host patterns do not match the pathname",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                    o.exclude_paths = vec!["sub\\.example\\.com".into(), "other\\.org".into()];
                },
                expected: [OK, OK, OK, OK, OK, OK, OK, EXT, no(ExternalHomepage)],
            },
            Row {
                name: "excludePaths with regexOnFullURL matches hosts",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                    o.regex_on_full_url = true;
                    o.exclude_paths = vec!["sub\\.example\\.com".into(), "other\\.org".into()];
                },
                expected: [
                    OK,
                    OK,
                    OK,
                    OK,
                    OK,
                    OK,
                    no(Excluded),
                    no(Excluded),
                    no(ExternalHomepage),
                ],
            },
            Row {
                name: "includePaths with regexOnFullURL",
                configure: |o| {
                    o.crawl_entire_domain = true;
                    o.allow_subdomains = true;
                    o.allow_external_links = true;
                    o.regex_on_full_url = true;
                    o.include_paths = vec!["^https://(sub\\.)?example\\.com/docs(/|$)".into()];
                },
                expected: [
                    OK,
                    OK,
                    OK,
                    no(NotIncluded),
                    OK,
                    no(NotIncluded),
                    OK,
                    no(NotIncluded),
                    no(ExternalHomepage),
                ],
            },
        ]
    }

    #[test]
    fn scope_truth_table_for_links() {
        for row in truth_table() {
            let scope = scope(row.configure);
            for (target, expected) in TARGETS.iter().zip(row.expected) {
                assert_eq!(link(&scope, target), expected, "[{}] {target}", row.name);
            }
        }
    }

    /// A redirect that crosses a boundary gets exactly the verdict a link to its final URL
    /// would get: redirects never widen scope, and a redirect to an external homepage is
    /// skipped with `EXTERNAL_LINK` like a link to it.
    #[test]
    fn scope_truth_table_for_redirects() {
        for row in truth_table() {
            let scope = scope(row.configure);
            for (target, expected) in TARGETS.iter().zip(row.expected) {
                assert_eq!(
                    decide_as(&scope, target, Source::Redirect),
                    expected,
                    "[{}] redirect to {target}",
                    row.name
                );
            }
        }
    }

    /// Sitemap entries obey the same table, except that they are never "external links":
    /// off-site entries are dropped even with `allowExternalLinks`.
    #[test]
    fn scope_truth_table_for_sitemap_entries() {
        for row in truth_table() {
            let scope = scope(row.configure);
            for (target, expected) in TARGETS.iter().zip(row.expected) {
                let url = Url::parse(START).unwrap().join(target).unwrap();
                let expected = match scope.site_class(&url) {
                    SiteClass::External => no(External),
                    SiteClass::Subdomain if !scope.options().allow_subdomains => no(Subdomain),
                    _ => expected,
                };
                assert_eq!(
                    decide_as(&scope, target, Source::Sitemap),
                    expected,
                    "[{}] sitemap entry {target}",
                    row.name
                );
            }
        }
    }

    #[test]
    fn start_url_is_in_scope_but_still_checked_against_patterns() {
        let start = Url::parse(START).unwrap();
        let candidate = Candidate {
            url: &start,
            depth: 0,
            source: Source::Start,
            parent_external: false,
        };
        assert_eq!(scope(|_| {}).decide(&candidate), OK);
        assert_eq!(
            scope(|o| o.include_paths = vec!["^/blog".into()]).decide(&candidate),
            no(NotIncluded)
        );
        assert_eq!(
            scope(|o| o.exclude_paths = vec!["start$".into()]).decide(&candidate),
            no(Excluded)
        );
    }

    #[test]
    fn root_start_makes_every_same_site_path_a_child() {
        let scope = CrawlScope::new(
            &Url::parse("https://example.com/").unwrap(),
            ScopeOptions::default(),
        )
        .unwrap();
        for target in [
            "/",
            "/a",
            "/a/b?x=1",
            "https://www.example.com/a",
            "http://example.com/a",
        ] {
            assert_eq!(link(&scope, target), OK, "{target}");
        }
        assert_eq!(link(&scope, "https://example.com:8443/a"), no(External));
    }

    #[test]
    fn trailing_slash_on_the_start_path_does_not_change_its_children() {
        let scope = CrawlScope::new(
            &Url::parse("https://example.com/docs/").unwrap(),
            ScopeOptions::default(),
        )
        .unwrap();
        assert_eq!(link(&scope, "/docs"), OK);
        assert_eq!(link(&scope, "/docs/a/b"), OK);
        assert_eq!(link(&scope, "/documentation"), no(OutsideStartPath));
    }

    #[test]
    fn depth_and_external_hop_limits() {
        let scope = scope(|o| {
            o.max_discovery_depth = Some(1);
            o.allow_external_links = true;
        });
        let url = Url::parse("https://example.com/docs/start/a").unwrap();
        let at = |depth, parent_external| {
            scope.decide(&Candidate {
                url: &url,
                depth,
                source: Source::Link,
                parent_external,
            })
        };
        assert_eq!(at(1, false), OK);
        assert_eq!(at(2, false), no(SkipReason::TooDeep));
        // Even a link back to the start site is not followed from an external page.
        assert_eq!(at(1, true), no(SkipReason::BeyondExternalHop));
    }

    #[test]
    fn non_http_candidates_are_skipped() {
        let scope = scope(|_| {});
        let url = Url::parse("ftp://example.com/docs/start/a").unwrap();
        assert_eq!(
            scope.decide(&Candidate {
                url: &url,
                depth: 1,
                source: Source::Link,
                parent_external: false,
            }),
            no(SkipReason::NotHttp)
        );
    }

    #[test]
    fn site_classes() {
        let class = |a: &str, b: &str| site_class(&Url::parse(a).unwrap(), &Url::parse(b).unwrap());
        use SiteClass::{External, Same, Subdomain};
        assert_eq!(
            class("https://example.com/", "http://www.example.com/x"),
            Same
        );
        assert_eq!(
            class("https://www.example.com/", "https://example.com/x"),
            Same
        );
        assert_eq!(
            class("https://example.com/", "https://a.b.example.com/"),
            Subdomain
        );
        // Siblings under one registrable domain are in the same subdomain family.
        assert_eq!(
            class("https://docs.example.com/", "https://blog.example.com/"),
            Subdomain
        );
        assert_eq!(
            class("https://docs.example.com/", "https://example.com/"),
            Subdomain
        );
        // Public suffixes are not "the main domain".
        assert_eq!(class("https://a.co.uk/", "https://b.co.uk/"), External);
        assert_eq!(
            class("https://a.github.io/", "https://b.github.io/"),
            External
        );
        assert_eq!(
            class("https://example.com/", "https://notexample.com/"),
            External
        );
        assert_eq!(
            class("https://example.com/", "https://example.com.evil.org/"),
            External
        );
        // IP literals have no subdomains; ports distinguish sites.
        assert_eq!(
            class("http://127.0.0.1:8080/", "http://127.0.0.1:8080/x"),
            Same
        );
        assert_eq!(
            class("http://127.0.0.1:8080/", "http://127.0.0.1:8081/x"),
            External
        );
        assert_eq!(class("http://127.0.0.1/", "http://127.0.0.2/"), External);
        assert_eq!(
            class("http://localhost/", "http://api.localhost/"),
            Subdomain
        );
        assert_eq!(class("http://localhost/", "http://notlocalhost/"), External);
    }

    #[test]
    fn rebased_scope_moves_the_anchor_and_keeps_the_options() {
        let scope = scope(|o| o.exclude_paths = vec!["private".into()]);
        let moved = scope.rebased(&Url::parse("https://www.example.org/en/docs/#top").unwrap());
        assert_eq!(moved.start().as_str(), "https://www.example.org/en/docs/");
        let decide = |target: &str| {
            let url = Url::parse(target).unwrap();
            moved.decide(&Candidate {
                url: &url,
                depth: 1,
                source: Source::Link,
                parent_external: false,
            })
        };
        assert_eq!(decide("https://example.org/en/docs/a"), OK);
        assert_eq!(decide("https://example.org/en/docs/private"), no(Excluded));
        assert_eq!(decide("https://example.org/en/other"), no(OutsideStartPath));
        assert_eq!(decide("https://example.com/docs/start/a"), no(External));
    }

    #[test]
    fn untrusted_patterns_are_bounded() {
        let start = Url::parse(START).unwrap();
        let build = |include: Vec<String>, exclude: Vec<String>| {
            CrawlScope::new(
                &start,
                ScopeOptions {
                    include_paths: include,
                    exclude_paths: exclude,
                    ..ScopeOptions::default()
                },
            )
        };
        let message = |r: FcResult<CrawlScope>| {
            let e = r.unwrap_err();
            assert_eq!(e.code, fc_core::ErrorCode::BadRequest);
            e.message
        };
        // Invalid syntax, look-around and backreferences are 400s naming the pattern.
        assert!(message(build(vec!["ok".into(), "(".into()], vec![])).contains("includePaths[1]"));
        assert!(message(build(vec![], vec!["(?=a)".into()])).contains("excludePaths[0]"));
        assert!(message(build(vec!["(a)\\1".into()], vec![])).contains("includePaths[0]"));
        // Length and count limits.
        assert!(message(build(vec!["a".repeat(2001)], vec![])).contains("2000"));
        assert!(build(vec!["a".repeat(2000)], vec![]).is_ok());
        assert!(message(build(vec!["a".into(); 1001], vec![])).contains("1000"));
        assert!(message(build(vec!["a".into(); 600], vec!["b".into(); 401])).contains("together"));
        assert!(
            message(build(
                vec!["a".repeat(2000); 30],
                vec!["b".repeat(2000); 21]
            ))
            .contains("100000")
        );
        // A short pattern that compiles to a huge program is rejected, not allocated.
        assert!(
            message(build(vec!["(\\pL{100}){100}".into()], vec![])).contains("includePaths[0]")
        );
        // Deep nesting is rejected.
        let nested = format!("{}a{}", "(".repeat(200), ")".repeat(200));
        assert!(message(build(vec![nested], vec![])).contains("includePaths[0]"));
        // The documented maximum of plain keyword patterns still compiles.
        let many: Vec<String> = (0..1000).map(|i| format!("keyword-{i}")).collect();
        assert!(build(many, vec![]).is_ok());
    }

    #[test]
    fn non_http_start_is_rejected() {
        assert!(
            CrawlScope::new(
                &Url::parse("ftp://example.com/").unwrap(),
                ScopeOptions::default()
            )
            .is_err()
        );
    }
}
