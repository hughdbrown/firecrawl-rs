//! Formats that are already text: HTML, Markdown and plain text.

use crate::document::ParsedDocument;
use crate::format::DocFormat;
use crate::ir::{decode_text, escape_html};
use crate::options::SourceHint;

/// HTML: decode with the charset rules of the scrape pipeline and convert the whole document.
/// Main-content selection and tag filtering are the caller's HTML pipeline, run on `html`.
pub(crate) fn parse_html(bytes: &[u8], hint: SourceHint<'_>) -> ParsedDocument {
    let html = fc_extract::decode_html(bytes, hint.content_type);
    let mut doc = ParsedDocument::new(DocFormat::Html, fc_extract::to_markdown(&html));
    doc.metadata.title = html_title(&html);
    doc.html = Some(html);
    doc
}

fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = html[start..end]
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

/// Markdown is returned as written (line endings normalized).
pub(crate) fn parse_markdown(bytes: &[u8]) -> ParsedDocument {
    let text = normalize_newlines(&decode_text(bytes));
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let mut doc = ParsedDocument::new(DocFormat::Markdown, text.trim().to_owned());
    doc.metadata.title = title;
    doc
}

/// Plain text is returned as written; the HTML rendering wraps it in `<pre>`.
pub(crate) fn parse_text(bytes: &[u8]) -> ParsedDocument {
    let text = normalize_newlines(&decode_text(bytes));
    let text = text.trim_matches('\n').to_owned();
    let mut doc = ParsedDocument::new(DocFormat::Text, text.clone());
    doc.html = Some(format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n</head>\n<body>\n<pre>{}</pre>\n</body>\n</html>\n",
        escape_html(&text)
    ));
    doc
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_keeps_source_and_reads_title() {
        let doc = parse_html(
            b"<html><head><title> A &amp; B </title></head><body><h1>Hi</h1><p>x</p></body></html>",
            SourceHint::default(),
        );
        assert_eq!(doc.metadata.title.as_deref(), Some("A & B"));
        assert_eq!(doc.markdown, "# Hi\n\nx");
        assert!(doc.html.unwrap().contains("<h1>Hi</h1>"));
    }

    #[test]
    fn text_and_markdown_pass_through() {
        let md = parse_markdown(b"\xEF\xBB\xBF# Title\r\n\r\n*kept*\r\n");
        assert_eq!(md.markdown, "# Title\n\n*kept*");
        assert_eq!(md.metadata.title.as_deref(), Some("Title"));
        assert!(md.html.is_none());
        let txt = parse_text(b"a < b\r\nline 2\n");
        assert_eq!(txt.markdown, "a < b\nline 2");
        assert!(txt.html.unwrap().contains("<pre>a &lt; b\nline 2</pre>"));
    }
}
