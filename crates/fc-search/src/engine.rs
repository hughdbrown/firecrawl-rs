//! Provider selection, filtering, de-duplication and ranking.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::search::{ProviderQuery, SearchHit, SearchProvider, TimeRange, Vertical};
use fc_core::{Clock, ErrorCode, FcError, FcResult};
use fc_net::TargetFetcher;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::query::{self, ImageSize};
use crate::{DuckDuckGo, Searxng, Tbs, locale, tbs};

/// A category that filters ordinary web results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebCategory {
    Research,
    Pdf,
}

impl WebCategory {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Pdf => "pdf",
        }
    }
}

/// One search over one kind of result.
#[derive(Debug, Clone)]
pub struct EngineQuery {
    pub text: String,
    /// `Web`, `News` or `Images`.
    pub vertical: Vertical,
    pub limit: usize,
    /// Web only.
    pub tbs: Tbs,
    /// ISO 3166-1 alpha-2.
    pub country: String,
    pub location: Option<String>,
    pub safe: bool,
    /// Checked with [`crate::check_domains`].
    pub include_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
    /// Web only.
    pub categories: Vec<WebCategory>,
    /// Ask only the first provider (zero data retention).
    pub primary_only: bool,
}

impl EngineQuery {
    /// A plain web query.
    #[must_use]
    pub fn web(text: impl Into<String>, limit: usize) -> Self {
        Self {
            text: text.into(),
            vertical: Vertical::Web,
            limit,
            tbs: Tbs::default(),
            country: "US".into(),
            location: None,
            safe: false,
            include_domains: Vec::new(),
            exclude_domains: Vec::new(),
            categories: Vec::new(),
            primary_only: false,
        }
    }

    /// Whether the domain filters admit `url`.
    #[must_use]
    pub fn allows_domain(&self, url: &str) -> bool {
        Url::parse(url).is_ok_and(|url| {
            let host = url.host_str().unwrap_or_default();
            let inside = |domains: &[String]| domains.iter().any(|d| query::within(host, d));
            (self.include_domains.is_empty() || inside(&self.include_domains))
                && !inside(&self.exclude_domains)
        })
    }
}

/// One final result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedHit {
    pub hit: SearchHit,
    pub category: Option<&'static str>,
}

/// The final results, best first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineResults {
    pub hits: Vec<RankedHit>,
    pub warnings: Vec<String>,
}

/// Runs searches against the configured providers. Cheap to clone.
#[derive(Debug, Clone)]
pub struct SearchEngine {
    providers: Vec<Arc<dyn SearchProvider>>,
    clock: Arc<dyn Clock>,
}

/// Reciprocal-rank-fusion constant.
const RRF: f64 = 60.0;

/// A query variant; each keeps its own ranked list.
struct Plan {
    category: Option<WebCategory>,
    vertical: Vertical,
    text: String,
    /// Failure of an optional plan is ignored.
    optional: bool,
}

/// De-duplication key: scheme, `www.`, a trailing slash and the fragment don't matter.
fn key(hit: &SearchHit, url: &Url, vertical: Vertical) -> String {
    let host = url.host_str().unwrap_or_default();
    let host = host.strip_prefix("www.").unwrap_or(host);
    let path = url.path().trim_end_matches('/');
    let query = url.query().unwrap_or_default();
    let image = if vertical == Vertical::Images {
        hit.image_url.as_deref().unwrap_or_default()
    } else {
        ""
    };
    format!(
        "{host}:{}{path}?{query} {image}",
        url.port().map(|p| p.to_string()).unwrap_or_default()
    )
}

impl SearchEngine {
    /// Use `providers`, in order of preference.
    #[must_use]
    pub fn new(providers: Vec<Arc<dyn SearchProvider>>, clock: Arc<dyn Clock>) -> Self {
        Self { providers, clock }
    }

    /// The engine described by `[search]`.
    ///
    /// # Errors
    /// Invalid provider URLs.
    pub fn from_config(
        config: &Config,
        fetcher: &TargetFetcher,
        clock: Arc<dyn Clock>,
    ) -> FcResult<Self> {
        let s = &config.search;
        let timeout = Duration::from_millis(s.provider_timeout_ms);
        let duckduckgo = || -> FcResult<Arc<dyn SearchProvider>> {
            Ok(Arc::new(DuckDuckGo::new(
                &s.duckduckgo_url,
                fetcher.clone(),
                timeout,
                s.max_pages,
                clock.clone(),
            )?))
        };
        let mut providers: Vec<Arc<dyn SearchProvider>> = Vec::new();
        match s.provider.as_str() {
            "searxng" => providers.push(Arc::new(Searxng::new(
                &s.searxng_url,
                &config.fetch.user_agent,
                timeout,
                s.max_pages,
            )?)),
            "duckduckgo" => providers.push(duckduckgo()?),
            _ => {}
        }
        // `none` turns search off; a fallback needs something to fall back from.
        if s.provider == "searxng" && s.fallback == "duckduckgo" {
            providers.push(duckduckgo()?);
        }
        Ok(Self::new(providers, clock))
    }

