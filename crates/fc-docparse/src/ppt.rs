//! PPT (PowerPoint 97-2003 binary) → block model, one section per slide.
//!
//! Implemented from the published [MS-PPT] record structure. The `PowerPoint Document` stream
//! is a tree of records (8-byte header: version/instance, type, length). Placeholder text
//! (titles, bodies) lives in the document's `SlideListWithText` container, grouped per slide by
//! `SlidePersistAtom`; text boxes drawn on a slide live in that slide's own container. Both
//! are read; master slides and notes pages are skipped.

use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, render_html, render_markdown};
use crate::ole::{Cfb, summary_information, u16_at, u32_at, utf16le};
use crate::options::ParseOptions;

const FORMAT: &str = "ppt";

const RT_SLIDE: u16 = 0x03EE;
const RT_NOTES: u16 = 0x03F0;
const RT_SLIDE_PERSIST_ATOM: u16 = 0x03F3;
const RT_MAIN_MASTER: u16 = 0x03F8;
const RT_TEXT_HEADER_ATOM: u16 = 0x0F9F;
const RT_TEXT_CHARS_ATOM: u16 = 0x0FA0;
const RT_TEXT_BYTES_ATOM: u16 = 0x0FA8;
const RT_SLIDE_LIST_WITH_TEXT: u16 = 0x0FF0;

/// A text run with the placeholder kind its `TextHeaderAtom` declared.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Text {
    kind: u32,
    text: String,
}

#[derive(Default)]
struct Collected {
    /// Per slide, from `SlideListWithText` (instance 0).
    outline: Vec<Vec<Text>>,
    /// Per slide container, in stream order.
    drawn: Vec<Vec<Text>>,
}

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let cfb = Cfb::open(bytes, FORMAT)?;
    if cfb.has_stream("EncryptedSummary") {
        return Err(ParseError::Encrypted { format: FORMAT });
    }
    let stream = cfb.read_stream("PowerPoint Document")?;
    let mut collected = Collected::default();
    walk(&stream, opts, &mut collected)?;

    let slide_count = collected.outline.len().max(collected.drawn.len());
    let mut nodes = Vec::new();
    for index in 0..slide_count {
        let outline = collected
            .outline
            .get(index)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let drawn = collected
            .drawn
            .get(index)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let is_title = |t: &&Text| matches!(t.kind, 0 | 6);
        let title = outline
            .iter()
            .chain(drawn)
            .find(is_title)
            .map(|t| t.text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Slide {}", index + 1));
        nodes.push(Node::heading(2, title));
        let mut title_used = false;
        let mut seen: Vec<&str> = Vec::new();
        for text in outline.iter().chain(drawn) {
            if is_title(&text) && !title_used {
                title_used = true;
                continue;
            }
            // Notes text never belongs to the slide body; a placeholder's text can appear
            // both in the outline and in the slide container.
            if text.kind == 2 || seen.contains(&text.text.as_str()) {
                continue;
            }
            seen.push(&text.text);
            // Body placeholders are bulleted outlines; anything else is free text.
            let bulleted = matches!(text.kind, 1 | 5 | 7 | 8);
            for line in text.text.split('\r') {
                let line = line.replace('\u{b}', "\n");
                if line.trim().is_empty() {
                    continue;
                }
                let inlines = vec![Inline::plain(line.trim())];
                nodes.push(if bulleted {
                    Node::ListItem {
                        ordered: false,
                        depth: 0,
                        inlines,
                    }
                } else {
                    Node::Paragraph(inlines)
                });
            }
        }
    }
    let mut metadata = summary_information(bytes);
    if metadata.title.is_none() {
        metadata.title = nodes.iter().find_map(|n| match n {
            Node::Heading { inlines, .. } => Some(crate::ir::inlines_text(inlines)),
            _ => None,
        });
    }
    let mut doc = ParsedDocument::new(DocFormat::Ppt, render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

/// Which collection the text atoms under the current container go to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    None,
    Outline,
    Slide,
    Skip,
}

/// Iterative record walk. `ends` holds the end offset and scope of each open container.
fn walk(stream: &[u8], opts: &ParseOptions, out: &mut Collected) -> Result<(), ParseError> {
    let mut ends: Vec<(usize, Scope)> = Vec::new();
    let mut pending_kind: u32 = 4;
    let mut pos = 0usize;
    let mut records = 0u64;
    while pos + 8 <= stream.len() {
        records += 1;
        if records.is_multiple_of(4096) {
            opts.cancel.check()?;
        }
        while ends.last().is_some_and(|(end, _)| pos >= *end) {
            ends.pop();
        }
        let (Some(ver_inst), Some(kind), Some(len)) = (
            u16_at(stream, pos),
            u16_at(stream, pos + 2),
            u32_at(stream, pos + 4),
        ) else {
            break;
        };
        let body = pos + 8;
        let Some(end) = body
            .checked_add(len as usize)
            .filter(|e| *e <= stream.len())
        else {
            // A length that runs past the stream: stop at what was read so far.
            break;
        };
        let scope = ends.last().map_or(Scope::None, |(_, s)| *s);
        let is_container = ver_inst & 0x000F == 0x000F;
        if is_container {
            if ends.len() as u64 >= opts.limits.max_nesting {
                return Err(ParseError::LimitExceeded {
                    what: "record nesting depth",
                    limit: opts.limits.max_nesting,
                });
            }
            let inner = match kind {
                RT_SLIDE_LIST_WITH_TEXT if ver_inst >> 4 == 0 => Scope::Outline,
                RT_SLIDE_LIST_WITH_TEXT | RT_NOTES | RT_MAIN_MASTER => Scope::Skip,
                RT_SLIDE if scope != Scope::Skip => {
                    out.drawn.push(Vec::new());
                    Scope::Slide
                }
                _ => scope,
            };
            ends.push((end, inner));
            pos = body;
            continue;
        }
        let data = &stream[body..end];
        match (scope, kind) {
            (Scope::Outline, RT_SLIDE_PERSIST_ATOM) => out.outline.push(Vec::new()),
            (Scope::Outline | Scope::Slide, RT_TEXT_HEADER_ATOM) => {
                pending_kind = u32_at(data, 0).unwrap_or(4);
            }
            (Scope::Outline | Scope::Slide, RT_TEXT_CHARS_ATOM | RT_TEXT_BYTES_ATOM) => {
                let text = if kind == RT_TEXT_CHARS_ATOM {
                    utf16le(data)
                } else {
                    // TextBytesAtom: the low bytes of UTF-16 code units (Latin-1).
                    data.iter().map(|b| char::from(*b)).collect()
                };
                let target = match scope {
                    Scope::Outline => out.outline.last_mut(),
                    _ => out.drawn.last_mut(),
                };
                if let Some(target) = target
                    && !text.trim().is_empty()
                {
                    target.push(Text {
                        kind: pending_kind,
                        text,
                    });
                }
                pending_kind = 4;
            }
            _ => {}
        }
        pos = end;
    }
    Ok(())
}
