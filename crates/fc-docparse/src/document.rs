//! The parse result and its projection onto the wire-facing domain types.

use fc_core::scrape::Document;
use serde_json::{Value, json};

use crate::format::DocFormat;

/// Document properties read from the file itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocMetadata {
    /// Document title.
    pub title: Option<String>,
    /// Author / creator.
    pub author: Option<String>,
    /// Subject or description.
    pub description: Option<String>,
    /// Keywords, comma-separated.
    pub keywords: Option<String>,
    /// BCP 47 language tag when the file declares one.
    pub language: Option<String>,
    /// Creation timestamp as written in the file (ISO 8601 where the format allows).
    pub created: Option<String>,
    /// Last-modified timestamp as written in the file.
    pub modified: Option<String>,
    /// Pages actually parsed (PDF only): the wire `numPages`.
    pub num_pages: Option<u32>,
    /// The document's true page count (PDF only): the wire `totalPages`. Greater than
    /// `num_pages` when `maxPages` or the page budget truncated the parse.
    pub total_pages: Option<u32>,
}

/// Physical per-page Markdown (`pages` on the wire), 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageMarkdown {
    /// 1-based physical page number.
    pub page_number: u32,
    /// Markdown of that page alone.
    pub markdown: String,
}

/// Layout block types, as the pinned spec names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockType {
    /// The document title.
    Title,
    /// A section heading.
    SectionHeader,
    /// Body text (paragraphs and list items).
    Text,
    /// A table.
    Table,
    /// A displayed formula.
    Formula,
    /// An image or drawing.
    Figure,
    /// A figure or table caption.
    Caption,
    /// A page number.
    PageNumber,
    /// A running header.
    PageHeader,
    /// A running footer.
    PageFooter,
}

impl BlockType {
    /// Wire value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            BlockType::Title => "title",
            BlockType::SectionHeader => "section_header",
            BlockType::Text => "text",
            BlockType::Table => "table",
            BlockType::Formula => "formula",
            BlockType::Figure => "figure",
            BlockType::Caption => "caption",
            BlockType::PageNumber => "page_number",
            BlockType::PageHeader => "page_header",
            BlockType::PageFooter => "page_footer",
        }
    }
}

/// One typed layout block of a PDF page.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// `p<page>.b<index in reading order>`, stable within one result.
    pub id: String,
    /// Block type.
    pub block_type: BlockType,
    /// Finer-grained label (`doc_title`, `paragraph`, `list_item`, ...). ferrocrawl has no
    /// layout model, so this is the heuristic's own label.
    pub label: &'static str,
    /// `[x0, y0, x1, y1]`, normalized 0-1 from the page's top-left corner.
    pub bbox: Option<[f64; 4]>,
    /// The Markdown fragment this block contributed. For blocks kept out of the document
    /// Markdown (page furniture, figures) this is their text, or empty.
    pub content: String,
    /// `[start, end)` offsets into the document Markdown, counted in Unicode scalar values.
    /// `None` for blocks that are not part of the Markdown.
    pub markdown_span: Option<[usize; 2]>,
    /// Position in the page's reading order, from 0.
    pub reading_order: usize,
    /// Pipeline path: `native_text` for embedded text, `full_page` for whole-page OCR.
    pub source: &'static str,
    /// OCR confidence (0-1) when the engine reports one. There is never a layout score: no
    /// layout model runs.
    pub ocr_confidence: Option<f64>,
}

/// Page-level rollup of a page's blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageStatus {
    /// Parsed completely.
    Ok,
    /// Some content could not be recovered.
    Partial,
    /// Nothing could be recovered (for example an image-only page with no OCR engine).
    Failed,
}

impl PageStatus {
    /// Wire value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PageStatus::Ok => "ok",
            PageStatus::Partial => "partial",
            PageStatus::Failed => "failed",
        }
    }
}

/// The blocks of one PDF page (`blocks[]` on the wire).
#[derive(Debug, Clone, PartialEq)]
pub struct PageBlocks {
    /// 1-based physical page number.
    pub page_number: u32,
    /// Page width in pixels at the crate's render scale (the anchor for denormalizing
    /// `bbox`). `None` when the page has no usable dimensions.
    pub width: Option<f64>,
    /// Page height in pixels at the render scale.
    pub height: Option<f64>,
    /// Rollup.
    pub status: PageStatus,
    /// Blocks in reading order.
    pub items: Vec<Block>,
}

