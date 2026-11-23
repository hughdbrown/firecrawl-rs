//! Sitemap discovery: robots.txt `Sitemap:` lines plus well-known locations, sitemap indexes,
//! gzip, and a tolerant parser — all under explicit budgets.
//!
//! - Every fetch goes through [`TargetFetcher`] (egress policy, redirect checks, byte caps).
//! - `max_depth` bounds index recursion; `max_urls` bounds the `<loc>` entries read in total
//!   (pages *and* child sitemaps, so it also bounds the number of fetches); `max_bytes` bounds
//!   each document both on the wire and after gzip decompression.
//! - A document that is cut off (by a cap or by malformed XML) contributes the entries read
//!   up to that point; nothing here fails the crawl.
//! - Only URLs on the start site or its subdomain family are returned ("same-scope"
//!   filtering); callers narrow further with their own scope rules.

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::{ErrorCode, FcError, FcResult};
use fc_net::{FetchRequest, TargetFetcher};
use quick_xml::Reader;
use quick_xml::events::Event;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::identity::{fetch_url, is_http};
use crate::scope::{SiteClass, site_class};

/// The sitemap protocol's size limit for one (uncompressed) document.
pub const SITEMAP_PROTOCOL_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Budgets for one discovery run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SitemapBudget {
    /// Maximum index nesting: a sitemap listed by an index is one level deeper than the index.
    pub max_depth: usize,
    /// Maximum `<loc>` entries read over the whole run.
    pub max_urls: usize,
    /// Maximum size of one document, compressed and decompressed.
    pub max_bytes: u64,
    /// Deadline for one sitemap fetch.
    pub fetch_deadline: Duration,
}

impl SitemapBudget {
    /// Budgets from the server configuration (`budgets.max_sitemap_depth`,
    /// `budgets.max_sitemap_urls`, and `fetch.max_response_bytes` capped at the protocol's
    /// 50 MiB).
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            max_depth: config.budgets.max_sitemap_depth,
            max_urls: config.budgets.max_sitemap_urls,
            max_bytes: config
                .fetch
                .max_response_bytes
                .min(SITEMAP_PROTOCOL_MAX_BYTES),
            fetch_deadline: Duration::from_secs(30),
        }
    }
}

