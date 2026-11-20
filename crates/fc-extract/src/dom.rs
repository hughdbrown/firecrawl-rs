//! DOM helpers shared by the extraction steps: an iterative HTML serializer with rewrite hooks,
//! text measurement, and URL resolution.
//!
//! Everything here walks the tree with `ego_tree`'s iterative traversal, so arbitrarily deep
//! (malformed) documents never overflow the stack.

use std::collections::{HashMap, HashSet};

use ego_tree::NodeId;
use ego_tree::iter::Edge;
use scraper::node::Element;
use scraper::{ElementRef, Html, Node};
use url::Url;

/// Type alias for a node reference into a parsed `scraper` document.
pub(crate) type NodeRef<'a> = ego_tree::NodeRef<'a, Node>;

/// Elements nested deeper than this are unwrapped (their children are kept, the tag is not)
/// when serializing. This bounds the depth of every tree handed to the recursive Markdown
/// converter.
pub(crate) const MAX_ELEMENT_DEPTH: usize = 256;

const HTML_NS: &str = "http://www.w3.org/1999/xhtml";

/// Elements whose text never renders as page content.
pub(crate) fn is_non_content(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "noscript" | "template" | "head" | "title"
    )
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "source"
            | "track"
            | "wbr"
            | "param"
            | "keygen"
    )
}

fn is_raw_text(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
    )
}

/// Whether the element is in the HTML namespace (as opposed to SVG or MathML).
pub(crate) fn is_html(el: &Element) -> bool {
    &*el.name.ns == HTML_NS
}

/// The `<body>` element, or the document root when there is none.
pub(crate) fn body_or_root(doc: &Html) -> NodeRef<'_> {
    doc.tree
        .root()
        .descendants()
        .find(|n| {
            n.value()
                .as_element()
                .is_some_and(|e| e.name() == "body" && is_html(e))
        })
        .unwrap_or_else(|| doc.tree.root())
}

/// The base URL of the document: the page URL adjusted by the first `<base href>`.
pub(crate) fn base_url(doc: &Html, page_url: &Url) -> Url {
    doc.tree
        .root()
        .descendants()
        .filter_map(ElementRef::wrap)
        .find(|e| e.value().name() == "base" && e.value().attr("href").is_some())
        .and_then(|e| e.value().attr("href"))
        .and_then(|href| resolve(page_url, href))
        .unwrap_or_else(|| page_url.clone())
}

/// Resolve `raw` against `base`. Empty references resolve to nothing.
pub(crate) fn resolve(base: &Url, raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    base.join(trimmed).ok()
}

/// Whether the URL is an `http` or `https` URL.
pub(crate) fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Whether a (possibly relative) reference is a `data:` URI.
pub(crate) fn is_data_uri(raw: &str) -> bool {
    raw.trim_start()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
}

/// Split an `srcset` attribute into its URL candidates (descriptors dropped).
///
/// Follows the shape of the HTML "parse a srcset attribute" algorithm: URLs are runs of
/// non-whitespace, a URL ending in commas has no descriptors, and descriptors (which may
/// contain parenthesized commas) run to the next top-level comma.
pub(crate) fn srcset_urls(srcset: &str) -> Vec<&str> {
    srcset_candidates(srcset)
        .into_iter()
        .map(|(url, _)| url)
        .collect()
}

/// Split an `srcset` attribute into `(url, descriptors)` candidates; see [`srcset_urls`].
pub(crate) fn srcset_candidates(srcset: &str) -> Vec<(&str, &str)> {
    let mut urls = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (candidate, after) = rest.split_at(end);
        let trimmed = candidate.trim_end_matches(',');
        if candidate.ends_with(',') {
            if !trimmed.is_empty() {
                urls.push((trimmed, ""));
            }
            rest = after;
            continue;
        }
        // Skip descriptors up to the next top-level comma.
        let mut depth = 0usize;
        let mut cut = after.len();
        for (i, c) in after.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    cut = i;
                    break;
                }
                _ => {}
            }
        }
        let descriptors = after.get(..cut).unwrap_or("").trim();
        if !trimmed.is_empty() {
            urls.push((trimmed, descriptors));
        }
        rest = after.get(cut..).unwrap_or("");
    }
    urls
}