    /// The providers, in order of preference.
    #[must_use]
    pub fn providers(&self) -> &[Arc<dyn SearchProvider>] {
        &self.providers
    }

    /// Run one search.
    ///
    /// # Errors
    /// `SERVICE_UNAVAILABLE` when no provider could answer, `CONFLICT` on cancellation.
    pub async fn search(
        &self,
        q: &EngineQuery,
        cancel: &CancellationToken,
    ) -> FcResult<EngineResults> {
        let mut out = EngineResults::default();
        let (text, image_size) = if q.vertical == Vertical::Images {
            query::take_image_size(&q.text)
        } else {
            (q.text.clone(), ImageSize::default())
        };
        let mut base = vec![text];
        if let Some(location) = q.location.as_deref().filter(|l| !l.trim().is_empty()) {
            base.push(location.replace(',', " "));
            out.warnings.push(
                "location is emulated by adding it to the query; the providers have no geographic targeting."
                    .into(),
            );
        }
        let country = q.country.to_ascii_uppercase();
        if !locale::known(&country) {
            out.warnings.push(format!(
                "country `{country}` has no provider locale; results are not targeted."
            ));
        }
        let include = query::sites(&q.include_domains);
        if !include.is_empty() {
            base.push(include);
        }
        base.extend(q.exclude_domains.iter().map(|d| format!("-site:{d}")));
        base.retain(|part| !part.trim().is_empty());
        let base = base.join(" ");

        let filtered = !q.include_domains.is_empty()
            || !q.exclude_domains.is_empty()
            || !q.categories.is_empty()
            || image_size.is_set()
            || q.tbs.range != TimeRange::Any;
        let provider_limit = if filtered {
            q.limit.saturating_mul(3).min(100)
        } else {
            q.limit
        };

        let mut lists = Vec::new();
        for plan in Self::plans(q, &base) {
            let request = ProviderQuery {
                text: plan.text.clone(),
                vertical: plan.vertical,
                time: q.tbs.range,
                country: country.clone(),
                safe: q.safe,
                limit: provider_limit,
            };
            let keep = |hit: &SearchHit| Self::matches(q, plan.category, image_size, hit);
            match self.run(&request, q.primary_only, &keep, cancel).await {
                Ok((hits, warnings)) => {
                    if !plan.optional {
                        out.warnings.extend(warnings);
                    }
                    lists.push((plan.category, hits));
                }
                Err(e) if plan.optional && e.code != ErrorCode::Conflict => {
                    tracing::debug!(code = e.code.as_str(), "optional search plan failed");
                }
                Err(e) => return Err(e),
            }
        }
        out.hits = Self::merge(q.vertical, lists);
        if q.tbs.by_date {
            let undated = out
                .hits
                .iter()
                .filter(|h| h.hit.published.is_none())
                .count();
            if undated > 0 {
                out.warnings.push(format!(
                    "{undated} results have no publication date and follow the dated ones in relevance order."
                ));
            }
            out.hits.sort_by_key(|h| std::cmp::Reverse(h.hit.published));
        }
        out.hits.truncate(q.limit);
        let mut seen = Vec::new();
        out.warnings.retain(|w| {
            let new = !seen.contains(w);
            seen.push(w.clone());
            new
        });
        Ok(out)
    }

    fn plans(q: &EngineQuery, base: &str) -> Vec<Plan> {
        let plan = |category, vertical, extra: &str, optional| Plan {
            category,
            vertical,
            text: format!("{base} {extra}").trim().to_string(),
            optional,
        };
        if q.categories.is_empty() || q.vertical != Vertical::Web {
            return vec![plan(None, q.vertical, "", false)];
        }
        let mut plans = Vec::new();
        for category in &q.categories {
            match category {
                WebCategory::Research => {
                    let sites = query::research_sites();
                    plans.push(plan(Some(*category), Vertical::Web, &sites, false));
                    plans.push(plan(Some(*category), Vertical::Science, "", true));
                }
                WebCategory::Pdf => {
                    plans.push(plan(Some(*category), Vertical::Web, "filetype:pdf", false));
                }
            }
        }
        plans
    }

