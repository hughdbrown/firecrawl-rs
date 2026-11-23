//! URL identity (`PROMPT.md` §2.15.3): what was requested, what is fetched, and the key the
//! crawl de-duplicates on. The three are deliberately separate values.
//!
//! - The fetch URL is the parser-canonical URL with the fragment removed and nothing else.
//! - The dedup key is derived by [`DedupPolicy`]. By default it equals the fetch URL (query
//!   parameters, their order and repeats are preserved), with one exception: an empty query
//!   (`/a?`) keys the same as no query.
//! - Everything beyond that is opt-in: `ignoreQueryParameters`, tracking-parameter stripping,
//!   `/path` ≡ `/path/` ≡ `/path/index.html`, and v1's `deduplicateSimilarURLs`.
//!
//! Equivalences that are *observed* rather than assumed (a redirect, a same-host
//! `<link rel=canonical>`) are recorded as frontier aliases by the engine step, not here.

use fc_core::{ErrorCode, FcError, FcResult};
use url::Url;

/// How the crawl de-duplication key is derived. `Default` is the strict policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DedupPolicy {
    /// `ignoreQueryParameters`: the query string does not distinguish URLs.
    pub ignore_query_parameters: bool,
    /// Opt-in: drop well-known tracking parameters (`utm_*`, `gclid`, `fbclid`, ...) from the
    /// key. Other parameters keep their order and repeats.
    pub strip_tracking_parameters: bool,
    /// Opt-in (operator): `/path`, `/path/` and `/path/index.html` share a key without a
    /// redirect having been observed.
    pub merge_slash_and_index: bool,
    /// v1 `deduplicateSimilarURLs`: additionally ignore the scheme and a leading `www.`
    /// (implies [`DedupPolicy::merge_slash_and_index`]).
    pub similar_urls: bool,
}

/// A URL as requested, as fetched and as de-duplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlIdentity {
    /// Exactly what the caller sent (after WHATWG parsing).
    pub requested_url: Url,
    /// What we request: parser-canonicalized, fragment stripped, nothing else.
    pub fetch_url: Url,
    /// Crawl de-duplication key, derived by an explicit, configurable policy.
    pub dedup_key: String,
}

impl UrlIdentity {
    /// Identity of an already-parsed URL.
    #[must_use]
    pub fn new(requested_url: Url, policy: &DedupPolicy) -> Self {
        let fetch_url = fetch_url(&requested_url);
        let dedup_key = dedup_key(&fetch_url, policy);
        Self {
            requested_url,
            fetch_url,
            dedup_key,
        }
    }

    /// Parse `raw` (resolved against `base` when given) into an identity.
    ///
    /// # Errors
    /// `INVALID_URL` when the URL does not parse or is not `http(s)`.
    pub fn parse(raw: &str, base: Option<&Url>, policy: &DedupPolicy) -> FcResult<Self> {
        let parsed = match base {
            Some(base) => base.join(raw),
            None => Url::parse(raw),
        }
        .map_err(|e| FcError::new(ErrorCode::InvalidUrl, format!("invalid URL `{raw}`: {e}")))?;
        if !is_http(&parsed) {
            return Err(FcError::new(
                ErrorCode::InvalidUrl,
                format!("unsupported URL scheme `{}`", parsed.scheme()),
            ));
        }
        Ok(Self::new(parsed, policy))
    }
}

/// Whether the URL is `http` or `https` with a host.
#[must_use]
pub fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

/// The URL we request: the parser's canonical form with the fragment removed.
#[must_use]
pub fn fetch_url(url: &Url) -> Url {
    let mut out = url.clone();
    out.set_fragment(None);
    out
}

/// Tracking parameters removed by [`DedupPolicy::strip_tracking_parameters`].
const TRACKING_PARAMS: &[&str] = &[
    "gclid", "dclid", "gbraid", "wbraid", "fbclid", "msclkid", "yclid", "twclid", "igshid",
    "mc_cid", "mc_eid", "_hsenc", "_hsmi", "_ga", "_gl",
];

