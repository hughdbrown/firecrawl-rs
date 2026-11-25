//! Map (`POST /v2/map`): a fast URL inventory of a site.
//!
//! Sources, in priority order: the start page's own links, the site's sitemaps, URLs this
//! principal crawled before ([`PastUrlStore`]), and an optional [`MapSupplement`] (the hook
//! where search-engine supplementation plugs in; the default adds nothing).
//!
//! | Option | Behavior |
//! |---|---|
//! | `sitemap: include` | all sources |
//! | `sitemap: skip` | no sitemap fetches |
//! | `sitemap: only` | only URLs listed in the sitemaps (no start page, past URLs or supplement) |
//! | `includeSubdomains` (default true) | keep URLs under the same registrable domain; otherwise the start host only |
//! | `ignoreQueryParameters` (default true) | query strings are removed from returned URLs (and the results de-duplicated) |
//! | `search` | keep only URLs matching the query, ordered by relevance |
//! | `limit` | truncate after filtering and ranking |
//! | `ignoreCache` | bypass the [`SitemapCache`] read (the fresh result is still stored) |
//! | `timeout` | whole-operation deadline (`SCRAPE_TIMEOUT` on expiry) |
//! | `location` | country / `Accept-Language` for the fetches |
//!
//! [`assemble`] is the pure core (filter, de-duplicate, rank, limit); [`Mapper`] does the I/O.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::jobs::{MapRequest, SitemapMode};
use fc_core::{Clock, ErrorCode, FcError, FcResult, PrincipalId};
use fc_net::{FetchRequest, RobotsCache, TargetFetcher};
use fc_policy::RobotsVerdict;
use serde_json::{Map, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::discover::document_links;
use crate::identity::{DedupPolicy, dedup_key, fetch_url, is_http, strip_www};
use crate::scope::{SiteClass, site_class};
use crate::sitemap::{SitemapBudget, SitemapFetcher, SitemapRequest};

/// One map result (`links[]` in the response).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MapLink {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

impl MapLink {
    /// A link with only a URL.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            title: None,
            description: None,
        }
    }

    /// The wire object: `url` always, `title` / `description` only when known.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("url".into(), Value::String(self.url.clone()));
        if let Some(title) = &self.title {
            object.insert("title".into(), Value::String(title.clone()));
        }
        if let Some(description) = &self.description {
            object.insert("description".into(), Value::String(description.clone()));
        }
        Value::Object(object)
    }
}

/// The result of a map operation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MapOutcome {
    pub links: Vec<MapLink>,
    /// Notes for the response's `warning` (truncated sitemaps, a robots-blocked start page).
    pub warnings: Vec<String>,
}

/// URLs a principal has crawled or scraped before. Strictly per principal: one principal's
/// history never appears in another's map results.
#[async_trait::async_trait]
pub trait PastUrlStore: Send + Sync + std::fmt::Debug {
    /// Up to `limit` known URLs on `site` or its subdomain family, oldest first.
    async fn past_urls(
        &self,
        principal: &PrincipalId,
        site: &Url,
        limit: usize,
    ) -> FcResult<Vec<MapLink>>;

    /// Remember pages this principal fetched. A later record for the same URL updates its
    /// title and description.
    async fn record(&self, principal: &PrincipalId, links: &[MapLink]) -> FcResult<()>;
}

/// In-memory [`PastUrlStore`], bounded per principal (oldest entries are dropped first).
#[derive(Debug)]
pub struct InMemoryPastUrls {
    max_per_principal: usize,
    urls: Mutex<HashMap<PrincipalId, Vec<MapLink>>>,
}

impl InMemoryPastUrls {
    /// A store keeping at most `max_per_principal` URLs for each principal.
    #[must_use]
    pub fn new(max_per_principal: usize) -> Self {
        Self {
            max_per_principal,
            urls: Mutex::default(),
        }
    }
}

/// A [`PastUrlStore`] that remembers nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPastUrls;

