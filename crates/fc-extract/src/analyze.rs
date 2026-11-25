//! Step 3: analysis of the raw DOM, before anything is removed.

use std::collections::{BTreeMap, HashSet};

use fc_core::scrape::{AttributeResult, AttributeSelector};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

use crate::client_rendered::client_rendered_score;
use crate::dom::{
    base_url, collapse_whitespace, is_data_uri, is_html, is_http, resolve, srcset_urls,
    text_content,
};
use crate::parse::parse_whole;

/// Page metadata read from `<head>` (and `<html lang>`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageMetadata {
    /// `<title>` (whitespace-collapsed), else `og:title`, else `twitter:title`.
    pub title: Option<String>,
    /// `<meta name="description">`, else `og:description`.
    pub description: Option<String>,
    /// `<html lang>`, else `<meta http-equiv="content-language">`.
    pub language: Option<String>,
    /// `<meta name="keywords">`.
    pub keywords: Option<String>,
    /// Absolute URL of the first `<link rel~="icon">` (else `apple-touch-icon`).
    pub favicon: Option<String>,
    /// Absolute URL of `<link rel="canonical">`.
    pub canonical: Option<String>,
    /// Every other `<meta name|property|itemprop>` = `content` pair, keyed by its original key
    /// (e.g. `og:title`, `twitter:card`); a repeated key becomes a JSON array in document order.
    /// Also carries the camelCase convenience keys `ogTitle`, `ogDescription`, `ogImage`,
    /// `ogUrl`, `ogSiteName`, `ogLocale` (first value, string) and `ogLocaleAlternate` (always
    /// an array) when the corresponding Open Graph tags are present.
    pub extra: BTreeMap<String, Value>,
}

/// Everything [`analyze`] learns from the raw DOM.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Page metadata.
    pub metadata: PageMetadata,
    /// The page URL adjusted by the first `<base href>`.
    pub base_url: Url,
    /// Absolute `http(s)` targets of `<a href>` / `<area href>`, deduplicated, in document
    /// order. Fragment-only references (`#x`) and `javascript:`, `mailto:`, `tel:`, `data:`
    /// (any non-http scheme) are dropped; fragments on real URLs are kept as written.
    pub links: Vec<String>,
    /// Absolute `http(s)` image URLs: `img` `src` / `data-src` / `srcset` (every candidate),
    /// `picture > source` `srcset`, and `og:image`; deduplicated, document order, no `data:`.
    pub images: Vec<String>,
    /// 0.0..=1.0 likelihood that the page needs JavaScript rendering
    /// (see [`crate::looks_client_rendered`]).
    pub client_rendered_score: f32,
}

/// Analyze the raw DOM (pipeline step 3). Never fails; malformed HTML is parsed the way a
/// browser would parse it.
#[must_use]
pub fn analyze(html: &str, page_url: &Url) -> Analysis {
    analyze_doc(&parse_whole(html), html.len(), page_url)
}

pub(crate) fn analyze_doc(doc: &Html, total_bytes: usize, page_url: &Url) -> Analysis {
    let base = base_url(doc, page_url);
    let elements: Vec<ElementRef<'_>> = doc
        .tree
        .root()
        .descendants()
        .filter_map(ElementRef::wrap)
        .filter(|e| is_html(e.value()))
        .collect();

    let metadata = metadata(&elements, &base);
    let links = links(&elements, &base);
    let images = images(&elements, &base);
    let client_rendered_score = client_rendered_score(doc, total_bytes);
    Analysis {
        metadata,
        base_url: base,
        links,
        images,
        client_rendered_score,
    }
}

/// Values of `attribute` on every element matching each selector (the `attributes` format).
/// An invalid selector yields an entry with no values; this never fails.
#[must_use]
pub fn extract_attributes(html: &str, selectors: &[AttributeSelector]) -> Vec<AttributeResult> {
    attributes(&parse_whole(html), selectors)
}

