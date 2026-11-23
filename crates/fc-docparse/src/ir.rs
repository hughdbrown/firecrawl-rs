//! The block model the office-format readers produce, and its Markdown and HTML renderers.

use std::fmt::Write as _;

/// A run of text with uniform formatting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Inline {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub link: Option<String>,
}

impl Inline {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// A block of a document, in reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    ListItem {
        ordered: bool,
        depth: u8,
        inlines: Vec<Inline>,
    },
    /// Rows of plain-text cells; the first row is the header.
    Table(Vec<Vec<String>>),
}

impl Node {
    pub(crate) fn heading(level: u8, text: impl Into<String>) -> Self {
        Node::Heading {
            level,
            inlines: vec![Inline::plain(text)],
        }
    }

    pub(crate) fn paragraph(text: impl Into<String>) -> Self {
        Node::Paragraph(vec![Inline::plain(text)])
    }
}

/// Plain text of a run list.
pub(crate) fn inlines_text(inlines: &[Inline]) -> String {
    inlines.iter().map(|i| i.text.as_str()).collect()
}

/// Whether a run list has no visible text.
pub(crate) fn inlines_blank(inlines: &[Inline]) -> bool {
    inlines.iter().all(|i| i.text.trim().is_empty())
}

/// Escape characters that would otherwise start Markdown inline syntax.
pub(crate) fn escape_md(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Escape a line start that Markdown would read as a block marker (`#`, `>`, `-`, `+`, `1.`).
pub(crate) fn escape_md_line_start(line: &str) -> String {
    let trimmed = line.trim_start();
    let first = trimmed.chars().next();
    let block_marker = match first {
        Some('#' | '>') => true,
        Some('-' | '+') => trimmed[1..].starts_with(' ') || trimmed.len() == 1,
        Some(c) if c.is_ascii_digit() => {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            let rest = &trimmed[digits..];
            (rest.starts_with(". ") || rest.starts_with(") ") || rest == "." || rest == ")")
                && digits <= 9
        }
        _ => false,
    };
    if !block_marker {
        return line.to_owned();
    }
    let indent = line.len() - trimmed.len();
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    // For `1.` the delimiter is escaped, for the others the marker itself.
    format!(
        "{}{}\\{}",
        &line[..indent],
        &trimmed[..digits],
        &trimmed[digits..]
    )
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c == '\n' {
            // A hard line break inside a paragraph.
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('\n');
            pending_space = false;
        } else if c.is_whitespace() && c != '\u{a0}' {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out
}

/// Merge neighbours with identical formatting and drop empty runs.
fn merge_inlines(inlines: &[Inline]) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    for run in inlines {
        if run.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(prev)
                if prev.bold == run.bold && prev.italic == run.italic && prev.link == run.link =>
            {
                prev.text.push_str(&run.text);
            }
            _ => out.push(run.clone()),
        }
    }
    out
}

/// Markdown for a run list. Emphasis markers hug the text; surrounding whitespace stays
/// outside them so the emphasis is recognized.
pub(crate) fn inlines_markdown(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for run in merge_inlines(inlines) {
        let text = run.text.replace(['\r', '\t'], " ");
        let core = text.trim();
        if core.is_empty() {
            out.push_str(&text);
            continue;
        }
        let lead = &text[..text.len() - text.trim_start().len()];
        let trail = &text[text.trim_end().len()..];
        let mut body = escape_md(core);
        match (run.bold, run.italic) {
            (true, true) => body = format!("***{body}***"),
            (true, false) => body = format!("**{body}**"),
            (false, true) => body = format!("*{body}*"),
            (false, false) => {}
        }
        if let Some(url) = &run.link {
            body = format!("[{body}]({})", url.replace(' ', "%20").replace(')', "%29"));
        }
        out.push_str(lead);
        out.push_str(&body);
        out.push_str(trail);
    }
    let collapsed = collapse_ws(&out);
    let lines: Vec<String> = collapsed
        .split('\n')
        .map(|l| escape_md_line_start(l.trim()))
        .collect();
    lines.join("  \n").trim().to_owned()
}

/// One table cell as a single Markdown table-cell string.
pub(crate) fn cell_markdown(cell: &str) -> String {
    let parts: Vec<String> = cell
        .split('\n')
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .map(|l| escape_md(&l).replace('|', "\\|"))
        .collect();
    parts.join("<br>")
}