/// Number of non-whitespace characters in `s`.
pub(crate) fn visible_chars(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// Collapse runs of whitespace to single spaces and trim.
pub(crate) fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Concatenated text of all descendant text nodes of `node`.
pub(crate) fn text_content(node: NodeRef<'_>) -> String {
    let mut out = String::new();
    for n in node.descendants() {
        if let Some(t) = n.value().as_text() {
            out.push_str(t);
        }
    }
    out
}

/// Visible-text length (non-whitespace chars) of every element under `root`, skipping
/// non-content elements and any subtree whose root id is in `removed`.
pub(crate) fn text_lengths(root: NodeRef<'_>, removed: &HashSet<NodeId>) -> HashMap<NodeId, usize> {
    let mut lengths = HashMap::new();
    let mut stack: Vec<usize> = vec![0];
    let mut skip: Option<NodeId> = None;
    for edge in root.traverse() {
        match edge {
            Edge::Open(n) => {
                if skip.is_some() {
                    continue;
                }
                match n.value() {
                    Node::Element(el) => {
                        if removed.contains(&n.id()) || is_non_content(el.name()) {
                            skip = Some(n.id());
                        } else {
                            stack.push(0);
                        }
                    }
                    Node::Text(t) => {
                        if let Some(top) = stack.last_mut() {
                            *top += visible_chars(t);
                        }
                    }
                    _ => {}
                }
            }
            Edge::Close(n) => {
                if let Some(id) = skip {
                    if id == n.id() {
                        skip = None;
                    }
                    continue;
                }
                if n.value().is_element() {
                    let len = stack.pop().unwrap_or(0);
                    lengths.insert(n.id(), len);
                    if let Some(top) = stack.last_mut() {
                        *top += len;
                    }
                }
            }
        }
    }
    lengths
}

/// What the serializer should do with an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Open {
    /// Write the element and walk its children.
    Emit,
    /// Write nothing (or what the hook already wrote) and skip the subtree.
    Skip,
    /// Write the children but not the element's own tags.
    Unwrap,
}

