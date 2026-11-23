//! Pieces shared by the OOXML readers (DOCX, PPTX): relationships and core properties.

use std::collections::HashMap;

use crate::archive::{Archive, resolve_path};
use crate::document::DocMetadata;
use crate::error::ParseError;
use crate::xml::{Xml, parse_xml, subtree_text};

/// One relationship of a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Relationship {
    /// The `Target` as written (a URL for external relationships).
    pub target: String,
    /// Archive path of an internal target.
    pub path: String,
    /// `TargetMode="External"`.
    pub external: bool,
    /// Relationship type URI.
    pub kind: String,
}

/// Relationships of `part` (`word/document.xml` → `word/_rels/document.xml.rels`), by id.
pub(crate) fn relationships(
    archive: &mut Archive<'_>,
    part: &str,
    format: &'static str,
    max_depth: u64,
) -> Result<HashMap<String, Relationship>, ParseError> {
    let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
    let rels_path = if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    };
    let mut out = HashMap::new();
    let Some(bytes) = archive.read(&rels_path)? else {
        return Ok(out);
    };
    for event in parse_xml(&bytes, format, max_depth)? {
        if let Xml::Start(el) = event
            && el.name() == "Relationship"
            && let (Some(id), Some(target)) = (el.attr("Id"), el.attr("Target"))
        {
            let external = el
                .attr("TargetMode")
                .is_some_and(|m| m.eq_ignore_ascii_case("external"));
            out.insert(
                id.to_owned(),
                Relationship {
                    target: target.to_owned(),
                    path: if external {
                        String::new()
                    } else {
                        resolve_path(part, target)
                    },
                    external,
                    kind: el.attr("Type").unwrap_or_default().to_owned(),
                },
            );
        }
    }
    Ok(out)
}

/// Dublin Core properties from `docProps/core.xml`, when present.
pub(crate) fn core_properties(
    archive: &mut Archive<'_>,
    format: &'static str,
    max_depth: u64,
) -> Result<DocMetadata, ParseError> {
    let mut meta = DocMetadata::default();
    let Some(bytes) = archive.read("docProps/core.xml")? else {
        return Ok(meta);
    };
    // Core properties are optional decoration: a broken part must not fail the document.
    let Ok(events) = parse_xml(&bytes, format, max_depth) else {
        return Ok(meta);
    };
    for (i, event) in events.iter().enumerate() {
        let Xml::Start(el) = event else { continue };
        let value = || {
            let text = subtree_text(&events, i);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        match el.name() {
            "title" => meta.title = value(),
            "creator" => meta.author = value(),
            "subject" | "description" if meta.description.is_none() => meta.description = value(),
            "keywords" => meta.keywords = value(),
            "language" => meta.language = value(),
            "created" => meta.created = value(),
            "modified" => meta.modified = value(),
            _ => {}
        }
    }
    Ok(meta)
}

/// OOXML booleans: an element like `<w:b/>` is on unless `val` says otherwise.
pub(crate) fn on_off(val: Option<&str>) -> bool {
    !matches!(val, Some("0" | "false" | "off" | "none"))
}