/// The `<loc>` entries of one sitemap document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSitemap {
    /// `<url><loc>` entries (or the lines of a plain-text sitemap), in document order.
    pub pages: Vec<String>,
    /// `<sitemap><loc>` entries of a sitemap index.
    pub sitemaps: Vec<String>,
    /// The document was malformed or cut off, or `max_entries` was reached; the entries
    /// above are what was read before that point.
    pub truncated: bool,
}

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Decompress a gzip body (detected by magic bytes, so `.xml.gz` files and mislabelled
/// responses both work), reading at most `max_bytes` of output. Returns the bytes and whether
/// the output was cut off (by the cap or a corrupt stream).
#[must_use]
pub fn gunzip_capped(body: &[u8], max_bytes: u64) -> (Cow<'_, [u8]>, bool) {
    if !body.starts_with(&GZIP_MAGIC) {
        return (Cow::Borrowed(body), false);
    }
    let mut out = Vec::new();
    let mut decoder = flate2::read::MultiGzDecoder::new(body).take(max_bytes.saturating_add(1));
    let failed = decoder.read_to_end(&mut out).is_err();
    let over = out.len() as u64 > max_bytes;
    if over {
        out.truncate(usize::try_from(max_bytes).unwrap_or(usize::MAX));
    }
    (Cow::Owned(out), failed || over)
}

fn local_name(raw: &[u8]) -> Vec<u8> {
    let local = raw.rsplit(|b| *b == b':').next().unwrap_or(raw);
    local.to_ascii_lowercase()
}

/// Parse a sitemap document: `<urlset>`, `<sitemapindex>`, or a plain-text list of URLs.
///
/// Tolerant by design: namespaces and unknown elements are ignored, CDATA and entity
/// references are decoded, extension locs such as `<image:loc>` are not mistaken for pages,
/// and a malformed document yields the entries read before the error. At most `max_entries`
/// entries are returned.
#[must_use]
pub fn parse_sitemap(body: &[u8], max_entries: usize) -> ParsedSitemap {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with('<') {
        return parse_text_sitemap(trimmed, max_entries);
    }
    let mut parsed = ParsedSitemap::default();
    let mut reader = Reader::from_str(trimmed);
    let config = reader.config_mut();
    config.check_end_names = false;
    config.allow_unmatched_ends = true;
    config.allow_dangling_amp = true;
    // Local names of the open elements; `Some(text)` while inside a `<loc>` we care about.
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut loc: Option<(bool, String)> = None;
    loop {
        let event = match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(event) => event,
            Err(_) => {
                parsed.truncated = true;
                break;
            }
        };
        match event {
            Event::Start(start) => {
                let name = local_name(start.name().as_ref().as_bytes());
                // Only a `loc` directly inside `url` / `sitemap` counts, so extension
                // elements such as `<image:image><image:loc>` are not taken for pages.
                if name == b"loc" {
                    loc = match stack.last().map(Vec::as_slice) {
                        Some(b"url") => Some((false, String::new())),
                        Some(b"sitemap") => Some((true, String::new())),
                        _ => None,
                    };
                }
                // Bound the stack so pathological nesting cannot grow memory.
                if stack.len() < 64 {
                    stack.push(name);
                } else {
                    parsed.truncated = true;
                    break;
                }
            }
            Event::End(_) => {
                stack.pop();
                if let Some((is_sitemap, text)) = loc.take() {
                    let text = text.trim();
                    if !text.is_empty() {
                        if parsed.pages.len() + parsed.sitemaps.len() >= max_entries {
                            parsed.truncated = true;
                            break;
                        }
                        if is_sitemap {
                            parsed.sitemaps.push(text.to_string());
                        } else {
                            parsed.pages.push(text.to_string());
                        }
                    }
                }
            }
            Event::Text(t) => {
                if let Some((_, text)) = &mut loc {
                    push_capped(text, &t);
                }
            }
            Event::CData(t) => {
                if let Some((_, text)) = &mut loc {
                    push_capped(text, &t);
                }
            }
            Event::GeneralRef(r) => {
                if let Some((_, text)) = &mut loc {
                    let resolved = match r.resolve_char_ref() {
                        Ok(Some(c)) => Some(c),
                        _ => match &*r {
                            "amp" => Some('&'),
                            "lt" => Some('<'),
                            "gt" => Some('>'),
                            "quot" => Some('"'),
                            "apos" => Some('\''),
                            _ => None,
                        },
                    };
                    if let Some(c) = resolved {
                        let mut buf = [0u8; 4];
                        push_capped(text, c.encode_utf8(&mut buf));
                    }
                }
            }
            _ => {}
        }
    }
    parsed
}

/// URLs are bounded in practice; cap what one `<loc>` can accumulate.
const MAX_LOC_CHARS: usize = 8192;

fn push_capped(text: &mut String, more: &str) {
    if text.len() + more.len() <= MAX_LOC_CHARS {
        text.push_str(more);
    }
}

fn parse_text_sitemap(text: &str, max_entries: usize) -> ParsedSitemap {
    let mut parsed = ParsedSitemap::default();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.len() > MAX_LOC_CHARS
            || !(line.starts_with("http://") || line.starts_with("https://"))
        {
            continue;
        }
        if parsed.pages.len() >= max_entries {
            parsed.truncated = true;
            break;
        }
        parsed.pages.push(line.to_string());
    }
    parsed
}

/// What a discovery run found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SitemapReport {
    /// Page URLs on the start site or its subdomain family: fragment-free, de-duplicated,
    /// in discovery order.
    pub urls: Vec<Url>,
    /// Sitemap documents that were fetched and parsed, in fetch order.
    pub fetched: Vec<String>,
    /// A budget was hit or a document was cut off; `urls` may be incomplete.
    pub truncated: bool,
    /// Human-readable notes about skipped or truncated documents.
    pub warnings: Vec<String>,
}

/// Options for one discovery run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SitemapRequest {
    /// `Sitemap:` lines from the site's robots.txt (see [`crate::plan::RobotsGate::sitemaps`]).
    pub declared: Vec<String>,
    /// `User-Agent` for the fetches; the server default when `None`.
    pub user_agent: Option<String>,
    /// ISO country for country-tagged proxy pools.
    pub country: Option<String>,
    /// `Accept-Language` for the fetches.
    pub accept_language: Option<String>,
}