    fn matches(
        q: &EngineQuery,
        category: Option<WebCategory>,
        image_size: ImageSize,
        hit: &SearchHit,
    ) -> bool {
        let Some(url) = Url::parse(&hit.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
        else {
            return false;
        };
        q.allows_domain(&hit.url)
            && match category {
                None => true,
                Some(WebCategory::Research) => query::is_research(&url),
                Some(WebCategory::Pdf) => query::is_pdf(&url),
            }
            && (q.vertical != Vertical::Images || image_size.allows(hit.image_size))
    }

    /// Ask the providers in order until one has usable results.
    async fn run(
        &self,
        request: &ProviderQuery,
        primary_only: bool,
        keep: &(dyn Fn(&SearchHit) -> bool + Send + Sync),
        cancel: &CancellationToken,
    ) -> FcResult<(Vec<SearchHit>, Vec<String>)> {
        let count = if primary_only {
            1
        } else {
            self.providers.len()
        };
        let mut failures: Vec<String> = Vec::new();
        let mut empty: Option<Vec<String>> = None;
        for provider in self.providers.iter().take(count) {
            if !provider.supports(request.vertical) {
                continue;
            }
            match provider.search(request, cancel).await {
                Ok(results) => {
                    let now = self.clock.now_utc();
                    let mut undated = 0usize;
                    let hits: Vec<SearchHit> = results
                        .hits
                        .into_iter()
                        .filter(|hit| keep(hit))
                        .filter(|hit| match (request.time, hit.published) {
                            (TimeRange::Any, _) => true,
                            (range, Some(at)) => tbs::contains(range, at, now),
                            (_, None) if results.time_applied => true,
                            (_, None) => {
                                undated += 1;
                                false
                            }
                        })
                        .collect();
                    let mut warnings = results.warnings;
                    if undated > 0 {
                        warnings.push(format!(
                            "{undated} results without a publication date were left out because they can't be checked against tbs."
                        ));
                    }
                    if hits.is_empty() {
                        empty.get_or_insert(warnings);
                        continue;
                    }
                    if !failures.is_empty() {
                        warnings.push(format!(
                            "Results are from {} because another provider failed ({}).",
                            provider.name(),
                            failures.join("; ")
                        ));
                    }
                    return Ok((hits, warnings));
                }
                Err(e) if e.code == ErrorCode::Conflict => return Err(e),
                Err(e) => {
                    tracing::warn!(
                        provider = provider.name(),
                        reason = %e.message,
                        "search provider failed"
                    );
                    failures.push(format!("{}: {}", provider.name(), e.message));
                }
            }
        }
        if let Some(mut warnings) = empty {
            if !failures.is_empty() {
                warnings.push(format!(
                    "A search provider failed ({}).",
                    failures.join("; ")
                ));
            }
            return Ok((Vec::new(), warnings));
        }
        Err(if failures.is_empty() {
            FcError::unavailable(
                "Search",
                &format!(
                    "no configured provider answers {} queries; set [search] provider = \"searxng\" and start one with `just searxng-up`",
                    request.vertical.as_str()
                ),
            )
        } else {
            FcError::unavailable("Search", &failures.join("; "))
        })
    }

    /// Fuse ranked lists by reciprocal rank, joining duplicates. The first list that has a URL
    /// names its category; later ones only fill gaps.
    fn merge(
        vertical: Vertical,
        lists: Vec<(Option<WebCategory>, Vec<SearchHit>)>,
    ) -> Vec<RankedHit> {
        let mut order: Vec<(f64, RankedHit)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for (category, hits) in lists {
            let mut rank = 0.0;
            for hit in hits {
                let Ok(url) = Url::parse(&hit.url) else {
                    continue;
                };
                rank += 1.0;
                let score = 1.0 / (RRF + rank);
                match index.get(&key(&hit, &url, vertical)).copied() {
                    Some(at) => {
                        if let Some((total, existing)) = order.get_mut(at) {
                            *total += score;
                            let e = &mut existing.hit;
                            if e.title.is_empty() {
                                e.title = hit.title;
                            }
                            if e.snippet.is_empty() {
                                e.snippet = hit.snippet;
                            }
                            e.published = e.published.or(hit.published);
                        }
                    }
                    None => {
                        index.insert(key(&hit, &url, vertical), order.len());
                        order.push((
                            score,
                            RankedHit {
                                hit,
                                category: category.map(WebCategory::as_str),
                            },
                        ));
                    }
                }
            }
        }
        // Stable: ties keep list order.
        order.sort_by(|a, b| b.0.total_cmp(&a.0));
        order.into_iter().map(|(_, hit)| hit).collect()
    }
}
