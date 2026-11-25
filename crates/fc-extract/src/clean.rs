//! Steps 4 and 5: main-content selection and cleaning.
//!
//! See `docs/adr/0003-main-content-extraction.md` for how the strategy was chosen.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use ego_tree::NodeId;
use ego_tree::iter::Edge;
use scraper::node::Element;
use scraper::{ElementRef, Html, Selector};
use url::Url;

use crate::dom::{
    Hook, NodeRef, Open, base_url, body_or_root, collapse_whitespace, is_data_uri, is_html,
    max_depth, push_escaped_text, resolve, serialize_children, serialize_node, srcset_candidates,
    text_content, text_lengths, write_attr,
};
use crate::page::Page;
use crate::parse::parse;
use crate::{ExtractError, ExtractOptions};

/// How `only_main_content` picks the main content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MainContentStrategy {
    /// (a) Remove boilerplate by tag, role and class/id tokens, then prefer the largest
    /// `<main>` / `<article>` / `[role=main]` when it holds most of the remaining text.
    Heuristic,
    /// (b) `dom_smoothie` (a Readability.js port).
    Readability,
    /// (a), falling back to (b) only when (a) keeps under 20% of the body text and (b) keeps
    /// more. The shipped default.
    #[default]
    HeuristicThenReadability,
}

/// Fraction of the remaining body text a `<main>`/`<article>` must hold to become the root.
const CONTAINER_SHARE: f64 = 0.5;
/// A class/id-token match is not removed when it holds more than this share of the body text
/// (it is far more likely a mislabelled wrapper than boilerplate).
const TOKEN_PROTECT_SHARE: f64 = 0.6;
/// When the heuristic keeps less than this share of the body text, the combined strategy also
/// runs readability and keeps whichever result holds more text.
const FALLBACK_SHARE: f64 = 0.2;
/// Readability is not run on documents nested deeper than this: it is third-party recursive
/// code, and a stack overflow cannot be caught.
const MAX_READABILITY_DEPTH: usize = 512;

/// Class/id words that mark boilerplate anywhere, including inside `<main>` / `<article>`.
const STRONG_WORDS: &[&str] = &[
    "sidebar",
    "cookie",
    "cookies",
    "consent",
    "gdpr",
    "advert",
    "adverts",
    "advertisement",
    "advertising",
    "ad",
    "ads",
    "adsense",
    "sponsor",
    "sponsored",
    "promo",
    "promotion",
    "newsletter",
    "subscribe",
    "share",
    "sharing",
    "social",
    "related",
    "comments",
    "comment",
    "breadcrumb",
    "breadcrumbs",
    "popup",
    "modal",
    "overlay",
    "pagination",
    "pager",
];

/// Class/id words that mark boilerplate only outside `<main>` / `<article>` (inside, they
/// usually label the article's own header or footer).
const WEAK_WORDS: &[&str] = &[
    "header",
    "footer",
    "menu",
    "nav",
    "navbar",
    "navigation",
    "banner",
    "masthead",
    "topbar",
    "toolbar",
    "widget",
];

/// Elements removed from every output, main content or not.
fn always_removed(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "iframe"
            | "frame"
            | "frameset"
            | "svg"
            | "canvas"
            | "object"
            | "embed"
            | "applet"
            | "link"
            | "meta"
            | "base"
            | "head"
    )
}

/// Steps 4–5: select the main content and clean it.
///
/// - `include_tags` (CSS selectors): when non-empty, only the matching elements (topmost
///   matches, document order) are kept and the main-content heuristics are skipped, since the
///   caller said exactly what to keep;
/// - `exclude_tags` (CSS selectors): matching elements are removed;
/// - `only_main_content`: see `docs/adr/0003-main-content-extraction.md`; when false the whole
///   `<body>` is kept (still cleaned);
/// - cleaning removes `script`, `style`, `noscript`, `template`, `iframe`, `svg`, `canvas`,
///   `object`/`embed`, `link`/`meta`, comments and `on*` handler attributes; with
///   `remove_base64_images`, `<img>` elements whose `src` is a `data:` URI are dropped (or, when
///   they carry a lazy-load `data-src`, re-pointed at it);
/// - relative `href`, `src`, `srcset`, `poster` and `action` values are made absolute against
///   the base URL (`<base href>` applied); `javascript:`, `vbscript:` and `data:` hrefs are
///   dropped.
///
/// Returns an HTML fragment.
///
/// # Errors
///
/// [`ExtractError::InvalidSelector`] when an include/exclude entry is not valid CSS.
pub fn clean_html(
    html: &str,
    page_url: &Url,
    opts: &ExtractOptions,
) -> Result<String, ExtractError> {
    clean_html_with_strategy(html, page_url, opts, MainContentStrategy::default())
}