/// Fetches and walks a site's sitemaps.
#[derive(Debug, Clone)]
pub struct SitemapFetcher {
    fetcher: TargetFetcher,
    budget: SitemapBudget,
}

impl SitemapFetcher {
    /// A walker using `fetcher` for every request.
    #[must_use]
    pub fn new(fetcher: TargetFetcher, budget: SitemapBudget) -> Self {
        Self { fetcher, budget }
    }

    /// The budgets in force.
    #[must_use]
    pub fn budget(&self) -> &SitemapBudget {
        &self.budget
    }

    /// Discover the page URLs listed in `site`'s sitemaps.
    ///
    /// Roots, in order: the robots.txt-declared sitemaps, `/sitemap.xml` at the origin, and
    /// `sitemap.xml` next to the start path. `/sitemap_index.xml` is tried only when those
    /// yield nothing. Unreachable or malformed sitemaps are skipped with a warning.
    ///
    /// # Errors
    /// Only cancellation (`CONFLICT`).
    pub async fn discover(
        &self,
        site: &Url,
        request: &SitemapRequest,
        cancel: &CancellationToken,
    ) -> FcResult<SitemapReport> {
        let mut run = Run {
            site,
            request,
            report: SitemapReport::default(),
            remaining: self.budget.max_urls,
            queue: VecDeque::new(),
            queued: HashSet::new(),
            seen_pages: HashSet::new(),
        };
        if !is_http(site) {
            return Ok(run.report);
        }
        for declared in &request.declared {
            // robots.txt may declare a sitemap on another host; the egress policy still
            // applies to the fetch, and its entries are still filtered to this site.
            match Url::parse(declared.trim()) {
                Ok(url) if is_http(&url) => run.push(url, 0),
                _ => run.report.warnings.push(format!(
                    "ignored invalid robots.txt sitemap entry `{declared}`"
                )),
            }
        }
        for well_known in ["/sitemap.xml", "sitemap.xml"] {
            if let Ok(url) = site.join(well_known) {
                run.push(url, 0);
            }
        }
        self.drain(&mut run, cancel).await?;
        if run.report.urls.is_empty()
            && !run.report.truncated
            && let Ok(url) = site.join("/sitemap_index.xml")
        {
            run.push(url, 0);
            self.drain(&mut run, cancel).await?;
        }
        Ok(run.report)
    }

    async fn drain(&self, run: &mut Run<'_>, cancel: &CancellationToken) -> FcResult<()> {
        while let Some((url, depth)) = run.queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(FcError::new(ErrorCode::Conflict, "request cancelled"));
            }
            if run.remaining == 0 {
                run.report.truncated = true;
                run.report.warnings.push(format!(
                    "sitemap URL budget ({}) reached; remaining sitemaps were not read",
                    self.budget.max_urls
                ));
                run.queue.clear();
                break;
            }
            let mut fetch = FetchRequest::get(url.clone());
            fetch.deadline = self.budget.fetch_deadline;
            fetch.max_bytes = Some(self.budget.max_bytes);
            fetch.truncate_at_cap = true;
            fetch.user_agent.clone_from(&run.request.user_agent);
            fetch.country.clone_from(&run.request.country);
            fetch
                .accept_language
                .clone_from(&run.request.accept_language);
            let response = match self.fetcher.fetch(&fetch, cancel).await {
                Ok(response) => response,
                Err(e) if e.code == ErrorCode::Conflict && cancel.is_cancelled() => return Err(e),
                Err(e) => {
                    tracing::debug!(sitemap = %url, error = %e, "sitemap fetch failed");
                    run.report
                        .warnings
                        .push(format!("could not fetch sitemap {url}: {}", e.message));
                    continue;
                }
            };
            if !(200..300).contains(&response.status) {
                // A missing well-known sitemap is the common case, not a warning.
                continue;
            }
            let wire_capped = response.body.len() as u64 >= self.budget.max_bytes;
            let (body, cut) = gunzip_capped(&response.body, self.budget.max_bytes);
            let parsed = parse_sitemap(&body, run.remaining);
            if wire_capped || cut || parsed.truncated {
                run.report.truncated = true;
                run.report.warnings.push(format!(
                    "sitemap {url} was truncated or malformed; read what was valid"
                ));
            }
            run.report.fetched.push(url.as_str().to_string());
            run.remaining = run
                .remaining
                .saturating_sub(parsed.pages.len() + parsed.sitemaps.len());
            for page in &parsed.pages {
                run.add_page(page);
            }
            for child in &parsed.sitemaps {
                let Ok(child_url) = Url::parse(child.trim()) else {
                    continue;
                };
                if depth + 1 > self.budget.max_depth {
                    run.report.truncated = true;
                    run.report.warnings.push(format!(
                        "sitemap index nesting deeper than {} was not followed ({child_url})",
                        self.budget.max_depth
                    ));
                    continue;
                }
                // An index may only delegate within its own site family or the crawled one.
                let related = site_class(run.site, &child_url) != SiteClass::External
                    || site_class(&url, &child_url) != SiteClass::External;
                if is_http(&child_url) && related {
                    run.push(child_url, depth + 1);
                }
            }
        }
        Ok(())
    }
}

