//! DuckDuckGo's HTML results page, fetched through `TargetFetcher` like any public page.
//!
//! Text results only. A challenge page is reported as "blocked", never worked around.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use fc_core::scrape::ProxyMode;
use fc_core::search::{
    Past, ProviderQuery, ProviderResults, SearchHit, SearchProvider, TimeRange, Vertical,
};
use fc_core::{Clock, ErrorCode, FcError, FcResult};
use fc_net::{FetchRequest, RobotsCache, TargetFetcher};
use fc_policy::robots::RobotsVerdict;
use scraper::{ElementRef, Html, Selector};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::locale;

const MAX_BODY: u64 = 4 * 1024 * 1024;
/// Politeness delay between result pages.
const PAGE_DELAY: Duration = Duration::from_millis(1000);

/// The DuckDuckGo HTML provider.
#[derive(Debug, Clone)]
pub struct DuckDuckGo {
    fetcher: TargetFetcher,
    robots: RobotsCache,
    endpoint: Url,
    timeout: Duration,
    max_pages: usize,
    page_delay: Duration,
    clock: Arc<dyn Clock>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Page {
    hits: Vec<SearchHit>,
    /// The "next page" form's fields.
    next: Option<Vec<(String, String)>>,
    challenge: bool,
}

fn selector(css: &str) -> FcResult<Selector> {
    Selector::parse(css).map_err(|_| FcError::internal("invalid built-in selector"))
}

fn text(element: ElementRef<'_>) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Unwrap `//duckduckgo.com/l/?uddg=<target>`; advertisement links (`y.js`) have no target.
fn target(href: &str, base: &Url) -> Option<String> {
    let url = base.join(href).ok()?;
    let is_redirect = url.path() == "/l/"
        && url
            .host_str()
            .is_some_and(|h| h == "duckduckgo.com" || h.ends_with(".duckduckgo.com"));
    let found = if is_redirect {
        url.query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())?
    } else {
        url.into()
    };
    let url = Url::parse(&found).ok()?;
    let is_ad = url.path() == "/y.js"
        && url
            .host_str()
            .is_some_and(|h| h == "duckduckgo.com" || h.ends_with(".duckduckgo.com"));
    (matches!(url.scheme(), "http" | "https") && !is_ad).then(|| url.into())
}

fn parse(html: &str, base: &Url) -> FcResult<Page> {
    let doc = Html::parse_document(html);
    let (result, link, snippet) = (
        selector("div.result")?,
        selector("a.result__a")?,
        selector(".result__snippet")?,
    );
    let (form, input, challenge) = (
        selector("div.nav-link form")?,
        selector("input[type=hidden]")?,
        selector("#challenge-form, .anomaly-modal__title, .anomaly-modal__modal")?,
    );
    let mut page = Page {
        challenge: doc.select(&challenge).next().is_some(),
        ..Page::default()
    };
    for element in doc.select(&result) {
        if element
            .value()
            .classes()
            .any(|c| c == "result--ad" || c == "result--no-result")
        {
            continue;
        }
        let Some(anchor) = element.select(&link).next() else {
            continue;
        };
        let Some(url) = anchor.value().attr("href").and_then(|h| target(h, base)) else {
            continue;
        };
        page.hits.push(SearchHit {
            url,
            title: text(anchor),
            snippet: element
                .select(&snippet)
                .next()
                .map(text)
                .unwrap_or_default(),
            ..SearchHit::default()
        });
    }
    // The last navigation form goes forward (the first one may go back).
    page.next = doc.select(&form).next_back().and_then(|f| {
        let fields: Vec<(String, String)> = f
            .select(&input)
            .filter_map(|i| {
                Some((
                    i.value().attr("name")?.to_string(),
                    i.value().attr("value").unwrap_or_default().to_string(),
                ))
            })
            .collect();
        let offset = fields
            .iter()
            .find(|(k, _)| k == "s")
            .and_then(|(_, v)| v.parse::<u32>().ok())?;
        (offset > 0).then_some(fields)
    });
    Ok(page)
}

fn unusable(reason: impl Into<String>) -> FcError {
    FcError::new(ErrorCode::ServiceUnavailable, reason)
}

impl DuckDuckGo {
    /// Use the HTML endpoint at `endpoint` (from configuration only).
    ///
    /// # Errors
    /// Invalid URL.
    pub fn new(
        endpoint: &str,
        fetcher: TargetFetcher,
        timeout: Duration,
        max_pages: usize,
        clock: Arc<dyn Clock>,
    ) -> FcResult<Self> {
        Ok(Self {
            endpoint: Url::parse(endpoint)
                .map_err(|e| FcError::internal(format!("invalid search.duckduckgo_url: {e}")))?,
            robots: RobotsCache::new(fetcher.clone(), Duration::from_secs(24 * 3600)),
            fetcher,
            timeout,
            max_pages,
            page_delay: PAGE_DELAY,
            clock,
        })
    }

    /// Override the politeness delay between pages (tests).
    #[must_use]
    pub fn with_page_delay(mut self, delay: Duration) -> Self {
        self.page_delay = delay;
        self
    }

