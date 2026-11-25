//! HTML parsing with a bounded cost.
//!
//! html5ever has no limits, and several of its steps cost more than linear time: a start tag may
//! scan every open element, an attribute is compared with every earlier one of its tag, and a
//! paragraph reopens every unclosed formatting element. A small hostile page can therefore use a
//! CPU for hours, or any amount of memory. [`parse`] drives the same tokenizer and tree builder in
//! small pieces, with limits no real page comes near:
//!
//! - **nesting**: a start tag past [`Limits::open`] is ignored with its end tag, so its content
//!   stays, one level up (browsers flatten at 512 levels);
//! - **attributes**: those past [`Limits::attrs`] of one tag are dropped;
//! - **size of the tree**: parsing ends once it holds [`Limits::nodes`] nodes and attributes;
//! - **formatting**: parsing ends once its formatting elements (`<b>`, `<i>`, ...) had more than
//!   [`Limits::compared`] attributes compared with those of open ones.
//!
//! Only the last two lose content, so they are reported ([`Parsed::truncated`]).
//!
//! Between pieces it asks `stop`, which ends a parse whose request is over.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use ego_tree::NodeId;
use html5ever::buffer_queue::BufferQueue;
use html5ever::interface::Tracer;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{TreeBuilder, TreeBuilderOpts, TreeSink};
use html5ever::{LocalName, TokenizerResult, local_name};
use scraper::{Html, HtmlTreeSink, Node};

/// Bytes given to the tokenizer at once; what a tag may cost past its attribute limit.
const PIECE: usize = 1024;
/// Pieces between two questions to `stop`.
const ASK_EVERY: usize = 16;
/// `<html>` and `<body>` tags whose attributes are merged into the first one.
const MERGED_ROOTS: usize = 16;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Open elements, plus formatting elements that would be reopened.
    pub(crate) open: usize,
    /// Attributes of one tag.
    pub(crate) attrs: usize,
    /// Nodes and attributes of the document.
    pub(crate) nodes: usize,
    /// Attributes compared to find formatting elements that are alike.
    pub(crate) compared: usize,
}

pub(crate) const LIMITS: Limits = Limits {
    open: 1024,
    attrs: 256,
    nodes: 2_000_000,
    compared: 20_000_000,
};

/// A parsed document.
pub(crate) struct Parsed {
    pub(crate) doc: Html,
    /// Some limit applied, so the source itself must not be given to another parser.
    pub(crate) limited: bool,
    /// Content was lost to [`Limits::nodes`] or [`Limits::compared`].
    pub(crate) truncated: bool,
}

/// [`parse`] without a request to end it.
pub(crate) fn parse_whole(html: &str) -> Html {
    parse(html, &|| false).map_or_else(Html::new_document, |p| p.doc)
}

/// Parse a document, or return `None` as soon as `stop` says so.
pub(crate) fn parse(html: &str, stop: &dyn Fn() -> bool) -> Option<Parsed> {
    parse_within(html, &LIMITS, stop)
}

fn parse_within(html: &str, limits: &Limits, stop: &dyn Fn() -> bool) -> Option<Parsed> {
    let sink = HtmlTreeSink::new(Html::new_document());
    let guard = Guard {
        builder: TreeBuilder::new(sink, TreeBuilderOpts::default()),
        limits: *limits,
        tokens: Cell::new(0),
        roots: Cell::new(0),
        seen: Cell::new(0),
        size: Cell::new(0),
        compared: Cell::new(0),
        ignored: RefCell::default(),
        limited: Cell::new(false),
    };
    let tokenizer = Tokenizer::new(guard, TokenizerOpts::default());
    let input = BufferQueue::default();
    let feed = |text: &str| {
        input.push_back(StrTendril::from_slice(text));
        while !matches!(tokenizer.feed(&input), TokenizerResult::Done) {}
    };
    let guard = &tokenizer.sink;
    let mut tag = OpenTag::default();
    let mut truncated = false;
    for (n, piece) in pieces(html).enumerate() {
        if n % ASK_EVERY == 0 && stop() {
            return None;
        }
        let mut rest = piece;
        while !rest.is_empty() {
            let (admitted, later) = tag.admit(rest, limits.attrs, &guard.limited);
            if !admitted.is_empty() {
                let tokens = guard.tokens.get();
                feed(admitted);
                tag.fed(admitted, guard.tokens.get() != tokens);
            }
            rest = later;
        }
        if guard.size.get() > limits.nodes || guard.compared.get() > limits.compared {
            truncated = true;
            guard.limited.set(true);
            break;
        }
    }
    tokenizer.end();
    let limited = tokenizer.sink.limited.get();
    Some(Parsed {
        doc: tokenizer.sink.builder.sink.finish(),
        limited,
        truncated,
    })
}