/// Rewrite hooks for [`serialize_node`] / [`serialize_children`].
pub(crate) trait Hook {
    /// Decide how to serialize `node` (always an element). `depth` is the number of emitted
    /// elements enclosing it. A hook returning [`Open::Skip`] may have written replacement
    /// markup to `out`; a hook that recurses into the serializer must pass the depth on (see
    /// [`serialize_children_at`]) so the [`MAX_ELEMENT_DEPTH`] bound holds for the whole output.
    fn open(&mut self, node: NodeRef<'_>, el: &Element, depth: usize, out: &mut String) -> Open;

    /// Write the attributes of `el` (each with a leading space). The default writes them all.
    fn write_attrs(&self, el: &Element, out: &mut String) {
        for (name, value) in el.attrs() {
            write_attr(out, name, value);
        }
    }
}

/// A hook that keeps everything as parsed.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct KeepAll;

#[cfg(test)]
impl Hook for KeepAll {
    fn open(&mut self, _: NodeRef<'_>, _: &Element, _: usize, _: &mut String) -> Open {
        Open::Emit
    }
}

/// Write ` name="value"` with the value escaped.
pub(crate) fn write_attr(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Append `text` escaped for an HTML text node.
pub(crate) fn push_escaped_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
}

/// Serialize every child of `parent` (not `parent` itself).
pub(crate) fn serialize_children(parent: NodeRef<'_>, hook: &mut dyn Hook, out: &mut String) {
    serialize_children_at(parent, hook, out, 0);
}

/// [`serialize_children`] for output that will sit inside `depth` already-emitted elements.
pub(crate) fn serialize_children_at(
    parent: NodeRef<'_>,
    hook: &mut dyn Hook,
    out: &mut String,
    depth: usize,
) {
    for child in parent.children() {
        serialize_node_at(child, hook, out, depth);
    }
}

/// Serialize `node` and its subtree. Comments, doctypes and processing instructions are
/// dropped.
pub(crate) fn serialize_node(node: NodeRef<'_>, hook: &mut dyn Hook, out: &mut String) {
    serialize_node_at(node, hook, out, 0);
}

fn serialize_node_at(node: NodeRef<'_>, hook: &mut dyn Hook, out: &mut String, depth: usize) {
    // One entry per open element: whether its tags were written.
    let mut stack: Vec<bool> = Vec::new();
    let mut emitted_depth = depth;
    let mut skip: Option<NodeId> = None;
    for edge in node.traverse() {
        match edge {
            Edge::Open(n) => {
                if skip.is_some() {
                    continue;
                }
                match n.value() {
                    Node::Element(el) => {
                        let mut action = hook.open(n, el, emitted_depth, out);
                        if action == Open::Emit && emitted_depth >= MAX_ELEMENT_DEPTH {
                            action = Open::Unwrap;
                        }
                        match action {
                            Open::Skip => skip = Some(n.id()),
                            Open::Unwrap => stack.push(false),
                            Open::Emit => {
                                out.push('<');
                                out.push_str(el.name());
                                hook.write_attrs(el, out);
                                out.push('>');
                                stack.push(true);
                                emitted_depth += 1;
                            }
                        }
                    }
                    Node::Text(t) => {
                        // Raw text is written unescaped only inside its own (emitted) element;
                        // an unwrapped `<xmp>` must not turn its text into live markup.
                        let raw_parent = stack.last() == Some(&true)
                            && n.parent()
                                .and_then(|p| p.value().as_element().map(|e| is_raw_text(e.name())))
                                .unwrap_or(false);
                        if raw_parent {
                            out.push_str(t);
                        } else {
                            push_escaped_text(out, t);
                        }
                    }
                    _ => {}
                }
            }
            Edge::Close(n) => {
                if let Some(id) = skip {
                    if id == n.id() {
                        skip = None;
                    }
                    continue;
                }
                if let Node::Element(el) = n.value()
                    && stack.pop().unwrap_or(false)
                {
                    emitted_depth = emitted_depth.saturating_sub(1);
                    if !is_void(el.name()) {
                        out.push_str("</");
                        out.push_str(el.name());
                        out.push('>');
                    }
                }
            }
        }
    }
}

/// Element nesting depth of the deepest element under `root`.
pub(crate) fn max_depth(root: NodeRef<'_>) -> usize {
    let mut depth = 0usize;
    let mut deepest = 0usize;
    for edge in root.traverse() {
        match edge {
            Edge::Open(n) if n.value().is_element() => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            Edge::Close(n) if n.value().is_element() => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srcset_candidates() {
        assert_eq!(
            srcset_urls("a.png 1x, b.png 2x,c.png"),
            vec!["a.png", "b.png", "c.png"]
        );
        assert_eq!(
            srcset_urls("  img,with,commas.png 100w , x.png"),
            vec!["img,with,commas.png", "x.png"]
        );
        assert_eq!(srcset_urls("a.png,b.png"), vec!["a.png,b.png"]);
        assert_eq!(srcset_urls(""), Vec::<&str>::new());
        assert_eq!(srcset_urls("a.png (x, y), b.png"), vec!["a.png", "b.png"]);
    }

    #[test]
    fn serializer_round_trips_simple_markup() {
        let doc = Html::parse_document("<p class=\"x\">a &amp; b<br>c</p><!-- gone -->");
        let mut out = String::new();
        serialize_children(body_or_root(&doc), &mut KeepAll, &mut out);
        assert_eq!(out, "<p class=\"x\">a &amp; b<br>c</p>");
    }

    #[test]
    fn unwrapped_raw_text_is_escaped() {
        struct UnwrapXmp;
        impl Hook for UnwrapXmp {
            fn open(&mut self, _: NodeRef<'_>, el: &Element, _: usize, _: &mut String) -> Open {
                if el.name() == "xmp" {
                    Open::Unwrap
                } else {
                    Open::Emit
                }
            }
        }
        let doc = Html::parse_document("<xmp><script>x()</script></xmp>");
        let mut out = String::new();
        serialize_children(body_or_root(&doc), &mut UnwrapXmp, &mut out);
        assert_eq!(out, "&lt;script&gt;x()&lt;/script&gt;");
    }

    #[test]
    fn max_depth_counts_elements() {
        let doc = Html::parse_document("<div><p><b>x</b></p></div><p>y</p>");
        // html > body > div > p > b
        assert_eq!(max_depth(doc.tree.root()), 5);
    }

    #[test]
    fn serializer_bounds_depth() {
        let html = "<div>".repeat(MAX_ELEMENT_DEPTH * 3) + "deep";
        let doc = Html::parse_document(&html);
        let mut out = String::new();
        serialize_children(body_or_root(&doc), &mut KeepAll, &mut out);
        assert_eq!(out.matches("<div>").count(), MAX_ELEMENT_DEPTH);
        assert!(out.contains("deep"));
    }
}