#[async_trait::async_trait]
impl PastUrlStore for NoPastUrls {
    async fn past_urls(&self, _: &PrincipalId, _: &Url, _: usize) -> FcResult<Vec<MapLink>> {
        Ok(Vec::new())
    }
    async fn record(&self, _: &PrincipalId, _: &[MapLink]) -> FcResult<()> {
        Ok(())
    }
}

fn poisoned(what: &str) -> FcError {
    FcError::internal(format!("{what} lock poisoned"))
}

#[async_trait::async_trait]
impl PastUrlStore for InMemoryPastUrls {
    async fn past_urls(
        &self,
        principal: &PrincipalId,
        site: &Url,
        limit: usize,
    ) -> FcResult<Vec<MapLink>> {
        let urls = self.urls.lock().map_err(|_| poisoned("past-URL store"))?;
        Ok(urls
            .get(principal)
            .into_iter()
            .flatten()
            .filter(|link| {
                Url::parse(&link.url).is_ok_and(|url| site_class(site, &url) != SiteClass::External)
            })
            .take(limit)
            .cloned()
            .collect())
    }

    async fn record(&self, principal: &PrincipalId, links: &[MapLink]) -> FcResult<()> {
        let mut urls = self.urls.lock().map_err(|_| poisoned("past-URL store"))?;
        let known = urls.entry(principal.clone()).or_default();
        for link in links {
            match known.iter_mut().find(|k| k.url == link.url) {
                Some(existing) => {
                    if link.title.is_some() {
                        existing.title.clone_from(&link.title);
                    }
                    if link.description.is_some() {
                        existing.description.clone_from(&link.description);
                    }
                }
                None => known.push(link.clone()),
            }
        }
        if known.len() > self.max_per_principal {
            let excess = known.len() - self.max_per_principal;
            known.drain(..excess);
        }
        Ok(())
    }
}

/// Extra URL sources for map (search-engine supplementation lands here in a later
/// milestone). Results are filtered to the site like every other source.
#[async_trait::async_trait]
pub trait MapSupplement: Send + Sync + std::fmt::Debug {
    /// Additional candidate URLs for `request`. The default adds nothing.
    async fn supplement(
        &self,
        _principal: &PrincipalId,
        _request: &MapRequest,
        _cancel: &CancellationToken,
    ) -> FcResult<Vec<MapLink>> {
        Ok(Vec::new())
    }
}

/// The no-op [`MapSupplement`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSupplement;

impl MapSupplement for NoSupplement {}

/// Cache of sitemap discovery results, keyed per principal, site origin and location. `ignoreCache`
/// skips the read.
#[async_trait::async_trait]
pub trait SitemapCache: Send + Sync + std::fmt::Debug {
    /// Cached sitemap URLs for `origin`, if fresh.
    async fn get(&self, principal: &PrincipalId, origin: &str) -> Option<Vec<Url>>;
    /// Store a complete discovery result.
    async fn put(&self, principal: &PrincipalId, origin: &str, urls: &[Url]);
}

/// A [`SitemapCache`] that never stores anything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSitemapCache;

#[async_trait::async_trait]
impl SitemapCache for NoSitemapCache {
    async fn get(&self, _principal: &PrincipalId, _origin: &str) -> Option<Vec<Url>> {
        None
    }
    async fn put(&self, _principal: &PrincipalId, _origin: &str, _urls: &[Url]) {}
}

/// How long hosted Firecrawl documents sitemap data as cached (`ignoreCache` description).
pub const SITEMAP_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

type CacheTable = HashMap<(PrincipalId, String), (Instant, Vec<Url>)>;

/// In-memory [`SitemapCache`] with a TTL on the monotonic [`Clock`] and a bound on entries
/// (expired entries are dropped first, then the oldest).
#[derive(Debug)]
pub struct InMemorySitemapCache {
    clock: Arc<dyn Clock>,
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<CacheTable>,
}

impl InMemorySitemapCache {
    /// A cache holding at most `max_entries` (principal, origin) results for `ttl`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, ttl: Duration, max_entries: usize) -> Self {
        Self {
            clock,
            ttl,
            max_entries,
            entries: Mutex::default(),
        }
    }
}