/// `html` in pieces of at most [`PIECE`] bytes that hold no `<` but as their first byte.
fn pieces(html: &str) -> impl Iterator<Item = &str> {
    let mut rest = html;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = rest
            .bytes()
            .take(PIECE)
            .skip(1)
            .position(|b| b == b'<')
            .map_or(PIECE.min(rest.len()), |at| at + 1);
        while !rest.is_char_boundary(end) {
            end += 1;
        }
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

/// The tree builder behind the limits on elements.
struct Guard {
    builder: TreeBuilder<NodeId, HtmlTreeSink>,
    limits: Limits,
    /// Tokens other than parse errors, which are also reported inside a tag.
    tokens: Cell<u64>,
    roots: Cell<usize>,
    /// Nodes counted into `size`.
    seen: Cell<usize>,
    size: Cell<usize>,
    compared: Cell<usize>,
    /// Ignored start tags whose end tags must be ignored too.
    ignored: RefCell<HashMap<LocalName, usize>>,
    limited: Cell<bool>,
}

/// What is open.
struct Open<'a> {
    html: &'a Html,
    elements: Cell<usize>,
    /// Attributes of formatting elements, when they matter.
    formatting: Option<Cell<usize>>,
}

impl Tracer for Open<'_> {
    type Handle = NodeId;
    fn trace_handle(&self, node: &NodeId) {
        self.elements.set(self.elements.get() + 1);
        if let Some(total) = &self.formatting
            && let Some(node) = self.html.tree.get(*node)
            && let Some(element) = node.value().as_element()
            && is_formatting(element.name())
        {
            total.set(total.get() + element.attrs().count());
        }
    }
}

impl Guard {
    /// Whether to ignore a tag because of the nesting limit.
    fn ignores(&self, tag: &Tag) -> bool {
        match tag.kind {
            TagKind::EndTag => {
                let mut ignored = self.ignored.borrow_mut();
                match ignored.get_mut(&tag.name) {
                    Some(n) if *n > 0 => {
                        *n -= 1;
                        true
                    }
                    _ => false,
                }
            }
            TagKind::StartTag => {
                let (elements, compared) = {
                    let html = self.builder.sink.0.borrow();
                    let open = Open {
                        html: &html,
                        elements: Cell::new(0),
                        formatting: is_formatting(&tag.name).then(Cell::default),
                    };
                    self.builder.trace_handles(&open);
                    (
                        open.elements.get(),
                        open.formatting.map_or(0, Cell::into_inner),
                    )
                };
                self.compared.set(self.compared.get() + compared);
                let foreign = self
                    .builder
                    .adjusted_current_node_present_but_not_in_html_namespace();
                if elements < self.limits.open || (is_leaf(&tag.name) && !foreign) {
                    return false;
                }
                *self
                    .ignored
                    .borrow_mut()
                    .entry(tag.name.clone())
                    .or_default() += 1;
                self.limited.set(true);
                true
            }
        }
    }

    fn trim(&self, tag: &mut Tag) {
        if tag.attrs.len() > self.limits.attrs {
            tag.attrs.truncate(self.limits.attrs);
            self.limited.set(true);
        }
        if matches!(tag.name, local_name!("html") | local_name!("body")) {
            self.roots.set(self.roots.get() + 1);
            if self.roots.get() > MERGED_ROOTS && !tag.attrs.is_empty() {
                tag.attrs.clear();
                self.limited.set(true);
            }
        }
    }

    /// Count what the last token added.
    fn measure(&self) {
        let html = self.builder.sink.0.borrow();
        let values = html.tree.values();
        let total = values.len();
        let added = total - self.seen.replace(total);
        let attrs: usize = values
            .rev()
            .take(added)
            .filter_map(Node::as_element)
            .map(|e| e.attrs().count())
            .sum();
        self.size.set(self.size.get() + added + attrs);
    }
}

impl TokenSink for Guard {
    type Handle = NodeId;