fn is_tracking_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_") || TRACKING_PARAMS.contains(&name.as_str())
}

const INDEX_FILES: &[&str] = &["/index.html", "/index.htm", "/index.php"];

/// Collapse `/path/`, `/path/index.html` to `/path` (and the root to `/`). Runs to a fixpoint
/// so the result is stable under re-application.
fn merged_path(path: &str) -> &str {
    let mut p = path;
    loop {
        let trimmed = p.trim_end_matches('/');
        let stripped = INDEX_FILES
            .iter()
            .find_map(|suffix| strip_suffix_ignore_case(trimmed, suffix));
        match stripped {
            Some(rest) => p = rest,
            None => {
                p = trimmed;
                break;
            }
        }
    }
    if p.is_empty() { "/" } else { p }
}

fn strip_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    let (head, tail) = (s.get(..cut)?, s.get(cut..)?);
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

/// Strip leading `www.` labels while a dotted name remains (`www.a.com` → `a.com`; `www.com`
/// is left alone). Shared with the scope rules, which treat the `www` variant as the same site.
#[must_use]
pub fn strip_www(host: &str) -> &str {
    let mut h = host;
    while let Some(rest) = h.strip_prefix("www.") {
        if rest.contains('.') {
            h = rest;
        } else {
            break;
        }
    }
    h
}

fn key_query(url: &Url, policy: &DedupPolicy) -> Option<String> {
    if policy.ignore_query_parameters {
        return None;
    }
    let raw = url.query().filter(|q| !q.is_empty())?;
    if !policy.strip_tracking_parameters {
        return Some(raw.to_string());
    }
    let kept: Vec<&str> = raw
        .split('&')
        .filter(|pair| !is_tracking_param(pair.split('=').next().unwrap_or_default()))
        .collect();
    let joined = kept.join("&");
    (!joined.is_empty()).then_some(joined)
}