#[async_trait::async_trait]
impl SitemapCache for InMemorySitemapCache {
    async fn get(&self, principal: &PrincipalId, origin: &str) -> Option<Vec<Url>> {
        let now = self.clock.instant();
        let entries = self.entries.lock().ok()?;
        let (at, urls) = entries.get(&(principal.clone(), origin.to_string()))?;
        (now.saturating_duration_since(*at) < self.ttl).then(|| urls.clone())
    }

    async fn put(&self, principal: &PrincipalId, origin: &str, urls: &[Url]) {
        let now = self.clock.instant();
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if self.max_entries == 0 {
            return;
        }
        let key = (principal.clone(), origin.to_string());
        if !entries.contains_key(&key) && entries.len() >= self.max_entries {
            let ttl = self.ttl;
            entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < ttl);
            while entries.len() >= self.max_entries {
                let oldest = entries
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(oldest) => entries.remove(&oldest),
                    None => break,
                };
            }
        }
        entries.insert(key, (now, urls.to_vec()));
    }
}

/// Lowercased alphanumeric terms of a search query.
fn search_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
    {
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    terms
}

/// Relevance of a link to the search terms; 0 means "no match".
///
/// Per term: 10 for a substring match in the URL, plus 5 when it is a whole word of the URL
/// (`/blog/` rather than `/weblogs/`), 3 for a match in the title and 1 in the description.
/// A URL containing every term gets a further 20.
fn relevance(link: &MapLink, terms: &[String]) -> u32 {
    if terms.is_empty() {
        return 0;
    }
    // Score the part of the URL after the scheme, so `http` and `https` never match by
    // themselves.
    let url = link.url.to_lowercase();
    let haystack = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    let words: Vec<&str> = haystack
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let title = link.title.as_deref().unwrap_or_default().to_lowercase();
    let description = link
        .description
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let mut score = 0;
    let mut in_url = 0;
    for term in terms {
        if haystack.contains(term.as_str()) {
            in_url += 1;
            score += 10;
            if words.contains(&term.as_str()) {
                score += 5;
            }
        }
        if title.contains(term.as_str()) {
            score += 3;
        }
        if description.contains(term.as_str()) {
            score += 1;
        }
    }
    if in_url == terms.len() {
        score += 20;
    }
    score
}

/// De-duplication key for map results: the strict crawl key, made insensitive to the scheme
/// and a leading `www.` (an inventory should not list `http://`, `https://` and `www.`
/// spellings of one page). Paths and queries are compared exactly.
fn map_key(url: &Url) -> String {
    let key = dedup_key(url, &DedupPolicy::default());
    let rest = key.split_once("://").map_or(key.as_str(), |(_, rest)| rest);
    strip_www(rest).to_string()
}

/// Filter, de-duplicate, rank and limit candidate links for `request`. Pure.
///
/// `candidates` are in source-priority order; the first occurrence of a URL fixes its
/// position, and later occurrences only fill in a missing title or description.
#[must_use]
pub fn assemble(
    request: &MapRequest,
    candidates: impl IntoIterator<Item = MapLink>,
) -> Vec<MapLink> {
    let site = fetch_url(&request.url);
    let mut order: Vec<MapLink> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for candidate in candidates {
        let Ok(mut url) = Url::parse(candidate.url.trim()) else {
            continue;
        };
        if !is_http(&url) {
            continue;
        }
        match site_class(&site, &url) {
            SiteClass::Same => {}
            SiteClass::Subdomain if request.include_subdomains => {}
            _ => continue,
        }
        url.set_fragment(None);
        if request.ignore_query_parameters {
            url.set_query(None);
        }
        let clean =
            |text: Option<String>| text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let (title, description) = (clean(candidate.title), clean(candidate.description));
        match index.get(&map_key(&url)) {
            Some(&at) => {
                if let Some(existing) = order.get_mut(at) {
                    if existing.title.is_none() {
                        existing.title = title;
                    }
                    if existing.description.is_none() {
                        existing.description = description;
                    }
                }
            }
            None => {
                index.insert(map_key(&url), order.len());
                order.push(MapLink {
                    url: url.into(),
                    title,
                    description,
                });
            }
        }
    }
    if let Some(query) = request.search.as_deref().filter(|q| !q.trim().is_empty()) {
        let terms = search_terms(query);
        let mut scored: Vec<(u32, MapLink)> = order
            .into_iter()
            .map(|link| (relevance(&link, &terms), link))
            .filter(|(score, _)| *score > 0)
            .collect();
        // Stable: equal scores keep discovery order.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        order = scored.into_iter().map(|(_, link)| link).collect();
    }
    order.truncate(request.limit);
    order
}