/// A GFM table; the first row is the header. Rows are padded to the widest row. Returns
/// `None` for a table with no cells.
pub(crate) fn table_markdown(rows: &[Vec<String>]) -> Option<String> {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return None;
    }
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        out.push('|');
        for col in 0..width {
            let cell = row.get(col).map(|c| cell_markdown(c)).unwrap_or_default();
            let _ = write!(out, " {cell} |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            for _ in 0..width {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out.pop();
    Some(out)
}

/// Render nodes to Markdown: blocks separated by one blank line, consecutive list items by a
/// single newline. No trailing newline.
pub(crate) fn render_markdown(nodes: &[Node]) -> String {
    let mut out = String::new();
    let mut prev_was_list = false;
    // Whether the previous top-level list item was ordered: a change of kind is a new list.
    let mut prev_ordered = false;
    // Ordered-list counters per depth.
    let mut counters: Vec<u32> = Vec::new();
    for node in nodes {
        let (text, is_list) = match node {
            Node::Heading { level, inlines } => {
                let body = inlines_markdown(inlines).replace("  \n", " ");
                if body.is_empty() {
                    continue;
                }
                (
                    format!("{} {body}", "#".repeat(usize::from((*level).clamp(1, 6)))),
                    false,
                )
            }
            Node::Paragraph(inlines) => {
                let body = inlines_markdown(inlines);
                if body.is_empty() {
                    continue;
                }
                (body, false)
            }
            Node::ListItem {
                ordered,
                depth,
                inlines,
            } => {
                let body = inlines_markdown(inlines).replace("  \n", " ");
                if body.is_empty() {
                    continue;
                }
                let depth = usize::from(*depth).min(8);
                if depth == 0 {
                    if prev_was_list && prev_ordered != *ordered {
                        prev_was_list = false;
                    }
                    prev_ordered = *ordered;
                }
                if !prev_was_list {
                    counters.clear();
                }
                counters.resize(depth + 1, 0);
                let marker = if *ordered {
                    counters[depth] += 1;
                    format!("{}.", counters[depth])
                } else {
                    "-".to_owned()
                };
                (format!("{}{marker} {body}", "  ".repeat(depth)), true)
            }
            Node::Table(rows) => match table_markdown(rows) {
                Some(table) => (table, false),
                None => continue,
            },
        };
        if !out.is_empty() {
            out.push_str(if is_list && prev_was_list {
                "\n"
            } else {
                "\n\n"
            });
        }
        out.push_str(&text);
        prev_was_list = is_list;
    }
    out
}

/// Escape text for HTML element content and attribute values.
pub(crate) fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

fn inlines_html(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for run in merge_inlines(inlines) {
        let mut body = escape_html(&run.text).replace('\n', "<br>");
        if run.italic {
            body = format!("<em>{body}</em>");
        }
        if run.bold {
            body = format!("<strong>{body}</strong>");
        }
        if let Some(url) = &run.link {
            body = format!("<a href=\"{}\">{body}</a>", escape_html(url));
        }
        out.push_str(&body);
    }
    out
}

/// Render nodes to a standalone HTML document.
pub(crate) fn render_html(nodes: &[Node], title: Option<&str>) -> String {
    let mut out = String::from("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    if let Some(title) = title.filter(|t| !t.trim().is_empty()) {
        let _ = writeln!(out, "<title>{}</title>", escape_html(title.trim()));
    }
    out.push_str("</head>\n<body>\n");
    // Open list stack: `true` for ordered.
    let mut lists: Vec<bool> = Vec::new();
    let close_lists = |out: &mut String, lists: &mut Vec<bool>, keep: usize| {
        while lists.len() > keep {
            let ordered = lists.pop().unwrap_or(false);
            out.push_str(if ordered {
                "</li>\n</ol>\n"
            } else {
                "</li>\n</ul>\n"
            });
        }
    };
    for node in nodes {
        match node {
            Node::ListItem {
                ordered,
                depth,
                inlines,
            } => {
                if inlines_blank(inlines) {
                    continue;
                }
                let want = usize::from(*depth).min(8) + 1;
                close_lists(&mut out, &mut lists, want);
                if lists.len() == want {
                    out.push_str("</li>\n");
                }
                while lists.len() < want {
                    out.push_str(if *ordered { "<ol>\n" } else { "<ul>\n" });
                    lists.push(*ordered);
                    if lists.len() < want {
                        out.push_str("<li>");
                    }
                }
                let _ = write!(out, "<li>{}", inlines_html(inlines));
            }
            other => {
                close_lists(&mut out, &mut lists, 0);
                match other {
                    Node::Heading { level, inlines } => {
                        if inlines_blank(inlines) {
                            continue;
                        }
                        let level = (*level).clamp(1, 6);
                        let _ = writeln!(out, "<h{level}>{}</h{level}>", inlines_html(inlines));
                    }
                    Node::Paragraph(inlines) => {
                        if inlines_blank(inlines) {
                            continue;
                        }
                        let _ = writeln!(out, "<p>{}</p>", inlines_html(inlines));
                    }
                    Node::Table(rows) => {
                        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
                        if width == 0 {
                            continue;
                        }
                        out.push_str("<table>\n");
                        for (i, row) in rows.iter().enumerate() {
                            let tag = if i == 0 { "th" } else { "td" };
                            out.push_str("<tr>");
                            for col in 0..width {
                                let cell = row.get(col).map(String::as_str).unwrap_or_default();
                                let _ = write!(
                                    out,
                                    "<{tag}>{}</{tag}>",
                                    escape_html(cell.trim()).replace('\n', "<br>")
                                );
                            }
                            out.push_str("</tr>\n");
                        }
                        out.push_str("</table>\n");
                    }
                    Node::ListItem { .. } => {}
                }
            }
        }
    }
    close_lists(&mut out, &mut lists, 0);
    out.push_str("</body>\n</html>\n");
    out
}

/// Decode text that carries no reliable charset label: honour a BOM, accept valid UTF-8, and
/// otherwise read it as Windows-1252.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding
            .decode_without_bom_handling(&bytes[bom_len..])
            .0
            .into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, bold: bool, italic: bool) -> Inline {
        Inline {
            text: text.into(),
            bold,
            italic,
            link: None,
        }
    }

    #[test]
    fn inline_markdown_keeps_whitespace_outside_emphasis() {
        let inlines = vec![
            run("Plain ", false, false),
            run("bold ", true, false),
            run("bold too", true, false),
            run(" and ", false, false),
            run("both", true, true),
            Inline {
                text: "a link".into(),
                link: Some("https://example.test/a b".into()),
                ..Inline::default()
            },
        ];
        assert_eq!(
            inlines_markdown(&inlines),
            "Plain **bold bold too** and ***both***[a link](https://example.test/a%20b)"
        );
    }

    #[test]
    fn escapes_inline_and_block_markers() {
        assert_eq!(
            escape_md("a*b_c[d]<e>`f`\\"),
            "a\\*b\\_c\\[d\\]\\<e>\\`f\\`\\\\"
        );
        assert_eq!(
            inlines_markdown(&[Inline::plain("# not a heading")]),
            "\\# not a heading"
        );
        assert_eq!(
            inlines_markdown(&[Inline::plain("1. not a list")]),
            "1\\. not a list"
        );
        assert_eq!(inlines_markdown(&[Inline::plain("- dash")]), "\\- dash");
        assert_eq!(
            inlines_markdown(&[Inline::plain("-5 degrees")]),
            "-5 degrees"
        );
        assert_eq!(
            inlines_markdown(&[Inline::plain("line one\nline two")]),
            "line one  \nline two"
        );
    }

    #[test]
    fn renders_blocks_lists_and_tables() {
        let nodes = vec![
            Node::heading(1, "Title"),
            Node::paragraph("Intro  text."),
            Node::ListItem {
                ordered: false,
                depth: 0,
                inlines: vec![Inline::plain("one")],
            },
            Node::ListItem {
                ordered: false,
                depth: 1,
                inlines: vec![Inline::plain("nested")],
            },
            Node::ListItem {
                ordered: true,
                depth: 0,
                inlines: vec![Inline::plain("first")],
            },
            Node::ListItem {
                ordered: true,
                depth: 0,
                inlines: vec![Inline::plain("second")],
            },
            Node::Table(vec![
                vec!["Name".into(), "Qty".into()],
                vec!["a|b".into(), "1\n2".into()],
                vec!["short".into()],
            ]),
            Node::paragraph(""),
        ];
        let md = render_markdown(&nodes);
        assert_eq!(
            md,
            "# Title\n\nIntro text.\n\n- one\n  - nested\n\n1. first\n2. second\n\n\
             | Name | Qty |\n| --- | --- |\n| a\\|b | 1<br>2 |\n| short |  |"
        );
        let html = render_html(&nodes, Some("T & Co"));
        assert!(html.contains("<title>T &amp; Co</title>"));
        assert!(html.contains("<h1>Title</h1>"));
        assert!(html.contains("<ul>\n<li>one<ul>\n<li>nested</li>\n</ul>\n</li>\n<li>first</li>\n<li>second</li>\n</ul>\n"));
        assert!(html.contains("<tr><th>Name</th><th>Qty</th></tr>"));
        assert!(html.contains("<td>1<br>2</td>"));
        assert!(html.ends_with("</body>\n</html>\n"));
    }

    #[test]
    fn decodes_bom_utf8_and_legacy_text() {
        assert_eq!(decode_text(b"\xEF\xBB\xBFhi"), "hi");
        assert_eq!(decode_text("héllo".as_bytes()), "héllo");
        assert_eq!(decode_text(b"caf\xE9"), "café");
        assert_eq!(decode_text(b"\xFF\xFEh\0i\0"), "hi");
    }
}