/// [`clean_html`] with an explicit main-content strategy (for the ADR 0003 spike).
///
/// # Errors
///
/// [`ExtractError::InvalidSelector`] when an include/exclude entry is not valid CSS.
pub fn clean_html_with_strategy(
    html: &str,
    page_url: &Url,
    opts: &ExtractOptions,
    strategy: MainContentStrategy,
) -> Result<String, ExtractError> {
    Page::parse(html, &|| false)?.clean_with(page_url, opts, strategy)
}

pub(crate) fn clean_page(
    page: &Page<'_>,
    page_url: &Url,
    opts: &ExtractOptions,
    strategy: MainContentStrategy,
) -> Result<String, ExtractError> {
    let include = compile(&opts.include_tags)?;
    let exclude = compile(&opts.exclude_tags)?;
    let (doc, stop) = (page.doc(), page.stop);
    let base = base_url(doc, page_url);
    let mut removed = base_removals(doc, &exclude, opts.remove_base64_images, stop)?;
    let body = body_or_root(doc);

    if !include.is_empty() {
        let mut out = String::new();
        let mut hook = CleanHook::new(&removed, &base);
        for root in topmost_matches(doc, &include, stop)? {
            serialize_node(root, &mut hook, &mut out);
        }
        return Ok(out);
    }

    if !opts.only_main_content {
        let mut out = String::new();
        serialize_children(body, &mut CleanHook::new(&removed, &base), &mut out);
        return Ok(out);
    }

    let body_text = visible_text(body, &removed);
    let ctx = ReadabilityCtx {
        page,
        page_url,
        exclude: &exclude,
        opts,
        base: &base,
        unsafe_source: page.hard_to_parse() || max_depth(doc.tree.root()) > MAX_READABILITY_DEPTH,
    };
    match strategy {
        MainContentStrategy::Heuristic => {
            let root = heuristic_root(body, &mut removed);
            Ok(serialize_root(root, body, &removed, &base))
        }
        MainContentStrategy::Readability => Ok(readability_clean(&ctx, None)
            .map(|(out, _)| out)
            .unwrap_or_default()),
        MainContentStrategy::HeuristicThenReadability => {
            let headline = first_h1(body, &removed);
            let root = heuristic_root(body, &mut removed);
            let kept = visible_text(root, &removed);
            #[expect(clippy::cast_precision_loss, reason = "text lengths feed a ratio")]
            let starved = (kept as f64) < FALLBACK_SHARE * body_text as f64;
            if starved
                && let Some((article, article_text)) = readability_clean(&ctx, headline)
                && article_text > kept
            {
                return Ok(article);
            }
            Ok(serialize_root(root, body, &removed, &base))
        }
    }
}

/// Visible text under `root`, ignoring removed subtrees.
fn visible_text(root: NodeRef<'_>, removed: &HashSet<NodeId>) -> usize {
    text_lengths(root, removed)
        .get(&root.id())
        .copied()
        .unwrap_or(0)
}

/// Text of the first `<h1>` outside removed subtrees.
fn first_h1(body: NodeRef<'_>, removed: &HashSet<NodeId>) -> Option<String> {
    let mut skip: Option<NodeId> = None;
    for edge in body.traverse() {
        match edge {
            Edge::Open(n) if skip.is_none() => {
                if removed.contains(&n.id()) {
                    skip = Some(n.id());
                } else if n.value().as_element().is_some_and(|e| e.name() == "h1") {
                    let text = collapse_whitespace(&text_content(n));
                    return (!text.is_empty()).then_some(text);
                }
            }
            Edge::Close(n) if skip == Some(n.id()) => skip = None,
            _ => {}
        }
    }
    None
}

/// Inputs to strategy (b).
struct ReadabilityCtx<'a> {
    page: &'a Page<'a>,
    page_url: &'a Url,
    exclude: &'a [Selector],
    opts: &'a ExtractOptions,
    base: &'a Url,
    /// Readability has a parser of its own, without limits: it only gets pages that need none.
    unsafe_source: bool,
}