/// Runs map operations.
#[derive(Debug, Clone)]
pub struct Mapper {
    fetcher: TargetFetcher,
    robots: RobotsCache,
    sitemaps: SitemapFetcher,
    respect_robots: bool,
    max_candidates: usize,
    past: Arc<dyn PastUrlStore>,
    supplement: Arc<dyn MapSupplement>,
    cache: Arc<dyn SitemapCache>,
}

/// Deadline for the start-page fetch when the request sets no `timeout`.
const START_PAGE_DEADLINE: Duration = Duration::from_secs(30);

impl Mapper {
    /// A mapper with no past-URL store, no supplement and no sitemap cache; add them with the
    /// `with_*` methods. Robots handling follows `fetch.respect_robots_default`.
    #[must_use]
    pub fn new(fetcher: TargetFetcher, robots: RobotsCache, config: &Config) -> Self {
        Self {
            sitemaps: SitemapFetcher::new(fetcher.clone(), SitemapBudget::from_config(config)),
            fetcher,
            robots,
            respect_robots: config.fetch.respect_robots_default,
            max_candidates: config.budgets.max_frontier_urls,
            past: Arc::new(NoPastUrls),
            supplement: Arc::new(NoSupplement),
            cache: Arc::new(NoSitemapCache),
        }
    }

    /// Use `store` for previously crawled URLs.
    #[must_use]
    pub fn with_past_urls(mut self, store: Arc<dyn PastUrlStore>) -> Self {
        self.past = store;
        self
    }

    /// Use `supplement` as an extra URL source.
    #[must_use]
    pub fn with_supplement(mut self, supplement: Arc<dyn MapSupplement>) -> Self {
        self.supplement = supplement;
        self
    }

    /// Cache sitemap discovery results in `cache`.
    #[must_use]
    pub fn with_sitemap_cache(mut self, cache: Arc<dyn SitemapCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Override the sitemap budgets.
    #[must_use]
    pub fn with_sitemap_budget(mut self, budget: SitemapBudget) -> Self {
        self.sitemaps = SitemapFetcher::new(self.fetcher.clone(), budget);
        self
    }

    /// Map `request.url`'s site for `principal`.
    ///
    /// # Errors
    /// `SCRAPE_TIMEOUT` when `request.timeout` (30 seconds by default) elapses, `CONFLICT` on cancellation, and
    /// store failures. Unreachable pages and sitemaps are not errors: the result is whatever
    /// the remaining sources yield.
    pub async fn map(
        &self,
        principal: &PrincipalId,
        request: &MapRequest,
        cancel: &CancellationToken,
    ) -> FcResult<MapOutcome> {
        // Bound every discovery source, including robots, history and supplements. A
        // cancelled request must not start even a robots fetch or serve cached content.
        let work = async {
            self.fetcher.precheck(&request.url).await?;
            self.map_inner(principal, request, cancel).await
        };
        let timeout = request.timeout.unwrap_or(START_PAGE_DEADLINE);
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(FcError::new(ErrorCode::Conflict, "Map cancelled")),
            result = tokio::time::timeout(timeout, work) => result.unwrap_or_else(|_| {
                Err(FcError::new(
                    ErrorCode::RequestTimeout,
                    format!("Map timed out after {} ms", timeout.as_millis()),
                ))
            }),
        }
    }