struct Run<'a> {
    site: &'a Url,
    request: &'a SitemapRequest,
    report: SitemapReport,
    remaining: usize,
    queue: VecDeque<(Url, usize)>,
    queued: HashSet<String>,
    seen_pages: HashSet<String>,
}

impl Run<'_> {
    /// Queue a sitemap document once (index cycles and repeated declarations are harmless).
    fn push(&mut self, url: Url, depth: usize) {
        let url = fetch_url(&url);
        if self.queued.insert(url.as_str().to_string()) {
            self.queue.push_back((url, depth));
        }
    }

    fn add_page(&mut self, raw: &str) {
        let Ok(url) = Url::parse(raw) else {
            return;
        };
        if !is_http(&url) || site_class(self.site, &url) == SiteClass::External {
            return;
        }
        let url = fetch_url(&url);
        if self.seen_pages.insert(url.as_str().to_string()) {
            self.report.urls.push(url);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parses_urlset_with_namespaces_cdata_entities_and_extensions() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment -->
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
        xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"
        xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <url>
    <loc>
      https://a.test/one?x=1&amp;y=2
    </loc>
    <lastmod>2024-01-01</lastmod>
    <image:image><image:loc>https://a.test/img.png</image:loc></image:image>
    <xhtml:link rel="alternate" hreflang="de" href="https://a.test/de/one"/>
  </url>
  <url><loc><![CDATA[https://a.test/two?a=1&b=2]]></loc></url>
  <url><loc>https://a.test/caf&#233;/&#x263A;</loc></url>
  <url><loc></loc></url>
  <url><priority>0.5</priority></url>
  <loc>https://a.test/stray</loc>
  <ns:url xmlns:ns="http://www.sitemaps.org/schemas/sitemap/0.9"><ns:loc>https://a.test/prefixed</ns:loc></ns:url>
</urlset>"#;
        let parsed = parse_sitemap(xml, 100);
        assert_eq!(
            parsed.pages,
            [
                "https://a.test/one?x=1&y=2",
                "https://a.test/two?a=1&b=2",
                "https://a.test/caf\u{e9}/\u{263a}",
                "https://a.test/prefixed",
            ]
        );
        assert!(parsed.sitemaps.is_empty());
        assert!(!parsed.truncated);
    }

    #[test]
    fn parses_sitemap_index_and_uppercase_tags() {
        let xml = b"<SITEMAPINDEX><SITEMAP><LOC>https://a.test/s1.xml</LOC></SITEMAP>\
<sitemap><loc>https://a.test/s2.xml.gz</loc><lastmod>x</lastmod></sitemap></SITEMAPINDEX>";
        let parsed = parse_sitemap(xml, 100);
        assert_eq!(
            parsed.sitemaps,
            ["https://a.test/s1.xml", "https://a.test/s2.xml.gz"]
        );
        assert!(parsed.pages.is_empty());
    }

    #[test]
    fn malformed_and_truncated_documents_keep_what_was_read() {
        // Cut off mid-document.
        let cut = b"<urlset><url><loc>https://a.test/1</loc></url><url><loc>https://a.test/2</lo";
        let parsed = parse_sitemap(cut, 100);
        assert_eq!(parsed.pages, ["https://a.test/1"]);
        // Mismatched and unclosed tags.
        let sloppy = b"<urlset><url><loc>https://a.test/1</loc></urll><url><loc>https://a.test/2</loc></url>";
        assert_eq!(
            parse_sitemap(sloppy, 100).pages,
            ["https://a.test/1", "https://a.test/2"]
        );
        // A dangling ampersand in a URL (a common generator bug).
        let amp = b"<urlset><url><loc>https://a.test/1?a=1&b=2</loc></url></urlset>";
        assert_eq!(parse_sitemap(amp, 100).pages.len(), 1);
        // An HTML error page is not a sitemap.
        let html = b"<!doctype html><html><body><a href='https://a.test/x'>x</a></body></html>";
        assert_eq!(parse_sitemap(html, 100), ParsedSitemap::default());
        assert_eq!(parse_sitemap(b"", 100), ParsedSitemap::default());
        assert_eq!(
            parse_sitemap(&[0xff, 0xfe, 0x00, 0x3c], 100),
            ParsedSitemap::default()
        );
    }

    #[test]
    fn entry_budget_truncates() {
        let mut xml = String::from("<urlset>");
        for n in 0..10 {
            xml.push_str(&format!("<url><loc>https://a.test/{n}</loc></url>"));
        }
        xml.push_str("</urlset>");
        let parsed = parse_sitemap(xml.as_bytes(), 3);
        assert_eq!(parsed.pages.len(), 3);
        assert!(parsed.truncated);
        let exact = parse_sitemap(xml.as_bytes(), 10);
        assert_eq!((exact.pages.len(), exact.truncated), (10, false));
    }

    #[test]
    fn deep_nesting_is_bounded() {
        let xml = "<a>".repeat(100_000);
        let parsed = parse_sitemap(xml.as_bytes(), 100);
        assert!(parsed.truncated);
        assert!(parsed.pages.is_empty());
    }

    #[test]
    fn text_sitemaps_list_one_url_per_line() {
        let text =
            b"\xef\xbb\xbfhttps://a.test/1\r\n\r\n  http://a.test/2  \nnot a url\nftp://a.test/3\n";
        let parsed = parse_sitemap(text, 100);
        assert_eq!(parsed.pages, ["https://a.test/1", "http://a.test/2"]);
        assert!(parse_sitemap(text, 1).truncated);
    }

    #[test]
    fn gunzip_is_sniffed_and_capped() {
        let xml = b"<urlset><url><loc>https://a.test/1</loc></url></urlset>";
        assert_eq!(gunzip_capped(xml, 10), (Cow::Borrowed(&xml[..]), false));
        let packed = gzip(xml);
        let (out, cut) = gunzip_capped(&packed, 1024);
        assert_eq!((&*out, cut), (&xml[..], false));
        let (out, cut) = gunzip_capped(&packed, xml.len() as u64);
        assert_eq!((out.len(), cut), (xml.len(), false));
        // A gzip bomb: 64 MiB of zeros in ~64 KiB. Only the cap is ever materialized.
        let bomb = gzip(&vec![0u8; 64 * 1024 * 1024]);
        assert!(bomb.len() < 128 * 1024);
        let (out, cut) = gunzip_capped(&bomb, 4096);
        assert_eq!((out.len(), cut), (4096, true));
        // A corrupt stream yields the valid prefix and reports the cut.
        let mut corrupt = packed.clone();
        corrupt.truncate(packed.len() - 12);
        assert!(gunzip_capped(&corrupt, 1024).1);
        // Truncated output still parses as far as it goes.
        let many: String = (0..100)
            .map(|n| format!("<url><loc>https://a.test/{n}</loc></url>"))
            .collect();
        let packed = gzip(format!("<urlset>{many}</urlset>").as_bytes());
        let (out, cut) = gunzip_capped(&packed, 400);
        assert!(cut);
        let parsed = parse_sitemap(&out, 1000);
        assert!(!parsed.pages.is_empty() && parsed.pages.len() < 100);
    }
}
