//! EPUB: the spine's XHTML documents, concatenated in reading order.
//!
//! The package document named by `META-INF/container.xml` gives the metadata, the manifest and
//! the spine. Each spine item's `<body>` becomes one `<section>` of a single HTML document,
//! which goes through the same HTML → Markdown conversion as a scraped page.

use std::collections::HashMap;

use crate::archive::{Archive, resolve_path};
use crate::document::{DocMetadata, ParsedDocument};
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::escape_html;
use crate::options::ParseOptions;
use crate::xml::{Xml, decode_xml, parse_xml, subtree_text};

const FORMAT: &str = "epub";

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let depth = opts.limits.max_nesting;
    let mut archive = Archive::open(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    if archive.read("META-INF/encryption.xml")?.is_some_and(|xml| {
        // Font obfuscation also lives here; only real content encryption blocks parsing.
        let text = String::from_utf8_lossy(&xml);
        text.contains("EncryptedData") && !text.contains("idpf.org/2008/embedding")
    }) {
        return Err(ParseError::Encrypted { format: FORMAT });
    }
    let container = parse_xml(
        &archive.read_required("META-INF/container.xml")?,
        FORMAT,
        depth,
    )?;
    let opf_path = container
        .iter()
        .find_map(|e| match e {
            Xml::Start(el) if el.name() == "rootfile" => el.attr("full-path").map(str::to_owned),
            _ => None,
        })
        .ok_or_else(|| ParseError::malformed(FORMAT, "container.xml names no package document"))?;
    let opf = parse_xml(&archive.read_required(&opf_path)?, FORMAT, depth)?;

    let mut metadata = DocMetadata::default();
    let mut subjects: Vec<String> = Vec::new();
    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    let mut spine: Vec<String> = Vec::new();
    for (i, event) in opf.iter().enumerate() {
        let Xml::Start(el) = event else { continue };
        let value = || {
            let text = subtree_text(&opf, i);
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some(text)
        };
        match el.name() {
            "title" if metadata.title.is_none() => metadata.title = value(),
            "creator" if metadata.author.is_none() => metadata.author = value(),
            "description" => metadata.description = value(),
            "language" if metadata.language.is_none() => metadata.language = value(),
            "date" if metadata.created.is_none() => metadata.created = value(),
            "subject" => subjects.extend(value()),
            "item" => {
                if let (Some(id), Some(href)) = (el.attr("id"), el.attr("href")) {
                    manifest.insert(
                        id.to_owned(),
                        (
                            resolve_path(&opf_path, href),
                            el.attr("media-type").unwrap_or_default().to_owned(),
                        ),
                    );
                }
            }
            "itemref" => spine.extend(el.attr("idref").map(str::to_owned)),
            _ => {}
        }
    }
    if !subjects.is_empty() {
        metadata.keywords = Some(subjects.join(", "));
    }
    if spine.is_empty() {
        return Err(ParseError::malformed(
            FORMAT,
            "the package document has an empty spine",
        ));
    }

    let mut html = String::from("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    if let Some(title) = &metadata.title {
        html.push_str(&format!("<title>{}</title>\n", escape_html(title)));
    }
    html.push_str("</head>\n<body>\n");
    let mut missing = 0usize;
    for idref in &spine {
        opts.cancel.check()?;
        let Some((path, media_type)) = manifest.get(idref) else {
            missing += 1;
            continue;
        };
        if !(media_type.is_empty() || media_type.contains("html") || media_type.contains("xml")) {
            continue;
        }
        let Some(part) = archive.read(path)? else {
            missing += 1;
            continue;
        };
        html.push_str("<section>\n");
        html.push_str(body_inner(&decode_xml(&part)));
        html.push_str("\n</section>\n");
    }
    html.push_str("</body>\n</html>\n");

    let mut doc = ParsedDocument::new(DocFormat::Epub, fc_extract::to_markdown(&html));
    doc.html = Some(html);
    doc.metadata = metadata;
    if missing > 0 {
        doc.warnings.push(format!(
            "{missing} spine item(s) of the EPUB were missing from the archive and skipped"
        ));
    }
    Ok(doc)
}

/// The markup between `<body ...>` and `</body>`, or the whole document when it has no body
/// element.
fn body_inner(document: &str) -> &str {
    let lower = document.to_ascii_lowercase();
    let Some(open) = lower.find("<body") else {
        return document;
    };
    let Some(open_end) = lower[open..].find('>').map(|i| open + i + 1) else {
        return document;
    };
    let close = lower
        .rfind("</body")
        .filter(|c| *c >= open_end)
        .unwrap_or(document.len());
    &document[open_end..close]
}

#[cfg(test)]
mod tests {
    use super::body_inner;

    #[test]
    fn body_extraction_is_case_insensitive_and_total() {
        assert_eq!(
            body_inner("<html><BODY class='x'><p>a</p></BODY></html>"),
            "<p>a</p>"
        );
        assert_eq!(body_inner("<p>no body</p>"), "<p>no body</p>");
        assert_eq!(body_inner("<body><p>unclosed"), "<p>unclosed");
    }
}
