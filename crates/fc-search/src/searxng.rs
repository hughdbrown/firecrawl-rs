//! SearXNG's JSON API, reached through `ServiceClient` (operator-configured, may be private).

use std::collections::HashSet;
use std::time::Duration;

use fc_core::search::{
    Past, ProviderQuery, ProviderResults, SearchHit, SearchProvider, TimeRange, Vertical,
};
use fc_core::{ErrorCode, FcError, FcResult};
use fc_net::ServiceClient;
use futures::StreamExt;
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};
use tokio_util::sync::CancellationToken;

use crate::locale;

const MAX_BODY: usize = 8 * 1024 * 1024;

/// A SearXNG instance.
#[derive(Debug, Clone)]
pub struct Searxng {
    service: ServiceClient,
    max_pages: usize,
}

#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    results: Vec<RawResult>,
    #[serde(default)]
    unresponsive_engines: Vec<Vec<serde_json::Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawResult {
    url: Option<String>,
    title: Option<String>,
    content: Option<String>,
    #[serde(rename = "publishedDate")]
    published: Option<String>,
    /// News engines put `6 days ago | Source` here.
    metadata: Option<String>,
    img_src: Option<String>,
    thumbnail: Option<String>,
    thumbnail_src: Option<String>,
    resolution: Option<String>,
}

fn unusable(reason: impl Into<String>) -> FcError {
    FcError::new(ErrorCode::ServiceUnavailable, reason)
}

/// SearXNG dates: RFC 3339, or the same without an offset (UTC).
fn parse_date(text: &str) -> Option<OffsetDateTime> {
    let text = text.trim();
    if let Ok(at) = OffsetDateTime::parse(text, &Rfc3339) {
        return Some(at.to_offset(UtcOffset::UTC));
    }
    let seconds = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
    if let Some(head) = text.get(..19)
        && let Ok(at) = PrimitiveDateTime::parse(&head.replace(' ', "T"), &seconds)
    {
        return Some(at.assume_utc());
    }
    let mut parts = text.get(..10)?.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    let day = parts.next()?.parse().ok()?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc())
}

/// The date in a `6 days ago | Source` or `1/21/2020 | Source` note.
fn date_text(metadata: &str) -> Option<String> {
    let first = metadata.split('|').next()?.trim();
    let looks_dated = first.ends_with(" ago")
        || (first.split('/').count() == 3 && first.split('/').all(|p| p.parse::<u16>().is_ok()));
    looks_dated.then(|| first.to_string())
}