    fn first_page(&self, query: &ProviderQuery) -> Vec<(String, String)> {
        let mut params = vec![
            ("q", query.text.clone()),
            ("kl", locale::duckduckgo(&query.country).to_string()),
            ("kp", if query.safe { "1" } else { "-2" }.to_string()),
        ];
        match query.time {
            TimeRange::Any => {}
            TimeRange::Past(past) => {
                let range = match past {
                    Past::Hour | Past::Day => "d",
                    Past::Week => "w",
                    Past::Month => "m",
                    Past::Year => "y",
                };
                params.push(("df", range.to_string()));
            }
            TimeRange::Between { from, to } => {
                let from = from.map_or_else(|| "1990-01-01".to_string(), |d| d.to_string());
                let to = to.unwrap_or_else(|| self.clock.now_utc().date());
                params.push(("df", format!("{from}..{to}")));
            }
        }
        params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    async fn page(
        &self,
        params: &[(String, String)],
        number: usize,
        cancel: &CancellationToken,
    ) -> FcResult<Page> {
        let mut url = self.endpoint.clone();
        url.query_pairs_mut().clear().extend_pairs(params);
        let rules = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(FcError::new(ErrorCode::Conflict, "search cancelled")),
            result = tokio::time::timeout(self.timeout, self.robots.rules(&url, self.fetcher.user_agent())) => {
                result.map_err(|_| unusable("DuckDuckGo robots.txt timed out"))?
            }
        };
        if rules.check(url.as_str()) == RobotsVerdict::Disallowed {
            return Err(unusable("DuckDuckGo robots.txt disallows this search"));
        }
        let mut fetch = FetchRequest::get(url);
        fetch.host_delay = rules.crawl_delay().unwrap_or_default();
        fetch.deadline = self.timeout;
        fetch.max_bytes = Some(MAX_BODY);
        // Never escalate to another proxy tier when DuckDuckGo pushes back.
        fetch.proxy = ProxyMode::Basic;
        if number > 1 {
            fetch.host_delay = fetch.host_delay.max(self.page_delay);
        }
        let response = match self.fetcher.fetch(&fetch, cancel).await {
            Ok(response) => response,
            Err(e) if e.code == ErrorCode::Conflict => return Err(e),
            Err(e) => {
                tracing::debug!(code = e.code.as_str(), "DuckDuckGo request failed");
                return Err(unusable("DuckDuckGo did not answer"));
            }
        };
        // 202 is how DuckDuckGo serves its challenge page.
        if response.status != 200 {
            return Err(unusable(format!(
                "DuckDuckGo refused the request (HTTP {})",
                response.status
            )));
        }
        let html = String::from_utf8_lossy(&response.body);
        let page = parse(&html, &self.endpoint)?;
        if page.challenge {
            return Err(unusable("DuckDuckGo answered with a challenge page"));
        }
        Ok(page)
    }
}

#[async_trait::async_trait]
impl SearchProvider for DuckDuckGo {
    fn name(&self) -> &'static str {
        "duckduckgo"
    }

    fn supports(&self, vertical: Vertical) -> bool {
        vertical == Vertical::Web
    }

    async fn search(
        &self,
        query: &ProviderQuery,
        cancel: &CancellationToken,
    ) -> FcResult<ProviderResults> {
        let mut out = ProviderResults {
            time_applied: query.time != TimeRange::Past(Past::Hour),
            ..ProviderResults::default()
        };
        let mut seen = HashSet::new();
        let mut params = self.first_page(query);
        for number in 1..=self.max_pages {
            let page = match self.page(&params, number, cancel).await {
                Ok(page) => page,
                Err(e) if number > 1 && e.code != ErrorCode::Conflict => {
                    out.warnings.push(format!(
                        "Only {} pages of results were read: {}.",
                        number - 1,
                        e.message
                    ));
                    break;
                }
                Err(e) => return Err(e),
            };
            let before = out.hits.len();
            for hit in page.hits {
                if seen.insert(hit.url.clone()) {
                    out.hits.push(hit);
                }
            }
            if out.hits.len() == before || out.hits.len() >= query.limit {
                break;
            }
            match page.next {
                Some(next) => params = next,
                None => break,
            }
        }
        Ok(out)
    }

    async fn health(&self, _cancel: &CancellationToken) -> FcResult<String> {
        Ok(format!("{} (configured; not probed)", self.endpoint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://html.duckduckgo.com/html/").unwrap()
    }

    #[test]
    fn links_are_unwrapped_and_ads_dropped() {
        assert_eq!(
            target(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust%2Dlang.org%2F&rut=abc",
                &base()
            )
            .as_deref(),
            Some("https://www.rust-lang.org/")
        );
        assert_eq!(
            target("https://example.com/l/?uddg=https://x.com", &base()).as_deref(),
            Some("https://example.com/l/?uddg=https://x.com")
        );
        assert_eq!(
            target("https://duckduckgo.com/y.js?ad_domain=x", &base()),
            None
        );
        assert_eq!(
            target(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad",
                &base()
            ),
            None
        );
        assert_eq!(
            target("//duckduckgo.com/l/?uddg=javascript%3Aalert(1)", &base()),
            None
        );
    }

    #[test]
    fn an_empty_or_unrelated_page_has_no_results() {
        assert_eq!(parse("<html></html>", &base()).unwrap(), Page::default());
    }
}