pub(crate) fn attributes(doc: &Html, selectors: &[AttributeSelector]) -> Vec<AttributeResult> {
    selectors
        .iter()
        .map(|sel| {
            let values = Selector::parse(&sel.selector)
                .map(|compiled| {
                    doc.select(&compiled)
                        .filter_map(|e| e.value().attr(&sel.attribute))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            AttributeResult {
                selector: sel.selector.clone(),
                attribute: sel.attribute.clone(),
                values,
            }
        })
        .collect()
}

fn rel_tokens<'a>(el: &'a ElementRef<'_>) -> impl Iterator<Item = String> + 'a {
    el.value()
        .attr("rel")
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn metadata(elements: &[ElementRef<'_>], base: &Url) -> PageMetadata {
    let mut meta = PageMetadata::default();
    // Every meta pair in document order, before the typed fields are split out.
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut content_language = None;

    for el in elements {
        let v = el.value();
        match v.name() {
            "title" if meta.title.is_none() => {
                meta.title = non_empty(&collapse_whitespace(&text_content(**el)));
            }
            "html" if meta.language.is_none() => {
                meta.language = v.attr("lang").and_then(non_empty);
            }
            "meta" => {
                let Some(content) = v.attr("content") else {
                    continue;
                };
                if let Some(equiv) = v.attr("http-equiv")
                    && equiv.trim().eq_ignore_ascii_case("content-language")
                    && content_language.is_none()
                {
                    content_language = non_empty(content);
                }
                let key = v
                    .attr("name")
                    .or_else(|| v.attr("property"))
                    .or_else(|| v.attr("itemprop"))
                    .map(str::trim)
                    .filter(|k| !k.is_empty());
                if let Some(key) = key {
                    pairs.push((key.to_owned(), content.trim().to_owned()));
                }
            }
            "link" => {
                let href = v.attr("href").and_then(|h| resolve(base, h));
                let tokens: Vec<String> = rel_tokens(el).collect();
                if meta.canonical.is_none() && tokens.iter().any(|t| t == "canonical") {
                    meta.canonical = href.as_ref().map(Url::to_string);
                }
                if meta.favicon.is_none() && tokens.iter().any(|t| t == "icon") {
                    meta.favicon = href.as_ref().map(Url::to_string);
                }
            }
            _ => {}
        }
    }
    if meta.favicon.is_none() {
        meta.favicon = elements
            .iter()
            .filter(|el| el.value().name() == "link")
            .find(|el| rel_tokens(el).any(|t| t.starts_with("apple-touch-icon")))
            .and_then(|el| el.value().attr("href"))
            .and_then(|h| resolve(base, h))
            .map(|u| u.to_string());
    }
    if meta.language.is_none() {
        meta.language = content_language;
    }

    let first = |key: &str| {
        pairs
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.is_empty())
            .map(|(_, v)| v.clone())
    };
    meta.description = first("description").or_else(|| first("og:description"));
    meta.keywords = first("keywords");
    if meta.title.is_none() {
        meta.title = first("og:title").or_else(|| first("twitter:title"));
    }

    let mut extra: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, value) in &pairs {
        if key.eq_ignore_ascii_case("description") || key.eq_ignore_ascii_case("keywords") {
            continue;
        }
        extra.entry(key.clone()).or_default().push(value.clone());
    }
    let mut out: BTreeMap<String, Value> = extra
        .into_iter()
        .map(|(k, mut values)| {
            let value = if values.len() == 1 {
                Value::String(values.pop().unwrap_or_default())
            } else {
                Value::Array(values.into_iter().map(Value::String).collect())
            };
            (k, value)
        })
        .collect();

    for (og, camel) in [
        ("og:title", "ogTitle"),
        ("og:description", "ogDescription"),
        ("og:image", "ogImage"),
        ("og:url", "ogUrl"),
        ("og:site_name", "ogSiteName"),
        ("og:locale", "ogLocale"),
    ] {
        if let Some(value) = first(og) {
            out.entry(camel.to_owned()).or_insert(Value::String(value));
        }
    }
    let alternates: Vec<Value> = pairs
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("og:locale:alternate"))
        .map(|(_, v)| Value::String(v.clone()))
        .collect();
    if !alternates.is_empty() {
        out.entry("ogLocaleAlternate".to_owned())
            .or_insert(Value::Array(alternates));
    }
    meta.extra = out;
    meta
}

/// Append `url` to `out` if it is new.
fn push_unique(out: &mut Vec<String>, seen: &mut HashSet<String>, url: Url) {
    let s = url.to_string();
    if seen.insert(s.clone()) {
        out.push(s);
    }
}

fn links(elements: &[ElementRef<'_>], base: &Url) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for el in elements {
        if !matches!(el.value().name(), "a" | "area") {
            continue;
        }
        let Some(href) = el.value().attr("href") else {
            continue;
        };
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') {
            continue;
        }
        if let Some(url) = resolve(base, href).filter(is_http) {
            push_unique(&mut out, &mut seen, url);
        }
    }
    out
}