    fn process_token(&self, mut token: Token, line: u64) -> TokenSinkResult<NodeId> {
        match &mut token {
            Token::ParseError(_) => return self.builder.process_token(token, line),
            Token::TagToken(tag) => {
                self.tokens.set(self.tokens.get() + 1);
                if self.ignores(tag) {
                    return TokenSinkResult::Continue;
                }
                self.trim(tag);
            }
            _ => self.tokens.set(self.tokens.get() + 1),
        }
        let result = self.builder.process_token(token, line);
        self.measure();
        result
    }

    fn end(&self) {
        self.builder.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.builder
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

fn is_formatting(name: &str) -> bool {
    matches!(
        name,
        "a" | "b"
            | "big"
            | "code"
            | "em"
            | "font"
            | "i"
            | "nobr"
            | "s"
            | "small"
            | "strike"
            | "strong"
            | "tt"
            | "u"
    )
}

/// HTML elements that hold no elements: void ones, and those whose text the tokenizer reads
/// differently once they are open.
fn is_leaf(name: &LocalName) -> bool {
    matches!(
        &**name,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "image"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
            | "iframe"
            | "noembed"
            | "noframes"
            | "noscript"
            | "plaintext"
            | "script"
            | "style"
            | "textarea"
            | "title"
            | "xmp"
    )
}

/// Where a tag the tokenizer has not finished is, so that attributes past the limit can be
/// withheld from it: it compares every attribute with all earlier ones of its tag.
#[derive(Debug, Default)]
struct OpenTag {
    state: At,
    attrs: usize,
    withholding: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum At {
    /// Not in a tag.
    #[default]
    Outside,
    /// In a comment, doctype or the like, until the next token.
    Declaration,
    TagName,
    BeforeName,
    Name,
    AfterName,
    BeforeValue,
    Quoted(u8),
    Unquoted,
}

impl OpenTag {
    /// The part of `piece` the tokenizer should see now, and what to ask about after that.
    fn admit<'a>(
        &mut self,
        piece: &'a str,
        limit: usize,
        limited: &Cell<bool>,
    ) -> (&'a str, &'a str) {
        if !self.withholding {
            if self.attrs <= limit {
                return (piece, "");
            }
            // The tag can only be ended while the tokenizer is not in a quoted value.
            if let At::Quoted(quote) = self.state {
                let end = piece.bytes().position(|b| b == quote);
                return piece.split_at(end.map_or(piece.len(), |at| at + 1));
            }
            self.withholding = true;
            limited.set(true);
        }
        for (i, byte) in piece.bytes().enumerate() {
            self.step(byte);
            if self.state == At::Outside {
                *self = Self::default();
                return piece.get(i..).map_or(("", ""), |end| (end, ""));
            }
        }
        ("", "")
    }

    /// `piece` was fed, and either completed some token or not.
    fn fed(&mut self, piece: &str, token: bool) {
        if token {
            *self = Self::default();
            return;
        }
        let mut bytes = piece.bytes();
        if self.state == At::Outside {
            let start = piece.as_bytes();
            self.state = match (start.first(), start.get(1), start.get(2)) {
                (Some(b'<'), Some(b'/'), Some(c)) | (Some(b'<'), Some(c), _)
                    if c.is_ascii_alphabetic() =>
                {
                    At::TagName
                }
                _ => At::Declaration,
            };
            bytes.next();
            if start.get(1) == Some(&b'/') {
                bytes.next();
            }
        }
        for byte in bytes {
            self.step(byte);
        }
    }

    /// The attribute part of the tokenizer's state machine.
    fn step(&mut self, byte: u8) {
        let space = byte.is_ascii_whitespace();
        let mut named = || {
            self.attrs += 1;
            At::Name
        };
        self.state = match (self.state, byte) {
            (At::Outside | At::Declaration, _) => self.state,
            (At::Quoted(quote), b) => {
                if b == quote {
                    At::BeforeName
                } else {
                    self.state
                }
            }
            (At::BeforeValue, b'"' | b'\'') => At::Quoted(byte),
            (At::BeforeValue, _) if space => At::BeforeValue,
            (_, b'>') => At::Outside,
            (At::BeforeValue | At::Unquoted, _) if !space => At::Unquoted,
            (At::TagName | At::Unquoted, _) if space => At::BeforeName,
            (_, b'/') => At::BeforeName,
            (At::TagName, _) => At::TagName,
            (At::Name | At::AfterName, b'=') => At::BeforeValue,
            (At::Name | At::AfterName, _) if space => At::AfterName,
            (At::Name, _) => At::Name,
            (_, _) if space => At::BeforeName,
            (_, _) => named(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIGHT: Limits = Limits {
        open: 12,
        attrs: 4,
        nodes: 200,
        compared: 1000,
    };

    fn never() -> bool {
        false
    }

    fn tight(html: &str) -> Parsed {
        parse_within(html, &TIGHT, &never).unwrap()
    }

    fn text(parsed: &Parsed) -> String {
        parsed.doc.root_element().text().collect()
    }

    fn depth(parsed: &Parsed) -> usize {
        let nodes = parsed.doc.tree.nodes();
        nodes.map(|n| n.ancestors().count()).max().unwrap()
    }

    /// Whatever the pieces, within the limits the result is html5ever's own.
    #[test]
    fn within_the_limits_the_tree_is_the_reference_tree() {
        let long = "long text &amp; more ".repeat(400);
        let comment = format!("<!-- if a <b and {} --><p>after</p>", "c d ".repeat(900));
        let script = format!(
            "<script>if (a <b c d {} ) </scr x=1 y</script><p>z",
            "e f ".repeat(900)
        );
        let value = format!(
            "<iframe srcdoc=\"{}\" a='<'>x</iframe><p>z",
            "g <h i=\"j\" ".replace('"', "&quot;").repeat(300)
        );
        let many: String = (0..200).map(|i| format!(" a{i}=\"<b c='{i}'>\"")).collect();
        for html in [
            "",
            "<",
            "a < b <3 c </ d <! e <? f",
            "<!doctype html><html lang=en><head><title>a &lt b</title><body class=x>\r\n<p>one<p>two\u{0}",
            "<table><td>x<table><tr>y<b>z</table></table><p>\u{e9}\u{1F600}&notit;&#x41",
            "<b><p>x</b>y</p><a href=1>q<a href=2>r</a><svg><title>t<style><p>u</svg><math><mi><![CDATA[ <a b c> ]]>",
            "<textarea></textare <b></textarea><plaintext><p>never parsed</p>",
            "<div a=1 a=2 b='x' c=\"y\" d e = f / g=h/>x</div a b><p =x '\"=y><input/value>",
            &long,
            &comment,
            &script,
            &value,
            &format!("<p{many}>x</p{many}>y"),
            &format!("\u{feff}<p title=\"{}\">x", "\u{e9}".repeat(1500)),
        ] {
            let parsed = parse(html, &never).unwrap();
            assert_eq!(parsed.doc, Html::parse_document(html), "{html:.200}");
            assert!(!parsed.limited && !parsed.truncated, "{html:.200}");
        }
    }

    #[test]
    fn pieces_cover_the_text_and_start_at_every_tag() {
        let html = format!(
            "a<b>{}<<c\u{e9}{}",
            "x".repeat(3000),
            "\u{1F600}".repeat(700)
        );
        let all: Vec<&str> = pieces(&html).collect();
        assert_eq!(all.concat(), html);
        assert!(
            all.iter()
                .all(|p| p.len() <= PIECE + 3 && p.rfind('<').is_none_or(|at| at == 0))
        );
    }

    #[test]
    fn deep_nesting_is_flattened_without_losing_text() {
        let html = format!(
            "{}mid{}<p>end</p>",
            "<div>x".repeat(50),
            "</div>".repeat(50)
        );
        let parsed = tight(&html);
        assert_eq!(text(&parsed), "x".repeat(50) + "midend");
        assert!(depth(&parsed) <= TIGHT.open + 2 && parsed.limited && !parsed.truncated);
        // The end tags of flattened elements closed nothing: `<p>` is back at the top.
        let p = scraper::Selector::parse("body > p").unwrap();
        assert_eq!(parsed.doc.select(&p).count(), 1);
        let html = format!(
            "<div id=outer>{}{}<p>in</p></div><p>out</p>",
            "<div>".repeat(50),
            "</div>".repeat(50)
        );
        let parsed = tight(&html);
        for place in ["#outer > p", "body > p"] {
            let p = scraper::Selector::parse(place).unwrap();
            assert_eq!(parsed.doc.select(&p).count(), 1, "{place}");
        }
        // A raw-text element is never flattened: its content would turn into markup.
        let parsed = tight(&("<div>".repeat(30) + "<script>'<p>no'</script><br>yes"));
        let s = scraper::Selector::parse("script").unwrap();
        assert_eq!(parsed.doc.select(&s).count(), 1);
        // ... unless it is not one, inside SVG.
        for name in ["title", "style", "script", "image"] {
            assert!(
                depth(&tight(&format!("<svg>{}", format!("<{name}>").repeat(80))))
                    <= TIGHT.open + 2
            );
        }
    }

    #[test]
    fn surplus_attributes_are_dropped_and_the_next_tag_is_whole() {
        for body in [
            (0..3000).map(|i| format!(" a{i}=v")).collect::<String>(),
            (0..3000).map(|i| format!(" a{i}='<x y=\">\" '")).collect(),
            (0..3000).map(|i| format!("/a{i}")).collect(),
            (0..3000).map(|i| format!(" a{i} = \"v>w\"")).collect(),
        ] {
            let parsed = tight(&format!("<i{body}>in</i><p id=z>after</p>"));
            let first = scraper::Selector::parse("body > i").unwrap();
            let el = parsed.doc.select(&first).next().unwrap();
            assert_eq!(
                (el.value().attrs().count(), el.value().attr("a0").is_some()),
                (4, true)
            );
            assert_eq!(text(&parsed), "inafter");
            assert!(parsed.limited && !parsed.truncated);
        }
        // A tag that never ends is not a reason to keep scanning or to lose what came before.
        let endless = format!("<p>before</p><i{}", " a b".repeat(3000));
        assert_eq!(text(&tight(&endless)), "before");
        let roots: String = (0..100)
            .map(|i| format!("<html a{i}><body b{i}>"))
            .collect();
        let merged = tight(&roots).doc.root_element().value().attrs().count();
        assert!(merged <= MERGED_ROOTS, "{merged}");
    }

    #[test]
    fn surplus_attributes_are_withheld_from_the_tokenizer() {
        let limited = Cell::new(false);
        let mut tag = OpenTag::default();
        for piece in ["<i a='", "<b' b='", "<b' c='"] {
            assert_eq!(tag.admit(piece, 2, &limited), (piece, ""));
            tag.fed(piece, false);
        }
        // In a quoted value the tag can't end; right after it, it can.
        assert_eq!(tag.admit("<b' d='", 2, &limited), ("<b'", " d='"));
        tag.fed("<b'", false);
        assert_eq!(tag.admit(" d='", 2, &limited), ("", ""));
        assert_eq!(tag.admit("<b>' e", 2, &limited), ("", ""));
        assert_eq!(tag.admit(" f>text", 2, &limited), (">text", ""));
        assert!(limited.get() && !tag.withholding && tag.state == At::Outside);
    }

    #[test]
    fn surplus_nodes_end_the_document_and_are_reported() {
        let parsed = tight(&("<p>x".repeat(5000)));
        assert!(parsed.truncated && parsed.limited);
        assert!(text(&parsed).len() >= 80 && parsed.doc.tree.values().len() < 220);
        // So do formatting elements that are compared with too many others.
        let roomy = Limits {
            nodes: 100_000,
            ..TIGHT
        };
        let html = format!("<b a b c d><b a b c e>{}", "<b></b>".repeat(500));
        assert!(parse_within(&html, &roomy, &never).unwrap().truncated);
        // So do formatting elements that every paragraph reopens.
        let reopening = "<p><b><i>".to_string();
        let parsed = tight(&(reopening + &"<p>x".repeat(5000)));
        assert!(parsed.truncated && parsed.doc.tree.values().len() < 250);
        // Attributes count: formatting elements are copied with theirs.
        let html = format!("<p><b a b c d><i a b c d>{}", "<p>x".repeat(5000));
        assert!(tight(&html).doc.tree.values().len() < 150);
    }

    #[test]
    fn a_stopped_parse_returns_nothing_and_soon() {
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        assert!(parse(&"<p>x".repeat(100_000), &stop).is_none());
        assert_eq!(asked.get(), 4);
    }

    proptest::proptest! {
        #[test]
        fn any_markup_parses_like_the_reference(
            parts in proptest::collection::vec(
                proptest::sample::select(vec![
                    "<", ">", "</", "/", "=", "'", "\"", " ", "a", "p", "b", "!--", "-->", "&", "&lt;",
                    "<p>", "</p>", "<b x=1>", "<table>", "<td>", "<script>", "</script>", "<svg>",
                    "<title>", "</title>", "<![CDATA[", "]]>", "\r\n", "\u{e9}", "<a href='x<y'>",
                ]),
                0..60,
            ),
        ) {
            let html = parts.concat();
            proptest::prop_assert_eq!(parse(&html, &never).unwrap().doc, Html::parse_document(&html));
        }
    }
}
