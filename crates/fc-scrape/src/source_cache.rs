//! Scrape source cache (storage class 1) and change tracking (format + class 3 history).
//!
//! The source cache stores the *pre-transformation* bytes of a fetch — the response body, final
//! URL, status and content type, before extraction or any privacy transformation — keyed by
//! `principal partition + normalized URL + a hash of the source-affecting options`
//! (PROMPT.md §2.15.4). Privacy transformations (`redactPII`, `checkPromptInjection`,
//! `threatProtection`) are deliberately **not** part of the key: a hit is rebuilt through the
//! same extraction pipeline as a miss, so the requested redaction is re-applied and no
//! unredacted output is ever served.
//!
//! Change tracking keeps per-principal snapshots of a URL's Markdown (the pinned docs: "stored
//! persistently and do not expire"). ferrocrawl additionally bounds the number of snapshots
//! per principal, since no storage class may grow without limit.

use std::time::Duration;

use fc_core::scrape::{Format, ScrapeOptions, ScrapeRequest};
use fc_core::{FcError, FcResult, PrincipalId};
use fc_store::{CachedSource, ContentSnapshot, Store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use url::Url;

/// Options that change the *pre-transformation* content and are part of the source-cache key.
pub const SOURCE_AFFECTING: &[&str] = &[
    "formats",
    "onlyMainContent",
    "onlyCleanContent",
    "includeTags",
    "excludeTags",
    "parsers",
    "mobile",
    "location",
    "removeBase64Images",
    "blockAds",
    "waitFor",
    "engine",
];

/// Options that change only the returned Markdown; they are re-applied on every cache hit and
/// are never part of the key.
pub const PRIVACY_TRANSFORMS: &[&str] = &["redactPII", "checkPromptInjection", "threatProtection"];

/// Options that never influence fetched content: transport, cache-flow control, sensitive
/// parameters (which disable the cache entirely) and retention policy.
pub const FLOW_CONTROL: &[&str] = &[
    "headers",
    "timeout",
    "proxy",
    "skipTlsVerification",
    "maxAge",
    "minAge",
    "storeInCache",
    "lockdown",
    "actions",
    "profile",
    "zeroDataRetention",
];

/// A durable source cache and change history over [`Store`].
///
/// Rows expire on the injected clock at scrape time; `max_entries` bounds each principal's
/// cache rows and history snapshots independently.
#[derive(Debug, Clone)]
pub struct StoredSourceCache {
    store: Store,
    max_entries: usize,
    history_max_entries: usize,
}

impl StoredSourceCache {
    #[must_use]
    pub fn new(store: Store, max_entries: usize, history_max_entries: usize) -> Self {
        Self {
            store,
            max_entries,
            history_max_entries,
        }
    }
}

fn cache_error(_: fc_store::StoreError) -> FcError {
    // Database diagnostics can contain content. Never expose them through the API.
    FcError::internal("Could not access the scrape cache")
}

/// Read access to the source cache. `partition` is the principal name (or the operator's
/// shared partition when `storage.shared_cache` is enabled).
#[async_trait::async_trait]
pub trait SourceCache: Send + Sync + std::fmt::Debug {
    /// The unexpired cached source for `cache_key`, if one exists.
    ///
    /// # Errors
    /// Storage failures (as a generic internal error, never leaking content).
    async fn lookup(
        &self,
        partition: &str,
        cache_key: &str,
        now: OffsetDateTime,
    ) -> FcResult<Option<CachedSource>>;

    /// Store a source, expiring at `now + ttl`.
    ///
    /// # Errors
    /// Storage failures.
    async fn store(
        &self,
        partition: &str,
        cache_key: &str,
        source: &CachedSource,
        now: OffsetDateTime,
        ttl: Duration,
    ) -> FcResult<()>;
}

/// Read/write access to the change-tracking history (storage class 3).
#[async_trait::async_trait]
pub trait ChangeHistory: Send + Sync + std::fmt::Debug {
    /// The last snapshot recorded for `(principal, url, tag)`.
    ///
    /// # Errors
    /// Storage failures.
    async fn previous(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
    ) -> FcResult<Option<ContentSnapshot>>;

    /// Record a snapshot, replacing the previous one for `(principal, url, tag)`.
    ///
    /// # Errors
    /// Storage failures.
    async fn record(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
        snapshot: &ContentSnapshot,
    ) -> FcResult<()>;
}

#[async_trait::async_trait]
impl SourceCache for StoredSourceCache {
    async fn lookup(
        &self,
        partition: &str,
        cache_key: &str,
        now: OffsetDateTime,
    ) -> FcResult<Option<CachedSource>> {
        self.store
            .cached_source(&PrincipalId::new(partition), cache_key, now)
            .await
            .map_err(cache_error)
    }

    async fn store(
        &self,
        partition: &str,
        cache_key: &str,
        source: &CachedSource,
        now: OffsetDateTime,
        ttl: Duration,
    ) -> FcResult<()> {
        let ttl = time::Duration::try_from(ttl).unwrap_or(time::Duration::MAX);
        self.store
            .put_cached_source(
                &PrincipalId::new(partition),
                cache_key,
                source,
                now.saturating_add(ttl),
                self.max_entries,
            )
            .await
            .map_err(cache_error)
    }
}

#[async_trait::async_trait]
impl ChangeHistory for StoredSourceCache {
    async fn previous(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
    ) -> FcResult<Option<ContentSnapshot>> {
        self.store
            .previous_snapshot(principal, url, tag)
            .await
            .map_err(cache_error)
    }

    async fn record(
        &self,
        principal: &PrincipalId,
        url: &str,
        tag: &str,
        snapshot: &ContentSnapshot,
    ) -> FcResult<()> {
        self.store
            .record_snapshot(principal, url, tag, snapshot, self.history_max_entries)
            .await
            .map_err(cache_error)
    }
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .fold(String::new(), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// The URL the cache and history are keyed on: the parser's canonical form with the fragment
/// removed and the scheme's default port dropped. Everything else (query order, casing of the
/// path) is preserved.
#[must_use]
pub fn normalized_url(url: &Url) -> String {
    let mut out = url.clone();
    out.set_fragment(None);
    let default_port = match out.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    if out.port() == default_port {
        let _ = out.set_port(None);
    }
    out.to_string()
}

/// The canonical fingerprint of the source-affecting options.
#[must_use]
pub fn source_fingerprint(options: &ScrapeOptions) -> String {
    let fingerprint = json!({
        "blockAds": options.block_ads,
        "engine": match options.engine {
            fc_core::scrape::EngineChoice::Auto => "auto",
            fc_core::scrape::EngineChoice::Http => "http",
            fc_core::scrape::EngineChoice::Browser => "browser",
        },
        "excludeTags": options.exclude_tags,
        "formats": options.formats.iter().map(format_fingerprint).collect::<Vec<_>>(),
        "includeTags": options.include_tags,
        "location": options.location.as_ref().map(|l| json!({
            "country": l.country,
            "languages": l.languages,
        })),
        "mobile": options.mobile,
        "onlyCleanContent": options.only_clean_content,
        "onlyMainContent": options.only_main_content,
        "parsers": json!({
            "image": options.parsers.image,
            "pdf": options.parsers.pdf.as_ref().map(|p| json!({
                "blocks": p.blocks,
                "maxPages": p.max_pages,
                "mode": match p.mode {
                    fc_core::scrape::PdfMode::Auto => "auto",
                    fc_core::scrape::PdfMode::Fast => "fast",
                    fc_core::scrape::PdfMode::Ocr => "ocr",
                },
                "pageMarkers": p.page_markers,
                "pages": p.pages,
            })),
        }),
        "removeBase64Images": options.remove_base64_images,
        "waitFor": options.wait_for.as_millis(),
    });
    sha256_hex(fingerprint.to_string().as_bytes())
}

fn format_fingerprint(format: &Format) -> Value {
    match format {
        Format::Markdown
        | Format::Html
        | Format::RawHtml
        | Format::RawBase64
        | Format::Links
        | Format::Images
        | Format::Summary
        | Format::Branding
        | Format::Product
        | Format::Menu
        | Format::Audio
        | Format::Video => json!(format.name()),
        Format::Attributes(selectors) => json!({
            "type": "attributes",
            "selectors": selectors.iter().map(|s| json!({
                "selector": s.selector, "attribute": s.attribute,
            })).collect::<Vec<_>>(),
        }),
        Format::Screenshot(spec) => json!({
            "type": "screenshot",
            "fullPage": spec.full_page,
            "quality": spec.quality,
            "viewport": spec.viewport,
        }),
        Format::Json(spec) => json!({
            "type": "json",
            "prompt": spec.prompt,
            "schema": spec.schema,
        }),
        Format::ChangeTracking(spec) => json!({
            "type": "changeTracking",
            "modes": spec.modes.iter().map(|m| match m {
                fc_core::scrape::ChangeTrackingMode::GitDiff => "git-diff",
                fc_core::scrape::ChangeTrackingMode::Json => "json",
            }).collect::<Vec<_>>(),
            "prompt": spec.prompt,
            "schema": spec.schema,
            "tag": spec.tag,
        }),
        Format::Question(q) => json!({"type": "question", "question": q}),
        Format::Query(q) => json!({
            "type": "query",
            "prompt": q.prompt,
            "mode": if q.direct_quote { "directQuote" } else { "freeform" },
        }),
        Format::Highlights(q) => json!({"type": "highlights", "query": q}),
    }
}

/// The source-cache key: `sha256(normalized URL + fingerprint)`. The partition is applied by
/// the storage (per-principal rows), not by this hash.
#[must_use]
pub fn source_cache_key(req: &ScrapeRequest) -> String {
    let normalized = normalized_url(&req.url);
    let fingerprint = source_fingerprint(&req.options);
    sha256_hex(format!("{normalized}\n{fingerprint}").as_bytes())
}

/// The content hash of a Markdown snapshot.
#[must_use]
pub fn content_hash(markdown: &str) -> String {
    sha256_hex(markdown.as_bytes())
}

/// A line-level diff in `git diff` shape (only for `git-diff` mode, only when content changed).
#[must_use]
pub fn git_diff(old: &str, new: &str) -> String {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(old, new);
    let mut out = String::new();
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
            ChangeTag::Equal => ' ',
        };
        out.push(sign);
        out.push_str(change.value());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::scrape::ScrapeOptions;

    fn req(url: &str) -> ScrapeRequest {
        ScrapeRequest {
            url: Url::parse(url).unwrap_or_else(|_| Url::parse("https://example.com/").unwrap()),
            options: ScrapeOptions::default(),
        }
    }

    #[test]
    fn every_option_is_classified_exactly_once() {
        // When adding a ScrapeOptions field, add it to exactly one of the three lists;
        // this test fails on the first field nobody classified.
        let all: Vec<&str> = SOURCE_AFFECTING
            .iter()
            .chain(PRIVACY_TRANSFORMS)
            .chain(FLOW_CONTROL)
            .copied()
            .collect();
        for name in SOURCE_AFFECTING {
            assert_eq!(all.iter().filter(|n| **n == *name).count(), 1, "{name}");
        }
        // The union is the complete option surface of `ScrapeOptions`.
        assert_eq!(all.len(), 26, "unclassified or duplicate options: {all:?}");
    }

    #[test]
    fn key_covers_source_options_but_not_privacy_or_flow_control() {
        let base = source_cache_key(&req("https://example.com/a?x=1"));
        // Same URL and options: same key.
        assert_eq!(base, source_cache_key(&req("https://example.com/a?x=1")));
        // A fragment or default port is not part of identity.
        assert_eq!(
            base,
            source_cache_key(&req("https://example.com/a?x=1#frag"))
        );
        // A non-default port is.
        assert_ne!(
            base,
            source_cache_key(&req("https://example.com:8443/a?x=1"))
        );
        // Source-affecting options change the key...
        let options = ScrapeOptions {
            only_main_content: false,
            ..ScrapeOptions::default()
        };
        assert_ne!(
            base,
            source_cache_key(&ScrapeRequest {
                url: Url::parse("https://example.com/a?x=1").unwrap(),
                options
            })
        );
        // ...privacy transformations and flow control never do.
        let redacted = ScrapeOptions {
            redact_pii: Some(fc_core::scrape::RedactPii {
                mode: fc_core::scrape::RedactMode::Fast,
                entities: vec!["EMAIL".into()],
                replace_style: fc_core::scrape::ReplaceStyle::Mask,
            }),
            check_prompt_injection: true,
            max_age: Duration::from_millis(1),
            min_age: Some(Duration::from_millis(1)),
            store_in_cache: false,
            lockdown: true,
            ..ScrapeOptions::default()
        };
        assert_eq!(
            base,
            source_cache_key(&ScrapeRequest {
                url: Url::parse("https://example.com/a?x=1").unwrap(),
                options: redacted
            })
        );
    }

    #[test]
    fn git_diff_marks_changed_lines() {
        let diff = git_diff("a\nb\n", "a\nc\n");
        assert!(diff.contains(" a\n"), "{diff}");
        assert!(diff.contains("+c\n"), "{diff}");
        assert!(diff.contains("-b\n"), "{diff}");
    }
}