fn images(elements: &[ElementRef<'_>], base: &Url) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |raw: &str| {
        if is_data_uri(raw) {
            return;
        }
        if let Some(url) = resolve(base, raw).filter(is_http) {
            push_unique(&mut out, &mut seen, url);
        }
    };
    for el in elements {
        let v = el.value();
        match v.name() {
            "img" => {
                for attr in ["src", "data-src"] {
                    if let Some(src) = v.attr(attr) {
                        add(src);
                    }
                }
                for attr in ["srcset", "data-srcset"] {
                    for candidate in v.attr(attr).map(srcset_urls).unwrap_or_default() {
                        add(candidate);
                    }
                }
            }
            "source"
                if el
                    .parent()
                    .and_then(|p| p.value().as_element().map(|e| e.name() == "picture"))
                    .unwrap_or(false) =>
            {
                for candidate in v.attr("srcset").map(srcset_urls).unwrap_or_default() {
                    add(candidate);
                }
            }
            "meta" => {
                let key = v.attr("property").or_else(|| v.attr("name")).unwrap_or("");
                if key.trim().eq_ignore_ascii_case("og:image")
                    && let Some(content) = v.attr("content")
                {
                    add(content);
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Url {
        Url::parse("https://example.test/dir/page.html").unwrap()
    }

    #[test]
    fn base_href_adjusts_resolution() {
        let html = r#"<html><head><base href="https://cdn.example.test/root/"></head>
            <body><a href="a.html">a</a><img src="i.png"></body></html>"#;
        let a = analyze(html, &page());
        assert_eq!(a.base_url.as_str(), "https://cdn.example.test/root/");
        assert_eq!(a.links, vec!["https://cdn.example.test/root/a.html"]);
        assert_eq!(a.images, vec!["https://cdn.example.test/root/i.png"]);

        let relative_base = r#"<base href="/other/"><a href="x">x</a>"#;
        let a = analyze(relative_base, &page());
        assert_eq!(a.links, vec!["https://example.test/other/x"]);
    }

    #[test]
    fn links_are_filtered_and_deduped() {
        let html = r##"<a href="#top">top</a><a href="/a">a</a><a href=" /a ">again</a>
            <a href="javascript:void(0)">js</a><a href="mailto:x@example.test">m</a>
            <a href="tel:+1555">t</a><a href="data:text/html,hi">d</a>
            <a href="b#section">frag</a><a href="//other.test/c">c</a><a>no href</a>
            <map><area href="/area" alt=""></map><a href="ftp://x.test/f">ftp</a>"##;
        let a = analyze(html, &page());
        assert_eq!(
            a.links,
            vec![
                "https://example.test/a",
                "https://example.test/dir/b#section",
                "https://other.test/c",
                "https://example.test/area",
            ]
        );
    }

    #[test]
    fn images_cover_srcset_picture_og_and_skip_data() {
        let html = r#"<head><meta property="og:image" content="/og.png"></head>
            <img src="a.png" srcset="a.png 1x, a2.png 2x">
            <img src="data:image/png;base64,AAAA" data-src="lazy.png">
            <picture><source srcset="p.webp 1x, p2.webp 2x"><img src="p.png"></picture>"#;
        let a = analyze(html, &page());
        assert_eq!(
            a.images,
            vec![
                "https://example.test/og.png",
                "https://example.test/dir/a.png",
                "https://example.test/dir/a2.png",
                "https://example.test/dir/lazy.png",
                "https://example.test/dir/p.webp",
                "https://example.test/dir/p2.webp",
                "https://example.test/dir/p.png",
            ]
        );
    }

    #[test]
    fn metadata_passthrough_repeats_and_og_keys() {
        let html = r#"<html lang="en-GB"><head>
            <title>  The
              Title </title>
            <meta name="description" content="Desc">
            <meta name="keywords" content="a, b">
            <meta property="og:title" content="OG Title">
            <meta property="og:image" content="https://img.test/1.png">
            <meta property="og:image" content="https://img.test/2.png">
            <meta property="og:locale:alternate" content="fr_FR">
            <meta property="og:site_name" content="Site">
            <meta name="twitter:card" content="summary">
            <meta itemprop="author" content="Ann">
            <meta name="empty-content" content="">
            <meta charset="utf-8">
            <link rel="shortcut icon" href="/fav.ico">
            <link rel="canonical" href="/canon">
            <svg><title>not the title</title></svg>
            </head></html>"#;
        let m = analyze(html, &page()).metadata;
        assert_eq!(m.title.as_deref(), Some("The Title"));
        assert_eq!(m.description.as_deref(), Some("Desc"));
        assert_eq!(m.keywords.as_deref(), Some("a, b"));
        assert_eq!(m.language.as_deref(), Some("en-GB"));
        assert_eq!(m.favicon.as_deref(), Some("https://example.test/fav.ico"));
        assert_eq!(m.canonical.as_deref(), Some("https://example.test/canon"));
        assert_eq!(m.extra["og:title"], Value::from("OG Title"));
        assert_eq!(
            m.extra["og:image"],
            serde_json::json!(["https://img.test/1.png", "https://img.test/2.png"])
        );
        assert_eq!(m.extra["ogImage"], Value::from("https://img.test/1.png"));
        assert_eq!(m.extra["ogTitle"], Value::from("OG Title"));
        assert_eq!(m.extra["ogSiteName"], Value::from("Site"));
        assert_eq!(m.extra["ogLocaleAlternate"], serde_json::json!(["fr_FR"]));
        assert_eq!(m.extra["twitter:card"], Value::from("summary"));
        assert_eq!(m.extra["author"], Value::from("Ann"));
        assert_eq!(m.extra["empty-content"], Value::from(""));
        assert!(!m.extra.contains_key("description"));
        assert!(!m.extra.contains_key("keywords"));
        assert!(!m.extra.contains_key("ogDescription"));
    }

    #[test]
    fn metadata_fallbacks() {
        let html = r#"<head><meta http-equiv="Content-Language" content="de">
            <meta property="og:title" content="From OG">
            <meta property="og:description" content="OG desc">
            <link rel="apple-touch-icon" href="touch.png"></head>"#;
        let m = analyze(html, &page()).metadata;
        assert_eq!(m.title.as_deref(), Some("From OG"));
        assert_eq!(m.description.as_deref(), Some("OG desc"));
        assert_eq!(m.language.as_deref(), Some("de"));
        assert_eq!(
            m.favicon.as_deref(),
            Some("https://example.test/dir/touch.png")
        );
        assert_eq!(analyze("", &page()).metadata, PageMetadata::default());
    }

    #[test]
    fn attributes_extraction() {
        let html = r#"<a class="x" href="/1">1</a><a class="x" href="/2">2</a><a class="x">3</a>"#;
        let selectors = [
            AttributeSelector {
                selector: "a.x".into(),
                attribute: "href".into(),
            },
            AttributeSelector {
                selector: "a[[".into(),
                attribute: "href".into(),
            },
            AttributeSelector {
                selector: "p".into(),
                attribute: "id".into(),
            },
        ];
        let out = extract_attributes(html, &selectors);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].values, vec!["/1", "/2"]);
        assert_eq!(out[1].selector, "a[[");
        assert!(out[1].values.is_empty());
        assert!(out[2].values.is_empty());
    }
}