/// A parsed document.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDocument {
    /// The detected format.
    pub format: DocFormat,
    /// The whole document as Markdown.
    pub markdown: String,
    /// An HTML rendering of the document. For HTML and EPUB input this is the source markup
    /// (decoded, EPUB chapters concatenated), which callers pass through their usual HTML
    /// pipeline (`onlyMainContent`, `includeTags`, links, images). For the other formats it is
    /// generated from the same structure as the Markdown. `None` for plain text and Markdown
    /// input.
    pub html: Option<String>,
    /// Properties read from the file.
    pub metadata: DocMetadata,
    /// Per-page Markdown; `Some` only for a PDF parsed with `pages: true`.
    pub pages: Option<Vec<PageMarkdown>>,
    /// Per-page layout blocks; `Some` only for a PDF parsed with `blocks: true`.
    pub blocks: Option<Vec<PageBlocks>>,
    /// Human-readable notes about content that was skipped or degraded.
    pub warnings: Vec<String>,
}

impl ParsedDocument {
    pub(crate) fn new(format: DocFormat, markdown: String) -> Self {
        Self {
            format,
            markdown,
            html: None,
            metadata: DocMetadata::default(),
            pages: None,
            blocks: None,
            warnings: Vec::new(),
        }
    }

    /// The wire `blocks` array, shaped as the pinned spec's `ScrapeResponse.data.blocks`.
    #[must_use]
    pub fn blocks_json(&self) -> Option<Value> {
        let pages = self.blocks.as_ref()?;
        Some(Value::Array(
            pages
                .iter()
                .map(|page| {
                    let items: Vec<Value> = page
                        .items
                        .iter()
                        .map(|b| {
                            json!({
                                "id": b.id,
                                "type": b.block_type.as_str(),
                                "label": b.label,
                                "bbox": b.bbox.map(|bb| bb.map(round4)),
                                "content": b.content,
                                "markdownSpan": b.markdown_span,
                                "readingOrder": b.reading_order,
                                "source": b.source,
                                "confidence": {
                                    "layout": Value::Null,
                                    "ocr": b.ocr_confidence.map(round4),
                                },
                            })
                        })
                        .collect();
                    json!({
                        "pageNumber": page.page_number,
                        "width": page.width,
                        "height": page.height,
                        "status": page.status.as_str(),
                        "items": items,
                    })
                })
                .collect(),
        ))
    }

    /// Copy the parse result into a domain [`Document`]: `markdown`, `pages`, `blocks`,
    /// warnings and the metadata this crate knows (`title`, `description`, `language`,
    /// `keywords`, `numPages`, `contentType`, and `totalPages` / `author` in `extra`). Fields
    /// already set on `doc` are overwritten only where the file provides a value. `html` is
    /// left to the caller, which decides whether the request asked for it.
    pub fn apply_to(&self, doc: &mut Document) {
        doc.markdown = Some(self.markdown.clone());
        doc.pages = self.pages.as_ref().map(|pages| {
            pages
                .iter()
                .map(|p| (p.page_number, p.markdown.clone()))
                .collect()
        });
        doc.blocks = self.blocks_json();
        doc.warnings.extend(self.warnings.iter().cloned());
        let meta = &mut doc.metadata;
        let set = |slot: &mut Option<String>, value: &Option<String>| {
            if let Some(v) = value.as_ref().filter(|v| !v.trim().is_empty()) {
                *slot = Some(v.clone());
            }
        };
        set(&mut meta.title, &self.metadata.title);
        set(&mut meta.description, &self.metadata.description);
        set(&mut meta.language, &self.metadata.language);
        set(&mut meta.keywords, &self.metadata.keywords);
        if meta.content_type.is_none() {
            meta.content_type = Some(self.format.mime_type().to_owned());
        }
        if let Some(n) = self.metadata.num_pages {
            meta.num_pages = Some(n);
        }
        if let Some(n) = self.metadata.total_pages {
            meta.extra.insert("totalPages".into(), json!(n));
        }
        if let Some(author) = self
            .metadata
            .author
            .as_ref()
            .filter(|a| !a.trim().is_empty())
        {
            meta.extra.insert("author".into(), json!(author));
        }
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}
