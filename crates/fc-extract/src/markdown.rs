//! Step 6: cleaned HTML → Markdown, plus the separate whitespace normalizer.
//!
//! `htmd` does the conversion. A pre-pass over the DOM fixes the cases it does not cover the
//! way we want:
//!
//! - **code blocks**: every `<pre>` becomes `<pre><code class="language-x">TEXT</code></pre>`,
//!   where `x` comes from `language-x` / `lang-x` / `highlight-x` / `brush: x` classes or
//!   `data-lang` / `data-language` on the `<pre>` or its `<code>`, and highlighter markup is
//!   flattened to text (htmd only fences `<pre><code>` and only reads `language-x`);
//! - **tables**: htmd only emits a GFM table when the table has explicit `<th>` headers and
//!   drops `<th>` cells in body rows; the pre-pass makes the first row the header row, turns
//!   later `<th>` into `<td>`, and expands `colspan` into empty cells. Layout tables (one
//!   column, `role="presentation"`, nested tables) are unwrapped into blocks instead;
//! - **block links**: an `<a>` containing block elements is unwrapped (Markdown links are
//!   inline).

use htmd::HtmlToMarkdown;
use htmd::options::{BrStyle, BulletListMarker, HrStyle, Options};
use scraper::ElementRef;
use scraper::node::Element;

use crate::dom::{
    Hook, MAX_ELEMENT_DEPTH, NodeRef, Open, body_or_root, push_escaped_text, serialize_children,
    serialize_children_at, write_attr,
};

use crate::parse::parse;

/// Upper bound for `colspan` expansion.
const MAX_COLSPAN: usize = 64;

/// Empty cells any table may have, besides a multiple of the cells it holds.
const MAX_EMPTY_CELLS: usize = 10_000;

/// Convert cleaned HTML (a fragment or a document) to Markdown: ATX headings, `-` bullets,
/// fenced code with the language from its class, GFM tables, inline links and images (made
/// absolute earlier by [`crate::clean_html`]) and Markdown escaping of literal text. The
/// result is passed through [`normalize_markdown`].
#[must_use]
pub fn to_markdown(clean_html: &str) -> String {
    markdown_within(clean_html, &|| false).unwrap_or_default()
}

pub(crate) fn markdown_within(clean_html: &str, stop: &dyn Fn() -> bool) -> Option<String> {
    let doc = parse(clean_html, stop)?.doc;
    let mut prepared = String::with_capacity(clean_html.len());
    serialize_children(
        body_or_root(&doc),
        &mut MarkdownPrep::default(),
        &mut prepared,
    );
    let converter = HtmlToMarkdown::builder()
        .options(Options {
            bullet_list_marker: BulletListMarker::Dash,
            ul_bullet_spacing: 1,
            ol_number_spacing: 1,
            br_style: BrStyle::Backslash,
            hr_style: HrStyle::Dashes,
            ..Options::default()
        })
        .skip_tags(vec![
            "script", "style", "noscript", "template", "head", "iframe", "svg", "canvas", "object",
            "embed",
        ])
        .build();
    if stop() {
        return None;
    }
    let markdown = converter.convert(&prepared).unwrap_or_default();
    Some(normalize_markdown(&markdown))
}