    async fn map_inner(
        &self,
        principal: &PrincipalId,
        request: &MapRequest,
        cancel: &CancellationToken,
    ) -> FcResult<MapOutcome> {
        let site = fetch_url(&request.url);
        let mut warnings = Vec::new();
        let mut candidates: Vec<MapLink> = Vec::new();
        let country = request.location.as_ref().map(|l| l.country.clone());
        let accept_language = request
            .location
            .as_ref()
            .filter(|l| !l.languages.is_empty())
            .map(|l| l.languages.join(", "));
        let user_agent = self.fetcher.user_agent().to_string();
        let rules = self.robots.rules(&site, &user_agent).await;
        let only = request.sitemap == SitemapMode::Only;

        // 1. The start page and its links.
        if !only {
            candidates.push(MapLink::new(site.as_str()));
            if self.respect_robots && rules.check(site.as_str()) == RobotsVerdict::Disallowed {
                warnings.push(format!(
                    "robots.txt disallows {site}; its links were not read"
                ));
            } else {
                let mut fetch = FetchRequest::get(site.clone());
                fetch.deadline = request.timeout.unwrap_or(START_PAGE_DEADLINE);
                fetch.country.clone_from(&country);
                fetch.accept_language.clone_from(&accept_language);
                fetch.host_delay = rules.crawl_delay().unwrap_or_default();
                match self.fetcher.fetch(&fetch, cancel).await {
                    Ok(response) if (200..300).contains(&response.status) => {
                        let url = response.url.clone();
                        let reading = tokio::task::spawn_blocking(move || {
                            let html =
                                fc_extract::decode_html(&response.body, response.content_type());
                            document_links(&html, &url)
                        });
                        let page = tokio::select! {
                            biased;
                            () = cancel.cancelled() => return Err(FcError::new(
                                ErrorCode::Conflict,
                                "request cancelled",
                            )),
                            page = reading => page.unwrap_or_default(),
                        };
                        // A later occurrence fills in the title of the first.
                        candidates.push(MapLink {
                            url: site.as_str().to_string(),
                            title: page.title,
                            description: page.description,
                        });
                        candidates.extend(page.links.into_iter().map(MapLink::new));
                    }
                    Ok(response) => warnings.push(format!(
                        "{site} answered with HTTP {}; its links were not read",
                        response.status
                    )),
                    Err(e) if e.code == ErrorCode::Conflict && cancel.is_cancelled() => {
                        return Err(e);
                    }
                    Err(e) => warnings.push(format!("could not fetch {site}: {}", e.message)),
                }
            }
        }

        // 2. Sitemaps.
        if request.sitemap != SitemapMode::Skip {
            // Sitemap responses can vary with geo routing and language, just as the
            // start page does. Encode a tuple to avoid delimiter collisions.
            let origin = serde_json::json!([
                site.origin().ascii_serialization(),
                country,
                accept_language,
            ])
            .to_string();
            let cached = if request.ignore_cache {
                None
            } else {
                self.cache.get(principal, &origin).await
            };
            let urls = match cached {
                Some(urls) => urls,
                None => {
                    let report = self
                        .sitemaps
                        .discover(
                            &site,
                            &SitemapRequest {
                                declared: rules.sitemaps().to_vec(),
                                user_agent: None,
                                country,
                                accept_language,
                            },
                            cancel,
                        )
                        .await?;
                    if report.truncated {
                        warnings.extend(report.warnings.iter().cloned());
                    } else {
                        // Only complete results are worth serving again.
                        self.cache.put(principal, &origin, &report.urls).await;
                    }
                    report.urls
                }
            };
            candidates.extend(urls.into_iter().map(|url| MapLink::new(String::from(url))));
        }

        // 3. Previously crawled pages and the supplement hook.
        if !only {
            candidates.extend(
                self.past
                    .past_urls(principal, &site, self.max_candidates)
                    .await?,
            );
            candidates.extend(
                self.supplement
                    .supplement(principal, request, cancel)
                    .await?,
            );
        }

        Ok(MapOutcome {
            links: assemble(request, candidates),
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> MapRequest {
        MapRequest {
            url: Url::parse(url).unwrap(),
            search: None,
            sitemap: SitemapMode::Include,
            include_subdomains: true,
            ignore_query_parameters: true,
            ignore_cache: false,
            limit: 5000,
            timeout: None,
            location: None,
        }
    }

    fn links(urls: &[&str]) -> Vec<MapLink> {
        urls.iter().map(|u| MapLink::new(*u)).collect()
    }

    fn urls(links: &[MapLink]) -> Vec<&str> {
        links.iter().map(|l| l.url.as_str()).collect()
    }

    const CANDIDATES: [&str; 10] = [
        "https://example.com/docs",
        "https://example.com/docs#intro",
        "https://example.com/docs?page=2",
        "https://www.example.com/blog/post?utm=1",
        "http://example.com/docs",
        "https://sub.example.com/a",
        "https://other.org/x",
        "mailto:a@example.com",
        "not a url",
        "https://example.com:8443/admin",
    ];

    #[test]
    fn assemble_filters_to_the_site_and_strips_queries_by_default() {
        let out = assemble(&request("https://example.com/docs"), links(&CANDIDATES));
        assert_eq!(
            urls(&out),
            [
                "https://example.com/docs",
                "https://www.example.com/blog/post",
                "https://sub.example.com/a",
            ]
        );
    }

    #[test]
    fn assemble_honors_subdomain_query_and_limit_options() {
        let mut req = request("https://example.com/docs");
        req.include_subdomains = false;
        req.ignore_query_parameters = false;
        assert_eq!(
            urls(&assemble(&req, links(&CANDIDATES))),
            [
                "https://example.com/docs",
                "https://example.com/docs?page=2",
                "https://www.example.com/blog/post?utm=1",
            ]
        );
        req.limit = 2;
        assert_eq!(
            urls(&assemble(&req, links(&CANDIDATES))),
            [
                "https://example.com/docs",
                "https://example.com/docs?page=2"
            ]
        );
    }

    #[test]
    fn assemble_merges_titles_from_later_sources() {
        let candidates = vec![
            MapLink::new("https://example.com/a"),
            MapLink {
                url: "https://example.com/a#x".into(),
                title: Some("  A page ".into()),
                description: Some(String::new()),
            },
            MapLink {
                url: "https://example.com/a".into(),
                title: Some("Other title".into()),
                description: Some("About A".into()),
            },
        ];
        let out = assemble(&request("https://example.com/"), candidates);
        assert_eq!(
            out,
            [MapLink {
                url: "https://example.com/a".into(),
                title: Some("A page".into()),
                description: Some("About A".into()),
            }]
        );
        assert_eq!(
            out[0].to_json(),
            serde_json::json!({"url": "https://example.com/a", "title": "A page", "description": "About A"})
        );
        assert_eq!(
            MapLink::new("https://example.com/b").to_json(),
            serde_json::json!({"url": "https://example.com/b"})
        );
    }

    #[test]
    fn search_filters_and_orders_by_relevance() {
        let mut req = request("https://example.com/");
        req.search = Some("Blog pricing".into());
        let candidates = vec![
            MapLink::new("https://example.com/about"),
            MapLink::new("https://example.com/weblogs/2020"),
            MapLink::new("https://example.com/blog"),
            MapLink {
                url: "https://example.com/news/1".into(),
                title: Some("Company blog: new pricing".into()),
                description: None,
            },
            MapLink::new("https://example.com/blog/pricing-update"),
            MapLink::new("https://example.com/pricing"),
            MapLink {
                url: "https://example.com/misc".into(),
                title: None,
                description: Some("Our pricing explained".into()),
            },
        ];
        let out = assemble(&req, candidates.clone());
        assert_eq!(
            urls(&out),
            [
                // Both terms, whole words: 2 × 15 + 20.
                "https://example.com/blog/pricing-update",
                // One whole-word term each (15), in discovery order.
                "https://example.com/blog",
                "https://example.com/pricing",
                // Substring only (10).
                "https://example.com/weblogs/2020",
                // Title only (3 + 3).
                "https://example.com/news/1",
                // Description only (1).
                "https://example.com/misc",
            ]
        );
        req.limit = 1;
        assert_eq!(
            urls(&assemble(&req, candidates.clone())),
            ["https://example.com/blog/pricing-update"]
        );
        // The scheme is not searchable; a blank query is no query.
        req.limit = 100;
        req.search = Some("https".into());
        assert!(assemble(&req, candidates.clone()).is_empty());
        req.search = Some("   ".into());
        assert_eq!(assemble(&req, candidates).len(), 7);
    }

    #[tokio::test]
    async fn past_urls_are_per_principal_site_filtered_and_bounded() {
        let store = InMemoryPastUrls::new(3);
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        let site = Url::parse("https://example.com/").unwrap();
        store
            .record(
                &alice,
                &links(&[
                    "https://example.com/1",
                    "https://other.org/x",
                    "https://sub.example.com/2",
                ]),
            )
            .await
            .unwrap();
        store
            .record(&bob, &links(&["https://example.com/bob-only"]))
            .await
            .unwrap();
        assert_eq!(
            urls(&store.past_urls(&alice, &site, 10).await.unwrap()),
            ["https://example.com/1", "https://sub.example.com/2"]
        );
        assert_eq!(
            urls(&store.past_urls(&alice, &site, 1).await.unwrap()),
            ["https://example.com/1"]
        );
        assert_eq!(
            urls(&store.past_urls(&bob, &site, 10).await.unwrap()),
            ["https://example.com/bob-only"]
        );
        assert!(
            store
                .past_urls(&PrincipalId::new("carol"), &site, 10)
                .await
                .unwrap()
                .is_empty()
        );
        // Re-recording updates metadata in place; overflow drops the oldest.
        store
            .record(
                &alice,
                &[
                    MapLink {
                        url: "https://sub.example.com/2".into(),
                        title: Some("Two".into()),
                        description: None,
                    },
                    MapLink::new("https://example.com/3"),
                    MapLink::new("https://example.com/4"),
                ],
            )
            .await
            .unwrap();
        let known = store.past_urls(&alice, &site, 10).await.unwrap();
        assert_eq!(
            urls(&known),
            [
                "https://sub.example.com/2",
                "https://example.com/3",
                "https://example.com/4"
            ]
        );
        assert_eq!(known[0].title.as_deref(), Some("Two"));
    }

    #[tokio::test(start_paused = true)]
    async fn sitemap_cache_expires_isolates_principals_and_is_bounded() {
        let cache = InMemorySitemapCache::new(Arc::new(fc_core::SystemClock), SITEMAP_CACHE_TTL, 2);
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        let urls = vec![Url::parse("https://example.com/a").unwrap()];
        cache.put(&alice, "https://example.com", &urls).await;
        assert_eq!(
            cache.get(&alice, "https://example.com").await,
            Some(urls.clone())
        );
        assert_eq!(cache.get(&bob, "https://example.com").await, None);
        assert_eq!(cache.get(&alice, "https://example.org").await, None);
        tokio::time::advance(SITEMAP_CACHE_TTL - Duration::from_secs(1)).await;
        assert!(cache.get(&alice, "https://example.com").await.is_some());
        // Two more entries: the bound evicts the oldest.
        cache.put(&bob, "https://b.test", &urls).await;
        cache.put(&bob, "https://c.test", &urls).await;
        assert!(cache.get(&alice, "https://example.com").await.is_none());
        assert!(cache.get(&bob, "https://b.test").await.is_some());
        tokio::time::advance(SITEMAP_CACHE_TTL).await;
        assert!(cache.get(&bob, "https://b.test").await.is_none());
        assert_eq!(
            NoSitemapCache.get(&alice, "https://example.com").await,
            None
        );
    }
}