/// `1920 x 1080`, `1920x1080`, `1920×1080`.
fn parse_resolution(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once(['x', 'X', '×'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// `//host/x` is how many engines write image URLs.
fn absolute(url: Option<String>) -> Option<String> {
    let url = url.filter(|u| !u.is_empty())?;
    Some(match url.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => url,
    })
}

impl RawResult {
    fn into_hit(self, vertical: Vertical) -> Option<SearchHit> {
        let image_url = if vertical == Vertical::Images {
            Some(absolute(self.img_src)?)
        } else {
            absolute(self.img_src)
                .or_else(|| absolute(self.thumbnail))
                .or_else(|| absolute(self.thumbnail_src))
        };
        Some(SearchHit {
            url: self.url.filter(|u| !u.is_empty())?,
            title: self.title.unwrap_or_default(),
            snippet: self.content.unwrap_or_default(),
            published: self.published.as_deref().and_then(parse_date),
            published_text: self.metadata.as_deref().and_then(date_text),
            image_url,
            image_size: self.resolution.as_deref().and_then(parse_resolution),
        })
    }
}

/// SearXNG gives words starting with these characters a meaning of their own (`!engine`,
/// `!!external-redirect`, `:language`, `<timeout`). Callers send plain queries, so drop them.
fn neutralize(text: &str) -> String {
    text.split_whitespace()
        .map(|word| word.trim_start_matches(['!', ':', '<', '?']))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Searxng {
    /// Use the instance at `base_url` (from configuration only).
    ///
    /// # Errors
    /// Invalid URL.
    pub fn new(
        base_url: &str,
        user_agent: &str,
        timeout: Duration,
        max_pages: usize,
    ) -> FcResult<Self> {
        Ok(Self {
            service: ServiceClient::new(base_url, user_agent, timeout)?,
            max_pages,
        })
    }

    async fn get(&self, params: &[(&str, &str)]) -> FcResult<(u16, Vec<u8>)> {
        let mut url = self.service.endpoint("search")?;
        url.query_pairs_mut().extend_pairs(params);
        let response = self.service.http().get(url).send().await.map_err(|e| {
            // reqwest's message holds the URL, and with it the query.
            tracing::debug!(error = %e.without_url(), "SearXNG request failed");
            unusable("the SearXNG server did not answer")
        })?;
        // The service client follows redirects within the service only; this one led elsewhere.
        if response.status().is_redirection() {
            return Err(unusable("SearXNG redirected to another site"));
        }
        let status = response.status().as_u16();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| unusable("the SearXNG answer broke off"))?;
            if body.len() + chunk.len() > MAX_BODY {
                return Err(unusable("the SearXNG answer is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }

    async fn page(&self, query: &ProviderQuery, text: &str, number: usize) -> FcResult<Answer> {
        let number = number.to_string();
        let mut params = vec![
            ("q", text),
            ("format", "json"),
            (
                "categories",
                match query.vertical {
                    Vertical::Web => "general",
                    Vertical::News => "news",
                    Vertical::Images => "images",
                    Vertical::Science => "science",
                },
            ),
            ("language", locale::searxng(&query.country)),
            ("safesearch", if query.safe { "2" } else { "0" }),
            ("pageno", &number),
        ];
        if let TimeRange::Past(past) = query.time {
            let range = match past {
                Past::Hour | Past::Day => "day",
                Past::Week => "week",
                Past::Month => "month",
                Past::Year => "year",
            };
            params.push(("time_range", range));
        }
        let (status, body) = self.get(&params).await?;
        match status {
            200 => serde_json::from_slice(&body)
                .map_err(|_| unusable("SearXNG did not answer with JSON")),
            403 => Err(unusable(JSON_DISABLED)),
            429 => Err(unusable("SearXNG is rate limiting this client")),
            other => Err(unusable(format!("SearXNG answered HTTP {other}"))),
        }
    }
}

const JSON_DISABLED: &str =
    "SearXNG refuses JSON; add `json` to search.formats in its settings.yml";

#[async_trait::async_trait]
impl SearchProvider for Searxng {
    fn name(&self) -> &'static str {
        "searxng"
    }

    fn supports(&self, _vertical: Vertical) -> bool {
        true
    }

    async fn search(
        &self,
        query: &ProviderQuery,
        cancel: &CancellationToken,
    ) -> FcResult<ProviderResults> {
        let text = neutralize(&query.text);
        let work = async {
            let mut seen = HashSet::new();
            let mut out = ProviderResults {
                // SearXNG has no hour or custom range.
                time_applied: matches!(
                    query.time,
                    TimeRange::Any
                        | TimeRange::Past(Past::Day | Past::Week | Past::Month | Past::Year)
                ),
                ..ProviderResults::default()
            };
            for number in 1..=self.max_pages {
                let answer = match self.page(query, &text, number).await {
                    Ok(answer) => answer,
                    Err(e) if number > 1 => {
                        out.warnings.push(format!(
                            "Only {} pages of results were read: {}.",
                            number - 1,
                            e.message
                        ));
                        break;
                    }
                    Err(e) => return Err(e),
                };
                if number == 1
                    && answer.results.is_empty()
                    && !answer.unresponsive_engines.is_empty()
                {
                    let engines: Vec<String> = answer
                        .unresponsive_engines
                        .iter()
                        .map(|engine| {
                            let parts: Vec<&str> = engine
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .collect();
                            parts.join(": ")
                        })
                        .collect();
                    return Err(unusable(format!(
                        "no SearXNG engine answered ({})",
                        engines.join(", ")
                    )));
                }
                let before = out.hits.len();
                for hit in answer
                    .results
                    .into_iter()
                    .filter_map(|r| r.into_hit(query.vertical))
                {
                    if seen.insert((hit.url.clone(), hit.image_url.clone())) {
                        out.hits.push(hit);
                    }
                }
                if out.hits.len() == before || out.hits.len() >= query.limit {
                    break;
                }
            }
            Ok(out)
        };
        tokio::select! {
            () = cancel.cancelled() => Err(FcError::new(ErrorCode::Conflict, "request cancelled")),
            result = work => result,
        }
    }

    /// Asks for JSON without a query: SearXNG checks the format first (403 when it is off) and
    /// then reports the missing query (400), so no search engine is contacted.
    async fn health(&self, cancel: &CancellationToken) -> FcResult<String> {
        let probe = self.get(&[("format", "json")]);
        let (status, _) = tokio::select! {
            () = cancel.cancelled() => {
                return Err(FcError::new(ErrorCode::Conflict, "request cancelled"));
            }
            result = probe => result?,
        };
        match status {
            200 | 400 => Ok(format!("{} answers with JSON", self.service.base())),
            403 => Err(unusable(JSON_DISABLED)),
            other => Err(unusable(format!("SearXNG answered HTTP {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn dates_and_sizes_in_every_observed_form() {
        assert_eq!(
            parse_date("2024-05-01T10:20:30"),
            Some(datetime!(2024-05-01 10:20:30 UTC))
        );
        assert_eq!(
            parse_date("2024-05-01 10:20:30.123"),
            Some(datetime!(2024-05-01 10:20:30 UTC))
        );
        assert_eq!(
            parse_date("2024-05-01T10:20:30+02:00"),
            Some(datetime!(2024-05-01 08:20:30 UTC))
        );
        assert_eq!(
            parse_date("2024-05-01"),
            Some(datetime!(2024-05-01 00:00:00 UTC))
        );
        assert_eq!(parse_date("yesterday"), None);
        assert_eq!(parse_date("2024-13-01"), None);
        assert_eq!(
            date_text("6 days ago | InfoWorld").as_deref(),
            Some("6 days ago")
        );
        assert_eq!(date_text("7/14/2020 | ZDNet").as_deref(), Some("7/14/2020"));
        assert_eq!(date_text("InfoWorld"), None);
        for text in ["1920 x 1080", "1920x1080", "1920×1080"] {
            assert_eq!(parse_resolution(text), Some((1920, 1080)));
        }
        assert_eq!(parse_resolution("large"), None);
    }

    #[test]
    fn searxng_query_syntax_is_neutralized() {
        assert_eq!(
            neutralize("!!g !wp :fr <3 ?x css !important site:a.com -site:b.com"),
            "g wp fr 3 x css important site:a.com -site:b.com"
        );
        assert_eq!(neutralize("! rust"), "rust");
    }
}