/// Whitespace normalizer for Markdown:
///
/// - line endings become `\n`;
/// - trailing whitespace is trimmed from every line;
/// - runs of blank lines collapse to a single blank line, except inside fenced code blocks;
/// - leading and trailing blank lines are removed, and the result has no trailing newline.
///
/// Idempotent: `normalize_markdown(&normalize_markdown(s)) == normalize_markdown(s)`.
#[must_use]
pub fn normalize_markdown(md: &str) -> String {
    let unified = md.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut pending_blank = false;
    for raw in unified.split('\n') {
        let line = raw.trim_end();
        let in_fence = fence.is_some();
        if let Some(marker) = fence_marker(line) {
            fence = match fence {
                None => Some(marker),
                Some((c, n)) if marker.0 == c && marker.1 >= n && is_closing_fence(line) => None,
                open => open,
            };
        }
        if line.is_empty() {
            if in_fence {
                out.push(line);
            } else {
                pending_blank = true;
            }
            continue;
        }
        if pending_blank && !out.is_empty() {
            out.push("");
        }
        pending_blank = false;
        out.push(line);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// The fence character and length if `line` opens/closes a fenced code block.
fn fence_marker(line: &str) -> Option<(char, usize)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = line.get(indent..)?;
    let c = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = rest.chars().take_while(|x| *x == c).count();
    if n < 3 {
        return None;
    }
    // A backtick fence's info string may not contain backticks.
    if c == '`' && rest.get(n..).is_some_and(|info| info.contains('`')) {
        return None;
    }
    Some((c, n))
}

/// A closing fence has nothing after the fence characters.
fn is_closing_fence(line: &str) -> bool {
    line.trim().chars().all(|c| c == '`' || c == '~')
}

/// Tables nested deeper than this (layout inside layout inside ...) are left to htmd.
const MAX_TABLE_NESTING: usize = 16;

/// The DOM pre-pass described in the module docs.
#[derive(Debug, Default)]
struct MarkdownPrep {
    /// Number of GFM-table cells being written around the current node.
    data_cells: usize,
    /// Number of tables being rewritten around the current node.
    tables: usize,
}

impl Hook for MarkdownPrep {
    fn open(&mut self, node: NodeRef<'_>, el: &Element, depth: usize, out: &mut String) -> Open {
        match el.name() {
            "pre" => {
                write_code_block(node, out);
                Open::Skip
            }
            // A table inside a GFM cell stays as is (htmd renders it as text); so does one
            // nested too deep to rewrite within the depth bound.
            "table"
                if self.data_cells == 0
                    && self.tables < MAX_TABLE_NESTING
                    && depth + 4 < MAX_ELEMENT_DEPTH =>
            {
                self.tables += 1;
                write_table(node, el, self, depth, out);
                self.tables -= 1;
                Open::Skip
            }
            // A link wrapping blocks (a card, or an unclosed `<a>` swallowing the page) cannot be
            // a Markdown link; keep its content and drop the link.
            "a" if node
                .descendants()
                .skip(1)
                .any(|d| d.value().as_element().is_some_and(|e| is_block(e.name()))) =>
            {
                Open::Unwrap
            }
            _ => Open::Emit,
        }
    }
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "dialog"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

/// The language named by a class such as `language-rust`, `lang-rust`, `highlight-rust` or
/// `brush: rust`, or by `data-lang` / `data-language`.
fn code_language(el: &Element) -> Option<String> {
    let from_data = el
        .attr("data-lang")
        .or_else(|| el.attr("data-language"))
        .map(str::to_owned);
    let class = el.attr("class").unwrap_or("");
    let from_class = class.split_ascii_whitespace().find_map(|token| {
        ["language-", "lang-", "highlight-source-", "highlight-"]
            .iter()
            .find_map(|prefix| token.strip_prefix(prefix))
            .map(str::to_owned)
    });
    let from_brush = class.split(';').find_map(|part| {
        part.trim()
            .strip_prefix("brush:")
            .map(|v| v.trim().to_owned())
    });
    from_data
        .or(from_class)
        .or(from_brush)
        .map(|lang| {
            lang.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-' | '_' | '.'))
                .collect::<String>()
        })
        .filter(|lang| !lang.is_empty())
}

fn write_code_block(pre: NodeRef<'_>, out: &mut String) {
    let mut text = String::new();
    for n in pre.descendants() {
        if let Some(t) = n.value().as_text() {
            text.push_str(t);
        } else if n.value().as_element().is_some_and(|e| e.name() == "br") {
            text.push('\n');
        }
    }
    if text.trim().is_empty() {
        return;
    }
    let code_child = pre
        .children()
        .filter_map(ElementRef::wrap)
        .find(|c| c.value().name() == "code");
    let language = code_child
        .and_then(|c| code_language(c.value()))
        .or_else(|| pre.value().as_element().and_then(code_language));
    out.push_str("<pre><code");
    if let Some(lang) = language {
        write_attr(out, "class", &format!("language-{lang}"));
    }
    out.push('>');
    push_escaped_text(out, &text);
    out.push_str("</code></pre>");
}

/// Rows of `table` (not of nested tables), in order.
fn table_rows(table: NodeRef<'_>) -> Vec<NodeRef<'_>> {
    let mut rows = Vec::new();
    for child in table.children() {
        match child.value().as_element().map(Element::name) {
            Some("tr") => rows.push(child),
            Some("thead" | "tbody" | "tfoot") => rows.extend(
                child
                    .children()
                    .filter(|r| r.value().as_element().is_some_and(|e| e.name() == "tr")),
            ),
            _ => {}
        }
    }
    rows
}

fn row_cells(row: NodeRef<'_>) -> Vec<NodeRef<'_>> {
    row.children()
        .filter(|c| {
            c.value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "td" | "th"))
        })
        .collect()
}

fn colspan(cell: NodeRef<'_>) -> usize {
    cell.value()
        .as_element()
        .and_then(|e| e.attr("colspan"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_COLSPAN)
}

fn write_table(
    table: NodeRef<'_>,
    el: &Element,
    prep: &mut MarkdownPrep,
    depth: usize,
    out: &mut String,
) {
    let rows = table_rows(table);
    let columns = rows
        .iter()
        .map(|r| row_cells(*r).into_iter().map(colspan).sum::<usize>())
        .max()
        .unwrap_or(0);
    // A Markdown table writes every row as wide as the widest one.
    let cells: usize = rows.iter().map(|r| row_cells(*r).len()).sum();
    let sparse = rows.len().saturating_mul(columns) > cells.saturating_mul(8) + MAX_EMPTY_CELLS;
    let nested = table
        .descendants()
        .skip(1)
        .any(|n| n.value().as_element().is_some_and(|e| e.name() == "table"));
    let presentation = el
        .attr("role")
        .is_some_and(|r| r.eq_ignore_ascii_case("presentation") || r.eq_ignore_ascii_case("none"));

    let captions = table.children().filter(|c| {
        c.value()
            .as_element()
            .is_some_and(|e| e.name() == "caption")
    });

    if columns <= 1 || nested || presentation || sparse {
        // A layout table, or one that would be almost all empty cells: keep its content as blocks.
        for caption in captions {
            out.push_str("<p>");
            serialize_children_at(caption, prep, out, depth + 1);
            out.push_str("</p>");
        }
        for row in &rows {
            for cell in row_cells(*row) {
                out.push_str("<div>");
                serialize_children_at(cell, prep, out, depth + 1);
                out.push_str("</div>");
            }
        }
        return;
    }

    out.push_str("<table>");
    prep.data_cells += 1;
    for caption in captions {
        out.push_str("<caption>");
        serialize_children_at(caption, prep, out, depth + 2);
        out.push_str("</caption>");
    }
    for (i, row) in rows.iter().enumerate() {
        let (tag, open_section, close_section) = match i {
            0 => ("th", "<thead>", "</thead>"),
            1 => ("td", "<tbody>", ""),
            _ => ("td", "", ""),
        };
        out.push_str(open_section);
        out.push_str("<tr>");
        for cell in row_cells(*row) {
            for span in 0..colspan(cell) {
                out.push('<');
                out.push_str(tag);
                out.push('>');
                if span == 0 {
                    // table > thead/tbody > tr > cell
                    serialize_children_at(cell, prep, out, depth + 4);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
        out.push_str("</tr>");
        out.push_str(close_section);
    }
    prep.data_cells -= 1;
    if rows.len() > 1 {
        out.push_str("</tbody>");
    }
    out.push_str("</table>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizer_rules() {
        assert_eq!(
            normalize_markdown("\n\n a  \r\n\r\n\r\n\r\nb\t\n\n"),
            " a\n\nb"
        );
        assert_eq!(normalize_markdown(""), "");
        assert_eq!(normalize_markdown("\n \n\t\n"), "");
        assert_eq!(
            normalize_markdown("```py\nx = 1\n\n\n\ny = 2\n```\n\n\n\nz"),
            "```py\nx = 1\n\n\n\ny = 2\n```\n\nz"
        );
    }

    #[test]
    fn code_language_sources() {
        let md = to_markdown(r#"<pre class="lang-go"><span>x</span> := 1</pre>"#);
        assert_eq!(md, "```go\nx := 1\n```");
        let md = to_markdown(r#"<pre data-lang="sh"><code>ls</code></pre>"#);
        assert_eq!(md, "```sh\nls\n```");
        let md = to_markdown(r#"<pre class="brush: js; gutter: false">a()</pre>"#);
        assert_eq!(md, "```js\na()\n```");
    }

    #[test]
    fn headerless_tables_get_a_header_row() {
        let md = to_markdown(
            "<table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>",
        );
        assert_eq!(md, "| a | b |\n| - | - |\n| c | d |");
    }

    #[test]
    fn layout_tables_are_unwrapped() {
        let md = to_markdown("<table><tr><td><p>only</p><p>column</p></td></tr></table>");
        assert_eq!(md, "only\n\ncolumn");
    }
}
