//! Building upstream clients, collecting their outcomes, and JSON access helpers.

use std::time::Duration;

use fc_core::config::Config;
use fc_core::index::{SourceIssue, Sourced};
use fc_core::{ErrorCode, FcError, FcResult};
use fc_net::{PoliteClient, PoliteSettings, UpstreamError};
use serde_json::Value;

/// A client, or `None` when the source is off. The minimum interval is the larger of the operator's and the service's own.
pub(crate) fn client(
    config: &Config,
    base: &str,
    min_interval: Duration,
    concurrency: usize,
) -> Option<PoliteClient> {
    if base.is_empty() {
        return None;
    }
    let i = &config.indexes;
    let agent = if i.user_agent.is_empty() {
        &config.fetch.user_agent
    } else {
        &i.user_agent
    };
    // A mirror the operator runs is not subject to the public service's pacing.
    let public = fc_core::config_indexes::IndexBaseUrls::default();
    let is_public = [
        &public.openalex,
        &public.arxiv,
        &public.europepmc,
        &public.semantic_scholar,
        &public.uniprot,
        &public.github,
        &public.ecfr,
        &public.federal_register,
        &public.courtlistener,
        &public.govinfo,
        &public.congress,
    ]
    .into_iter()
    .any(|u| u == base);
    let interval = Duration::from_millis(i.min_interval_ms);
    let built = PoliteClient::new(
        base,
        agent,
        PoliteSettings {
            timeout: Duration::from_secs(i.timeout_secs.max(1)),
            interval: if is_public {
                interval.max(min_interval)
            } else {
                interval
            },
            concurrency,
            max_bytes: 8 * 1024 * 1024,
            cache_ttl: Duration::from_secs(i.cache_ttl_secs),
            cache_entries: i.cache_entries,
        },
    );
    // Configuration validation refuses bad URLs before this; a source that still can't be
    // built is off, like one with an empty URL.
    built
        .inspect_err(|e| tracing::error!(error = %e, base, "index source"))
        .ok()
}

/// Outcomes of several sources.
#[derive(Debug, Default)]
pub(crate) struct Gather {
    pub(crate) issues: Vec<SourceIssue>,
    ok: usize,
    errors: Vec<UpstreamError>,
}

impl Gather {
    /// Keep a source's value, or record why there is none.
    pub(crate) fn take<T>(&mut self, source: &str, result: Result<T, UpstreamError>) -> Option<T> {
        match result {
            Ok(v) => {
                self.ok += 1;
                Some(v)
            }
            Err(e) => {
                self.note(source, &e.to_string());
                self.errors.push(e);
                None
            }
        }
    }

    /// A limitation that is not a failed request.
    pub(crate) fn note(&mut self, source: &str, reason: &str) {
        let issue = SourceIssue {
            source: source.into(),
            reason: reason.into(),
        };
        if !self.issues.contains(&issue) {
            self.issues.push(issue);
        }
    }

    /// The value, unless every source failed.
    pub(crate) fn finish<T>(self, value: T) -> FcResult<Sourced<T>> {
        if self.ok == 0
            && let Some(e) = self.failure()
        {
            return Err(e);
        }
        Ok(Sourced {
            value,
            issues: self.issues,
        })
    }

    /// The error to report when nothing worked.
    pub(crate) fn failure(&self) -> Option<FcError> {
        if self.errors.is_empty() {
            return None;
        }
        let timed_out = self.errors.iter().all(|e| *e == UpstreamError::Timeout);
        let list: Vec<String> = self
            .issues
            .iter()
            .map(|i| format!("{} {}", i.source, i.reason))
            .collect();
        Some(FcError::new(
            if timed_out {
                ErrorCode::GatewayTimeout
            } else {
                ErrorCode::BadGateway
            },
            format!("No index source answered: {}", list.join(", ")),
        ))
    }
}

/// A string member, trimmed; `None` when missing or empty.
pub(crate) fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// An array member, or nothing.
pub(crate) fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The `YYYY-MM-DD` prefix of a date string.
pub(crate) fn day(s: &str) -> Option<String> {
    let d = s.get(..10)?;
    let b = d.as_bytes();
    (b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()))
    .then(|| d.to_string())
}

/// Plain text of an HTML snippet: tags dropped, the common entities decoded, spaces collapsed.
pub(crate) fn strip_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        // A `<` that opens no tag is text.
        let opens = tail[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '!'));
        match tail.find('>').filter(|_| opens) {
            Some(end) => {
                let tag = tail[1..end].trim_start_matches('/');
                let name: String = tag
                    .chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect::<String>()
                    .to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "p" | "br" | "div" | "li" | "h1" | "h2" | "h3" | "h4"
                ) {
                    out.push(' ');
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    for (from, to) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&nbsp;", " "),
        ("&hellip;", "…"),
        ("&amp;", "&"),
    ] {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_lose_markup_and_keep_text() {
        assert_eq!(
            strip_html("<p>Food &amp; <strong>drug</strong></p>\n\n<br>if a < b &lt;c&gt;"),
            "Food & drug if a < b <c>"
        );
        assert_eq!(strip_html("a <unclosed"), "a <unclosed");
    }

    #[test]
    fn days_are_validated() {
        assert_eq!(day("2021-05-11T17:50:24Z").as_deref(), Some("2021-05-11"));
        assert_eq!(day("2021"), None);
        assert_eq!(day("05/11/2021"), None);
        assert_eq!(day("ééééééé"), None);
    }

    #[test]
    fn partial_failure_is_reported_and_total_failure_is_an_error() {
        let mut g = Gather::default();
        assert_eq!(g.take::<u8>("a", Err(UpstreamError::RateLimited)), None);
        assert_eq!(g.take("b", Ok(1)), Some(1));
        let done = g.finish(()).unwrap();
        assert_eq!(done.issues[0].source, "a");
        assert_eq!(done.issues[0].reason, "rate limited");

        let mut g = Gather::default();
        g.take::<u8>("a", Err(UpstreamError::Timeout));
        assert_eq!(g.finish(()).unwrap_err().code, ErrorCode::GatewayTimeout);
        let mut g = Gather::default();
        g.take::<u8>("a", Err(UpstreamError::Timeout));
        g.take::<u8>("b", Err(UpstreamError::Status(500)));
        assert_eq!(g.finish(()).unwrap_err().code, ErrorCode::BadGateway);
        assert!(Gather::default().finish(()).is_ok());
    }
}