/// Strategy (b), cleaned like everything else: the article HTML and its visible text length.
///
/// Readability drops the headline (it treats it as a duplicate of `<title>`); when `headline`
/// is given and the article does not contain it, it is restored as an `<h1>`.
fn readability_clean(
    ctx: &ReadabilityCtx<'_>,
    headline: Option<String>,
) -> Option<(String, usize)> {
    if ctx.unsafe_source {
        return None;
    }
    let article = readability_html(ctx.page.html, ctx.page_url)?;
    let doc = parse(&article, ctx.page.stop)?.doc;
    let removed = base_removals(
        &doc,
        ctx.exclude,
        ctx.opts.remove_base64_images,
        ctx.page.stop,
    )
    .ok()?;
    let body = body_or_root(&doc);
    let mut out = String::new();
    if let Some(headline) = headline
        && !collapse_whitespace(&text_content(body)).contains(&headline)
    {
        out.push_str("<h1>");
        push_escaped_text(&mut out, &headline);
        out.push_str("</h1>");
    }
    serialize_children(body, &mut CleanHook::new(&removed, ctx.base), &mut out);
    Some((out, visible_text(body, &removed)))
}

fn serialize_root(
    root: NodeRef<'_>,
    body: NodeRef<'_>,
    removed: &HashSet<NodeId>,
    base: &Url,
) -> String {
    let mut out = String::new();
    let mut hook = CleanHook::new(removed, base);
    if root.id() == body.id() {
        serialize_children(root, &mut hook, &mut out);
    } else {
        serialize_node(root, &mut hook, &mut out);
    }
    out
}

fn compile(selectors: &[String]) -> Result<Vec<Selector>, ExtractError> {
    selectors
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| Selector::parse(s).map_err(|_| ExtractError::InvalidSelector(s.to_owned())))
        .collect()
}