/// Derive the crawl de-duplication key for `url` under `policy`.
///
/// The key is itself a parseable URL string and the derivation is idempotent:
/// `dedup_key(parse(dedup_key(u))) == dedup_key(u)`.
#[must_use]
pub fn dedup_key(url: &Url, policy: &DedupPolicy) -> String {
    let merge = policy.merge_slash_and_index || policy.similar_urls;
    let path = if merge {
        merged_path(url.path())
    } else {
        url.path()
    };
    let query = key_query(url, policy);

    let mut key = String::with_capacity(url.as_str().len());
    let host = url.host_str().unwrap_or_default();
    // `Url::port` is `None` for the scheme's default port, so `:80` on http never appears.
    let mut port = url.port();
    if policy.similar_urls && is_http(url) {
        // Scheme-insensitive: both schemes key as https; an explicit 443 is https's default.
        key.push_str("https://");
        if port == Some(443) {
            port = None;
        }
    } else {
        key.push_str(url.scheme());
        key.push_str("://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        key.push_str(url.username());
        if let Some(password) = url.password() {
            key.push(':');
            key.push_str(password);
        }
        key.push('@');
    }
    key.push_str(if policy.similar_urls {
        strip_www(host)
    } else {
        host
    });
    if let Some(port) = port {
        key.push(':');
        key.push_str(&port.to_string());
    }
    key.push_str(path);
    if let Some(query) = query {
        key.push('?');
        key.push_str(&query);
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn key(raw: &str, policy: &DedupPolicy) -> String {
        dedup_key(&fetch_url(&Url::parse(raw).unwrap()), policy)
    }

    #[test]
    fn fetch_url_only_drops_the_fragment() {
        let id = UrlIdentity::new(
            Url::parse("HTTP://Example.COM:80/a/../b/?z=1&a=2&z=3#frag").unwrap(),
            &DedupPolicy::default(),
        );
        assert_eq!(
            id.requested_url.as_str(),
            "http://example.com/b/?z=1&a=2&z=3#frag"
        );
        // Repeated parameters and their order survive; only the fragment goes.
        assert_eq!(id.fetch_url.as_str(), "http://example.com/b/?z=1&a=2&z=3");
        assert_eq!(id.dedup_key, "http://example.com/b/?z=1&a=2&z=3");
    }

    #[test]
    fn default_policy_keeps_urls_distinct() {
        let p = DedupPolicy::default();
        // Fragments, default ports, host case and dot segments are parser-level.
        assert_eq!(
            key("https://a.test/x#one", &p),
            key("https://a.test/x#two", &p)
        );
        assert_eq!(key("https://A.test:443/x", &p), key("https://a.test/x", &p));
        assert_eq!(key("https://a.test/x?", &p), key("https://a.test/x", &p));
        // Everything else distinguishes.
        for (a, b) in [
            ("https://a.test/x", "https://a.test/x/"),
            ("https://a.test/x/", "https://a.test/x/index.html"),
            ("https://a.test/x", "https://a.test/X"),
            ("https://a.test/x", "http://a.test/x"),
            ("https://a.test/x", "https://www.a.test/x"),
            ("https://a.test/x?a=1&b=2", "https://a.test/x?b=2&a=1"),
            ("https://a.test/x?a=1", "https://a.test/x?a=1&a=1"),
            ("https://a.test/x?utm_source=n", "https://a.test/x"),
            ("https://a.test:8443/x", "https://a.test/x"),
        ] {
            assert_ne!(key(a, &p), key(b, &p), "{a} vs {b}");
        }
    }

    #[test]
    fn ignore_query_parameters_affects_only_the_key() {
        let p = DedupPolicy {
            ignore_query_parameters: true,
            ..DedupPolicy::default()
        };
        let id = UrlIdentity::parse("https://a.test/x?page=2", None, &p).unwrap();
        assert_eq!(id.fetch_url.as_str(), "https://a.test/x?page=2");
        assert_eq!(id.dedup_key, "https://a.test/x");
        assert_eq!(key("https://a.test/x?page=3", &p), id.dedup_key);
        assert_ne!(key("https://a.test/x/", &p), id.dedup_key);
    }

    #[test]
    fn tracking_parameters_are_stripped_only_on_opt_in() {
        let p = DedupPolicy {
            strip_tracking_parameters: true,
            ..DedupPolicy::default()
        };
        assert_eq!(
            key("https://a.test/x?b=2&UTM_source=n&a=1&gclid=9&a=1", &p),
            "https://a.test/x?b=2&a=1&a=1"
        );
        assert_eq!(key("https://a.test/x?fbclid=1", &p), "https://a.test/x");
    }

    #[test]
    fn slash_and_index_merge_is_opt_in() {
        let p = DedupPolicy {
            merge_slash_and_index: true,
            ..DedupPolicy::default()
        };
        for raw in [
            "https://a.test/x",
            "https://a.test/x/",
            "https://a.test/x/index.html",
            "https://a.test/x/INDEX.HTM",
            "https://a.test/x/index.html/",
        ] {
            assert_eq!(key(raw, &p), "https://a.test/x", "{raw}");
        }
        assert_eq!(key("https://a.test/index.php", &p), "https://a.test/");
        assert_eq!(key("https://a.test/x/?q=1", &p), "https://a.test/x?q=1");
        // Scheme and www still distinguish.
        assert_ne!(key("http://a.test/x", &p), key("https://a.test/x", &p));
    }

    #[test]
    fn similar_urls_ignore_scheme_and_www() {
        let p = DedupPolicy {
            similar_urls: true,
            ..DedupPolicy::default()
        };
        for raw in [
            "https://a.test/x",
            "http://a.test/x/",
            "http://www.a.test/x/index.html",
            "https://WWW.a.test:443/x",
            "http://a.test:443/x",
        ] {
            assert_eq!(key(raw, &p), "https://a.test/x", "{raw}");
        }
        assert_eq!(key("http://a.test:8080/x", &p), "https://a.test:8080/x");
        assert_eq!(key("https://www.test/", &p), "https://www.test/");
    }

    #[test]
    fn parse_rejects_non_http_and_resolves_relative() {
        let p = DedupPolicy::default();
        assert_eq!(
            UrlIdentity::parse("mailto:a@b.test", None, &p)
                .unwrap_err()
                .code,
            ErrorCode::InvalidUrl
        );
        assert_eq!(
            UrlIdentity::parse("::", None, &p).unwrap_err().code,
            ErrorCode::InvalidUrl
        );
        let base = Url::parse("https://a.test/docs/start").unwrap();
        assert_eq!(
            UrlIdentity::parse("../x#f", Some(&base), &p)
                .unwrap()
                .fetch_url
                .as_str(),
            "https://a.test/x"
        );
    }

    fn arb_policy() -> impl Strategy<Value = DedupPolicy> {
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(a, b, c, d)| {
            DedupPolicy {
                ignore_query_parameters: a,
                strip_tracking_parameters: b,
                merge_slash_and_index: c,
                similar_urls: d,
            }
        })
    }

    fn arb_url() -> impl Strategy<Value = String> {
        let host = prop_oneof![
            Just("a.test".to_string()),
            Just("www.a.test".to_string()),
            Just("www.www.a.test".to_string()),
            Just("WWW.Example.COM".to_string()),
            Just("www.test".to_string()),
            Just("127.0.0.1".to_string()),
            Just("[::1]".to_string()),
            Just("user:pw@a.test".to_string()),
            "[a-z]{1,8}(\\.[a-z]{1,5}){0,3}",
        ];
        let port = prop_oneof![
            Just(String::new()),
            Just(":80".to_string()),
            Just(":443".to_string()),
            Just(":8080".to_string()),
        ];
        let segment = prop_oneof![
            Just("index.html".to_string()),
            Just("index.php".to_string()),
            Just("..".to_string()),
            Just(".".to_string()),
            Just(String::new()),
            "[a-zA-Z0-9%._~ -]{0,6}",
        ];
        let param = prop_oneof![
            Just("utm_source=x".to_string()),
            Just("gclid=1".to_string()),
            Just(String::new()),
            "[a-z&=%+]{0,8}",
        ];
        (
            prop_oneof![Just("http"), Just("https"), Just("HTTP")],
            host,
            port,
            proptest::collection::vec(segment, 0..5),
            proptest::option::of(proptest::collection::vec(param, 0..4)),
            proptest::option::of("[a-z#?/]{0,5}"),
        )
            .prop_map(|(scheme, host, port, segments, query, fragment)| {
                let mut s = format!("{scheme}://{host}{port}");
                for seg in segments {
                    s.push('/');
                    s.push_str(&seg);
                }
                if let Some(q) = query {
                    s.push('?');
                    s.push_str(&q.join("&"));
                }
                if let Some(f) = fragment {
                    s.push('#');
                    s.push_str(&f);
                }
                s
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// The key is a parseable URL and deriving the key of a key changes nothing.
        #[test]
        fn dedup_key_derivation_is_idempotent(raw in arb_url(), policy in arb_policy()) {
            let Ok(url) = Url::parse(&raw) else { return Ok(()); };
            let first = dedup_key(&fetch_url(&url), &policy);
            let reparsed = Url::parse(&first);
            prop_assert!(reparsed.is_ok(), "key `{}` of `{}` does not parse", first, raw);
            let second = dedup_key(&fetch_url(&reparsed.unwrap()), &policy);
            prop_assert_eq!(&first, &second, "raw `{}`", raw);
        }

        /// The fetch URL never differs from the parsed URL except for the fragment, and
        /// identity construction is stable when fed its own fetch URL.
        #[test]
        fn fetch_url_is_parser_form_minus_fragment(raw in arb_url(), policy in arb_policy()) {
            let Ok(url) = Url::parse(&raw) else { return Ok(()); };
            let id = UrlIdentity::new(url.clone(), &policy);
            let mut expected = url;
            expected.set_fragment(None);
            prop_assert_eq!(&id.fetch_url, &expected);
            let again = UrlIdentity::new(id.fetch_url.clone(), &policy);
            prop_assert_eq!(again.fetch_url, id.fetch_url);
            prop_assert_eq!(again.dedup_key, id.dedup_key);
        }
    }
}