/// Removals that apply regardless of main-content selection.
fn base_removals(
    doc: &Html,
    exclude: &[Selector],
    remove_base64_images: bool,
    stop: &dyn Fn() -> bool,
) -> Result<HashSet<NodeId>, ExtractError> {
    let mut removed = HashSet::new();
    for el in doc.tree.root().descendants().filter_map(ElementRef::wrap) {
        let v = el.value();
        if always_removed(v.name())
            || (remove_base64_images && v.name() == "img" && is_unusable_base64_img(v))
            || (v.name() == "input"
                && v.attr("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("hidden")))
        {
            removed.insert(el.id());
        }
    }
    for sel in exclude {
        if stop() {
            return Err(ExtractError::Stopped);
        }
        for el in doc.select(sel) {
            removed.insert(el.id());
        }
    }
    Ok(removed)
}

/// A `data:` image with no lazy-load `data-src` to fall back to.
fn is_unusable_base64_img(img: &Element) -> bool {
    img.attr("src").is_some_and(is_data_uri)
        && !img
            .attr("data-src")
            .is_some_and(|s| !s.trim().is_empty() && !is_data_uri(s))
}

/// Topmost elements matching any selector, in document order.
fn topmost_matches<'a>(
    doc: &'a Html,
    selectors: &[Selector],
    stop: &dyn Fn() -> bool,
) -> Result<Vec<NodeRef<'a>>, ExtractError> {
    let mut matched: HashSet<NodeId> = HashSet::new();
    for sel in selectors {
        if stop() {
            return Err(ExtractError::Stopped);
        }
        matched.extend(doc.select(sel).map(|e| e.id()));
    }
    let mut roots = Vec::new();
    let mut open_matches = 0usize;
    for edge in doc.tree.root().traverse() {
        match edge {
            Edge::Open(n) if matched.contains(&n.id()) => {
                if open_matches == 0 {
                    roots.push(n);
                }
                open_matches += 1;
            }
            Edge::Close(n) if matched.contains(&n.id()) => {
                open_matches = open_matches.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(roots)
}

fn is_content_container(el: &Element) -> bool {
    is_html(el)
        && (matches!(el.name(), "main" | "article")
            || el.attr("role").is_some_and(|r| {
                r.split_ascii_whitespace()
                    .any(|t| t.eq_ignore_ascii_case("main"))
            }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boilerplate {
    /// By tag name or ARIA role: always removed.
    Structural,
    /// By a class/id word: removed unless it holds most of the page's text.
    Token,
}

fn boilerplate_kind(el: &Element, in_content: bool) -> Option<Boilerplate> {
    if !is_html(el) {
        return None;
    }
    match el.name() {
        // Dropdowns are form chrome; a country picker alone can outweigh an article.
        "nav" | "dialog" | "select" | "datalist" => return Some(Boilerplate::Structural),
        "header" | "footer" | "aside" if !in_content => return Some(Boilerplate::Structural),
        "html" | "body" | "main" | "article" => return None,
        _ => {}
    }
    if let Some(role) = el.attr("role") {
        for r in role.split_ascii_whitespace() {
            let r = r.to_ascii_lowercase();
            match r.as_str() {
                "navigation" | "search" | "dialog" | "alertdialog" => {
                    return Some(Boilerplate::Structural);
                }
                "banner" | "contentinfo" | "complementary" if !in_content => {
                    return Some(Boilerplate::Structural);
                }
                _ => {}
            }
        }
    }
    let labels = el.attr("class").into_iter().chain(el.attr("id"));
    for label in labels {
        for word in label.split(|c: char| c.is_ascii_whitespace() || c == '-' || c == '_') {
            let word = word.to_ascii_lowercase();
            if STRONG_WORDS.contains(&word.as_str())
                || (!in_content && WEAK_WORDS.contains(&word.as_str()))
            {
                return Some(Boilerplate::Token);
            }
        }
    }
    None
}

/// Strategy (a): mark boilerplate in `removed` and return the content root.
fn heuristic_root<'a>(body: NodeRef<'a>, removed: &mut HashSet<NodeId>) -> NodeRef<'a> {
    let lengths = text_lengths(body, removed);
    let total = lengths.get(&body.id()).copied().unwrap_or(0);

    let containers: Vec<NodeRef<'a>> = body
        .descendants()
        .filter(|n| n.value().as_element().is_some_and(is_content_container))
        .collect();
    // Ancestors of a content container are never removed. Stopping at the first ancestor
    // already marked keeps this linear in the document size.
    let mut protected: HashSet<NodeId> = HashSet::new();
    for container in &containers {
        for ancestor in container.ancestors() {
            if !protected.insert(ancestor.id()) {
                break;
            }
        }
    }

    // One pass, tracking (rather than searching for) enclosing containers and code.
    let mut in_content = 0usize;
    let mut in_code = 0usize;
    let mut skip: Option<NodeId> = None;
    for edge in body.traverse() {
        match edge {
            Edge::Open(node) => {
                if skip.is_some() {
                    continue;
                }
                let Some(el) = node.value().as_element() else {
                    continue;
                };
                // Syntax-highlighting spans (`hljs-comment`, `token comment`) are code, not
                // chrome, so nothing inside `pre`/`code` is inspected.
                let candidate = node.id() != body.id()
                    && in_code == 0
                    && !removed.contains(&node.id())
                    && !protected.contains(&node.id());
                if candidate {
                    let remove = match boilerplate_kind(el, in_content > 0) {
                        Some(Boilerplate::Structural) => true,
                        Some(Boilerplate::Token) => {
                            let own = lengths.get(&node.id()).copied().unwrap_or(0);
                            #[expect(
                                clippy::cast_precision_loss,
                                reason = "text lengths feed a ratio"
                            )]
                            let share = own as f64 / total.max(1) as f64;
                            total < 200 || share <= TOKEN_PROTECT_SHARE
                        }
                        None => false,
                    };
                    if remove {
                        removed.insert(node.id());
                    }
                }
                if removed.contains(&node.id()) {
                    skip = Some(node.id());
                    continue;
                }
                in_content += usize::from(is_content_container(el));
                in_code += usize::from(matches!(el.name(), "pre" | "code"));
            }
            Edge::Close(node) => {
                if let Some(id) = skip {
                    if id == node.id() {
                        skip = None;
                    }
                    continue;
                }
                if let Some(el) = node.value().as_element() {
                    in_content = in_content.saturating_sub(usize::from(is_content_container(el)));
                    in_code =
                        in_code.saturating_sub(usize::from(matches!(el.name(), "pre" | "code")));
                }
            }
        }
    }

    let lengths = text_lengths(body, removed);
    let remaining = lengths.get(&body.id()).copied().unwrap_or(0);
    let best = containers
        .iter()
        .filter_map(|c| lengths.get(&c.id()).map(|len| (*c, *len)))
        .fold(None::<(NodeRef<'a>, usize)>, |best, (c, len)| match best {
            Some((_, best_len)) if best_len >= len => best,
            _ => Some((c, len)),
        });
    match best {
        #[expect(clippy::cast_precision_loss, reason = "text lengths feed a ratio")]
        Some((node, len)) if len > 0 && len as f64 >= CONTAINER_SHARE * remaining as f64 => node,
        _ => body,
    }
}

/// Strategy (b): the article HTML found by `dom_smoothie`, if any.
fn readability_html(html: &str, page_url: &Url) -> Option<String> {
    // dom_smoothie is third-party code fed hostile input; a panic there must not take the
    // scrape down with it.
    catch_unwind(AssertUnwindSafe(|| {
        let mut readability =
            dom_smoothie::Readability::new(html, Some(page_url.as_str()), None).ok()?;
        let article = readability.parse().ok()?;
        let content = article.content.to_string();
        (!content.trim().is_empty()).then_some(content)
    }))
    .ok()
    .flatten()
}

/// `javascript:`, `vbscript:` and `data:` links, which are never useful in extracted output.
fn is_script_or_data_link(href: &str) -> bool {
    let href = href.trim_start();
    ["javascript:", "vbscript:", "data:"].iter().any(|scheme| {
        href.get(..scheme.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
    })
}

/// Serializer hook that drops removed subtrees and absolutizes URLs.
struct CleanHook<'a> {
    removed: &'a HashSet<NodeId>,
    base: &'a Url,
}

impl<'a> CleanHook<'a> {
    fn new(removed: &'a HashSet<NodeId>, base: &'a Url) -> Self {
        Self { removed, base }
    }

    fn absolute(&self, raw: &str) -> String {
        if is_data_uri(raw) {
            return raw.to_owned();
        }
        resolve(self.base, raw).map_or_else(|| raw.to_owned(), |u| u.to_string())
    }

    fn absolute_srcset(&self, srcset: &str) -> String {
        srcset_candidates(srcset)
            .into_iter()
            .map(|(url, descriptors)| {
                let url = self.absolute(url);
                if descriptors.is_empty() {
                    url
                } else {
                    format!("{url} {descriptors}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Hook for CleanHook<'_> {
    fn open(&mut self, node: NodeRef<'_>, el: &Element, _: usize, _: &mut String) -> Open {
        if self.removed.contains(&node.id()) {
            return Open::Skip;
        }
        match el.name() {
            "html" | "body" if is_html(el) => Open::Unwrap,
            _ => Open::Emit,
        }
    }

    fn write_attrs(&self, el: &Element, out: &mut String) {
        let is_img = el.name() == "img";
        let lazy_src = el
            .attr("data-src")
            .filter(|s| is_img && !s.trim().is_empty() && !is_data_uri(s));
        let real_src = el
            .attr("src")
            .is_some_and(|s| !s.trim().is_empty() && !is_data_uri(s));
        for (name, value) in el.attrs() {
            if name.len() > 2 && name.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("on")) {
                continue;
            }
            match name {
                "href" => {
                    if is_script_or_data_link(value) {
                        continue;
                    }
                    write_attr(out, name, &self.absolute(value));
                }
                "src" if is_img && !real_src && lazy_src.is_some() => {
                    // Replaced by the lazy-load source below.
                }
                "src" | "poster" | "action" => write_attr(out, name, &self.absolute(value)),
                "srcset" => write_attr(out, name, &self.absolute_srcset(value)),
                _ => write_attr(out, name, value),
            }
        }
        if !real_src && let Some(lazy) = lazy_src {
            write_attr(out, "src", &self.absolute(lazy));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url() -> Url {
        Url::parse("https://site.test/a/b.html").unwrap()
    }

    fn clean(html: &str, opts: &ExtractOptions) -> String {
        clean_html(html, &url(), opts).unwrap()
    }

    #[test]
    fn removes_non_content_markup() {
        let html = r#"<body><p onclick="x()">Keep</p><script>bad()</script><style>.x{}</style>
            <noscript>ns</noscript><template><p>t</p></template><iframe src="/f"></iframe>
            <svg><text>svg</text></svg><canvas></canvas><object></object><embed>
            <!-- comment --><input type="hidden" name="csrf" value="tok"></body>"#;
        let out = clean(
            html,
            &ExtractOptions {
                only_main_content: false,
                ..Default::default()
            },
        );
        assert!(out.contains("<p>Keep</p>"), "{out}");
        for gone in [
            "bad()", ".x{}", "ns", "<p>t</p>", "iframe", "svg", "canvas", "object", "embed",
            "comment", "csrf", "onclick",
        ] {
            assert!(!out.contains(gone), "{gone} survived in {out}");
        }
    }

    #[test]
    fn rewrites_urls_against_base() {
        let html = r#"<head><base href="/base/"></head><body>
            <a href="x.html">x</a><a href="javascript:go()">js</a>
            <img src="i.png" srcset="i.png 1x, i2.png 2x">
            <img src="data:image/gif;base64,R0lG" data-src="lazy.png">
            <img src="data:image/png;base64,AAAA" alt="inline"></body>"#;
        let out = clean(
            html,
            &ExtractOptions {
                only_main_content: false,
                ..Default::default()
            },
        );
        assert!(
            out.contains(r#"href="https://site.test/base/x.html""#),
            "{out}"
        );
        assert!(out.contains("<a>js</a>"), "{out}");
        assert!(
            out.contains(
                r#"srcset="https://site.test/base/i.png 1x, https://site.test/base/i2.png 2x""#
            ),
            "{out}"
        );
        assert!(
            out.contains(r#"src="https://site.test/base/lazy.png""#),
            "{out}"
        );
        assert!(!out.contains("base64"), "{out}");

        let kept = clean(
            html,
            &ExtractOptions {
                only_main_content: false,
                remove_base64_images: false,
                ..Default::default()
            },
        );
        assert!(kept.contains("data:image/png;base64,AAAA"), "{kept}");
    }

    #[test]
    fn include_and_exclude_selectors() {
        let html = r#"<body><div class="a"><p>one</p><p class="drop">two</p></div>
            <div class="b"><p>three</p></div><div class="a"><div class="a">nested</div></div></body>"#;
        let out = clean(
            html,
            &ExtractOptions {
                include_tags: vec![".a".into()],
                exclude_tags: vec![".drop".into()],
                ..Default::default()
            },
        );
        assert!(out.contains("one") && out.contains("nested"));
        assert!(!out.contains("two") && !out.contains("three"));
        assert_eq!(out.matches("nested").count(), 1);

        let err = clean_html(
            html,
            &url(),
            &ExtractOptions {
                exclude_tags: vec!["div[".into()],
                ..Default::default()
            },
        );
        assert_eq!(err, Err(ExtractError::InvalidSelector("div[".into())));
    }

    #[test]
    fn main_content_prefers_article() {
        let body = "Real article text that matters. ".repeat(20);
        let html = format!(
            r#"<body><header><h1>Site</h1></header><nav><a href="/">Home</a></nav>
            <div class="layout has-sidebar"><article><header><h1>Post title</h1></header><p>{body}</p>
            <div class="share-buttons">Share this</div></article>
            <aside>Popular posts</aside></div><footer>Copyright</footer></body>"#
        );
        let out = clean(&html, &ExtractOptions::default());
        assert!(out.starts_with("<article>"), "{out}");
        assert!(out.contains("Post title") && out.contains("Real article text"));
        for gone in ["Home", "Share this", "Popular posts", "Copyright", ">Site<"] {
            assert!(!out.contains(gone), "{gone} survived");
        }
    }

    #[test]
    fn readability_survives_its_depth_limit() {
        // Exactly at the limit readability still runs (on the test thread's small stack);
        // beyond it, it is skipped.
        let depth = MAX_READABILITY_DEPTH - 2; // html and body add two levels
        let html = format!(
            "{}<p>{}</p>",
            "<div class=\"comment\">".repeat(depth - 1),
            "Deeply nested words. ".repeat(30)
        );
        let doc = Html::parse_document(&html);
        assert!(max_depth(doc.tree.root()) <= MAX_READABILITY_DEPTH);
        let _ = readability_html(&html, &url());
        let out = clean(&html, &ExtractOptions::default());
        assert!(out.contains("Deeply nested words."), "{out}");

        let deeper = "<div>".repeat(20_000) + "bottom text";
        let out = clean(&deeper, &ExtractOptions::default());
        assert!(out.contains("bottom text"));
    }

    #[test]
    fn code_highlight_spans_are_not_boilerplate() {
        let html = r#"<body><main><p>Intro paragraph long enough to count as the main text of the page here.</p>
            <pre><code><span class="hljs-comment">// keep me</span></code></pre></main></body>"#;
        let out = clean(html, &ExtractOptions::default());
        assert!(out.contains("keep me"), "{out}");
    }
}
