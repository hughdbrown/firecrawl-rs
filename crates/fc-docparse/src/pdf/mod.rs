//! PDF → Markdown, per-page Markdown and typed layout blocks.
//!
//! `hayro` (pure Rust) interprets each page. A recording device captures every glyph with its
//! Unicode text, position and size, and every image rectangle; [`layout`] turns those into
//! blocks. Pages without usable embedded text are rendered with the same interpreter and
//! handed to the OCR engine, per the `mode` of the wire `parsers` entry:
//!
//! - `fast`: embedded text only; a document with none is an error, never an empty success;
//! - `auto`: embedded text, OCR for pages that have none;
//! - `ocr`: OCR on every page.

mod device;
pub(crate) mod layout;

use fc_core::scrape::{PdfMode, PdfParser};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::metadata::Metadata as PdfInfo;
use hayro::hayro_syntax::{LoadPdfError, Pdf};

use crate::document::{
    Block, BlockType, DocMetadata, PageBlocks, PageMarkdown, PageStatus, ParsedDocument,
};
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, escape_md, escape_md_line_start, render_html, table_markdown};
use crate::ocr::{OcrEngine, OcrImage};
use crate::options::ParseOptions;
use layout::{Content, Line, RawBlock, Seg};

const FORMAT: &str = "pdf";

/// Pixels per PDF unit when a page is rendered for OCR, and the scale of the `width` /
/// `height` reported with a page's blocks (2.0 = 144 DPI).
pub const RENDER_SCALE: f32 = 2.0;

/// The separator between pages when `pageMarkers` is on, as the pinned spec words it.
fn page_marker(page_number: u32) -> String {
    format!("\n\n---\n\n<!-- page {page_number} -->\n\n")
}

struct PageData {
    number: u32,
    width: f32,
    height: f32,
    lines: Vec<Line>,
    figures: Vec<[f32; 4]>,
    /// The page's lines came from OCR.
    ocr: bool,
    status: PageStatus,
}

pub(crate) fn parse(
    bytes: &[u8],
    parser: &PdfParser,
    opts: &ParseOptions,
    ocr: Option<&dyn OcrEngine>,
) -> Result<ParsedDocument, ParseError> {
    let pdf = Pdf::new(bytes.to_vec()).map_err(|e| match e {
        LoadPdfError::Decryption(_) => ParseError::Encrypted { format: FORMAT },
        LoadPdfError::Invalid => {
            ParseError::malformed(FORMAT, "the file structure could not be read")
        }
    })?;
    let total = pdf.pages().len();
    if total == 0 {
        return Err(ParseError::malformed(FORMAT, "the document has no pages"));
    }
    let total_pages = u32::try_from(total).unwrap_or(u32::MAX);
    let budget = opts.limits.max_pdf_pages.max(1);
    let wanted = parser.max_pages.unwrap_or(u32::MAX).max(1);
    let page_limit = total_pages.min(budget).min(wanted);
    let mut warnings: Vec<String> = Vec::new();
    if page_limit < total_pages && page_limit == budget && budget < wanted {
        warnings.push(format!(
            "the PDF has {total_pages} pages; only the first {budget} were parsed (page budget)"
        ));
    }
    if parser.mode == PdfMode::Ocr && ocr.is_none() {
        return Err(ParseError::OcrUnavailable(
            "`mode: \"ocr\"` was requested and no OCR engine is configured".into(),
        ));
    }

    let settings = InterpreterSettings::default();
    let text_cache = hayro::hayro_interpret::InterpreterCache::new();
    let render_cache = hayro::RenderCache::new();
    let mut pages: Vec<PageData> = Vec::with_capacity(page_limit as usize);
    let mut needs_ocr_without_engine = 0u32;
    for (index, page) in pdf.pages().iter().take(page_limit as usize).enumerate() {
        opts.cancel.check()?;
        let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let (width, height) = page.render_dimensions();
        let extracted = device::extract(page, &text_cache, &settings);
        let mut data = PageData {
            number,
            width,
            height,
            lines: Vec::new(),
            figures: extracted.images,
            ocr: false,
            status: PageStatus::Ok,
        };
        let text_chars: usize = extracted
            .glyphs
            .iter()
            .filter(|g| !g.text.trim().is_empty())
            .count();
        // A page "needs OCR" when it draws something but carries no readable text: only
        // images, or glyphs whose fonts give no Unicode mapping.
        let unreadable = text_chars == 0 || extracted.unmapped > text_chars.saturating_mul(2);
        let has_content = !data.figures.is_empty() || extracted.unmapped > 0;
        let want_ocr = match parser.mode {
            PdfMode::Fast => false,
            PdfMode::Auto => unreadable && has_content,
            PdfMode::Ocr => true,
        };
        if want_ocr {
            match ocr {
                Some(engine) => {
                    data.lines = ocr_page(page, engine, &render_cache, &settings, opts)?;
                    data.ocr = true;
                    // The whole page was read as one image; its embedded images are not
                    // separate figures.
                    data.figures.clear();
                }
                None => {
                    needs_ocr_without_engine += 1;
                    data.status = PageStatus::Failed;
                }
            }
        } else {
            data.lines = layout::lines_from_glyphs(extracted.glyphs);
            if unreadable && has_content {
                // `fast` mode on an image-only page.
                data.status = PageStatus::Failed;
            } else if extracted.unmapped > 0 {
                data.status = PageStatus::Partial;
            }
        }
        pages.push(data);
    }

    let any_text = pages.iter().any(|p| !p.lines.is_empty());
    if !any_text {
        if parser.mode == PdfMode::Fast && pages.iter().any(|p| p.status == PageStatus::Failed) {
            return Err(ParseError::NoText(
                "the PDF has no embedded text; `mode: \"fast\"` does not run OCR (use `auto` or `ocr`)"
                    .into(),
            ));
        }
        if needs_ocr_without_engine > 0 {
            return Err(ParseError::OcrUnavailable(format!(
                "the PDF has no embedded text ({needs_ocr_without_engine} image-only page(s)) and no OCR engine is configured"
            )));
        }
    }
    if needs_ocr_without_engine > 0 {
        warnings.push(format!(
            "{needs_ocr_without_engine} image-only page(s) were skipped because no OCR engine is configured"
        ));
    }
    let failed_fast = pages
        .iter()
        .filter(|p| p.status == PageStatus::Failed && parser.mode == PdfMode::Fast)
        .count();
    if failed_fast > 0 {
        warnings.push(format!(
            "{failed_fast} page(s) have no embedded text and were left empty (`mode: \"fast\"`)"
        ));
    }

    let mut doc = assemble(pages, parser);
    doc.metadata = DocMetadata {
        num_pages: Some(page_limit),
        total_pages: Some(total_pages),
        ..info_metadata(pdf.metadata())
    };
    if doc.metadata.title.is_none() {
        doc.metadata.title = doc.blocks_title.take();
    }
    let mut parsed = doc.into_parsed();
    parsed.warnings = warnings;
    Ok(parsed)
}

/// Render a page and run OCR on it, returning lines in page units.
fn ocr_page<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    engine: &dyn OcrEngine,
    cache: &hayro::RenderCache<'a>,
    settings: &InterpreterSettings,
    opts: &ParseOptions,
) -> Result<Vec<Line>, ParseError> {
    let (width, height) = page.render_dimensions();
    if !(width >= 1.0 && height >= 1.0) {
        return Ok(Vec::new());
    }
    // Keep the bitmap inside the pixel budget and the renderer's 16-bit dimensions.
    let area_scale = (opts.limits.max_image_pixels as f32 / (width * height)).sqrt();
    let scale = RENDER_SCALE
        .min(area_scale)
        .min(65_000.0 / width)
        .min(65_000.0 / height);
    if scale < 0.25 {
        return Err(ParseError::LimitExceeded {
            what: "rendered page pixels",
            limit: opts.limits.max_image_pixels,
        });
    }
    let pixmap = hayro::render(
        page,
        cache,
        settings,
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    let (w, h) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    if w == 0 || h == 0 {
        return Ok(Vec::new());
    }
    // The background is opaque, so premultiplied RGBA is plain RGB plus a 255 alpha.
    let rgb: Vec<u8> = pixmap
        .data_as_u8_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]])
        .collect();
    let image = OcrImage::new(w, h, &rgb)?;
    let result = engine.recognize(&image)?;
    Ok(lines_from_ocr(&result, scale))
}

/// OCR lines as layout lines, scaled from pixels to page units. Lines without geometry are
/// stacked in order so they still form paragraphs.
pub(crate) fn lines_from_ocr(page: &crate::ocr::OcrPage, scale: f32) -> Vec<Line> {
    let mut lines = Vec::with_capacity(page.lines.len());
    let mut synthetic_y = 12.0f32;
    for line in &page.lines {
        let text = line.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let (x0, top, x1, bottom) = match line.bbox {
            Some([x0, y0, x1, y1]) if x1 > x0 && y1 > y0 => {
                (x0 / scale, y0 / scale, x1 / scale, y1 / scale)
            }
            _ => {
                let top = synthetic_y;
                synthetic_y += 14.0;
                (0.0, top, text.chars().count() as f32 * 5.0, top + 10.0)
            }
        };
        let height = bottom - top;
        lines.push(Line {
            segs: vec![Seg {
                math: text.clone(),
                text,
                x0,
                x1,
            }],
            // A text line's box spans ascender to descender; the size is roughly 3/4 of it.
            y: bottom - 0.2 * height,
            top,
            bottom,
            size: (height * 0.75).max(1.0),
            bold: false,
            furniture: None,
            confidence: line.confidence,
        });
    }
    lines.sort_by(|a, b| a.y.total_cmp(&b.y));
    lines
}

/// The assembled output before it is wrapped in a [`ParsedDocument`].
struct Assembled {
    markdown: String,
    html: String,
    pages: Option<Vec<PageMarkdown>>,
    blocks: Option<Vec<PageBlocks>>,
    metadata: DocMetadata,
    /// The title block's text, used when the Info dictionary has no title.
    blocks_title: Option<String>,
}

impl Assembled {
    fn into_parsed(self) -> ParsedDocument {
        let mut doc = ParsedDocument::new(DocFormat::Pdf, self.markdown);
        doc.html = Some(self.html);
        doc.pages = self.pages;
        doc.blocks = self.blocks;
        doc.metadata = self.metadata;
        doc
    }
}

fn round_half(size: f32) -> i32 {
    (size * 2.0).round() as i32
}

fn assemble(mut pages: Vec<PageData>, parser: &PdfParser) -> Assembled {
    {
        let mut refs: Vec<(f32, &mut Vec<Line>)> =
            pages.iter_mut().map(|p| (p.height, &mut p.lines)).collect();
        layout::mark_furniture(&mut refs);
    }
    let body = layout::body_size(pages.iter().flat_map(|p| p.lines.iter()));
    let raw: Vec<Vec<RawBlock>> = pages
        .iter_mut()
        .map(|p| {
            let lines = layout::order_columns(std::mem::take(&mut p.lines), body);
            layout::build_blocks(&lines, &p.figures, (p.width, p.height), body, p.ocr)
        })
        .collect();

    // Heading levels: distinct size-based heading sizes, largest first. Weight-only headings
    // (bold at body size) sit one level below the smallest of those.
    let mut sizes: Vec<i32> = raw
        .iter()
        .flatten()
        .filter_map(|b| match &b.content {
            Content::Heading {
                size,
                by_size: true,
                ..
            } => Some(round_half(*size)),
            _ => None,
        })
        .collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    sizes.dedup();
    let level_of = |size: f32, by_size: bool| -> u8 {
        let level = if by_size {
            sizes
                .iter()
                .position(|s| *s == round_half(size))
                .unwrap_or(0)
                + 1
        } else {
            sizes.len() + 1
        };
        u8::try_from(level.min(6)).unwrap_or(6)
    };
    // The title is the first heading of the largest size, if it is on the first page.
    let title_at: Option<usize> = raw.first().and_then(|blocks| {
        blocks.iter().position(|b| {
            matches!(&b.content, Content::Heading { size, by_size: true, .. }
                if sizes.first() == Some(&round_half(*size)))
        })
    });

    let mut markdown = String::new();
    let mut chars = 0usize;
    let mut page_md: Vec<PageMarkdown> = Vec::with_capacity(pages.len());
    let mut page_blocks: Vec<PageBlocks> = Vec::with_capacity(pages.len());
    let mut nodes: Vec<Node> = Vec::new();
    let mut blocks_title = None;
    for (page_index, (page, blocks)) in pages.iter().zip(raw).enumerate() {
        let mut this_page = String::new();
        let mut items: Vec<Block> = Vec::with_capacity(blocks.len());
        let source = if page.ocr { "full_page" } else { "native_text" };
        let mut started = false;
        for (order, block) in blocks.into_iter().enumerate() {
            let is_title = page_index == 0 && title_at == Some(order);
            let (block_type, label, fragment, in_markdown) = match &block.content {
                Content::Heading {
                    text,
                    size,
                    by_size,
                } => {
                    let level = level_of(*size, *by_size);
                    nodes.push(Node::heading(level, text.clone()));
                    if is_title {
                        blocks_title = Some(text.clone());
                    }
                    (
                        if is_title {
                            BlockType::Title
                        } else {
                            BlockType::SectionHeader
                        },
                        if is_title {
                            "doc_title"
                        } else {
                            "section_header"
                        },
                        format!("{} {}", "#".repeat(usize::from(level)), escape_md(text)),
                        true,
                    )
                }
                Content::Paragraph(text) => {
                    nodes.push(Node::paragraph(text.clone()));
                    (
                        BlockType::Text,
                        "paragraph",
                        escape_md_line_start(&escape_md(text)),
                        true,
                    )
                }
                Content::ListItem { marker, text } => {
                    nodes.push(Node::ListItem {
                        ordered: marker.is_some(),
                        depth: 0,
                        inlines: vec![Inline::plain(text.clone())],
                    });
                    let marker = marker.as_deref().unwrap_or("-");
                    (
                        BlockType::Text,
                        "list_item",
                        format!("{marker} {}", escape_md(text)),
                        true,
                    )
                }
                Content::Table(rows) => {
                    nodes.push(Node::Table(rows.clone()));
                    (
                        BlockType::Table,
                        "table",
                        table_markdown(rows).unwrap_or_default(),
                        true,
                    )
                }
                Content::Formula(math) => {
                    nodes.push(Node::paragraph(math.clone()));
                    (BlockType::Formula, "formula", format!("$$ {math} $$"), true)
                }
                Content::Caption(text) => {
                    nodes.push(Node::paragraph(text.clone()));
                    (BlockType::Caption, "caption", escape_md(text), true)
                }
                Content::Figure => (BlockType::Figure, "picture", String::new(), false),
                Content::Furniture(kind, text) => (
                    *kind,
                    match kind {
                        BlockType::PageNumber => "page_number",
                        BlockType::PageHeader => "page_header",
                        _ => "page_footer",
                    },
                    text.clone(),
                    false,
                ),
            };
            let in_markdown = in_markdown && !fragment.is_empty();
            let mut span = None;
            if in_markdown {
                // Separator before this fragment: between pages, or between blocks.
                let separator = if started {
                    "\n\n".to_owned()
                } else if markdown.is_empty() {
                    String::new()
                } else if parser.page_markers {
                    page_marker(page.number)
                } else {
                    "\n\n".to_owned()
                };
                markdown.push_str(&separator);
                chars += separator.chars().count();
                let len = fragment.chars().count();
                span = Some([chars, chars + len]);
                markdown.push_str(&fragment);
                chars += len;
                if !this_page.is_empty() {
                    this_page.push_str("\n\n");
                }
                this_page.push_str(&fragment);
                started = true;
            }
            let normalized = (page.width > 0.0 && page.height > 0.0).then(|| {
                let x = |v: f32| f64::from((v / page.width).clamp(0.0, 1.0));
                let y = |v: f32| f64::from((v / page.height).clamp(0.0, 1.0));
                [
                    x(block.bbox[0]),
                    y(block.bbox[1]),
                    x(block.bbox[2]),
                    y(block.bbox[3]),
                ]
            });
            items.push(Block {
                id: format!("p{}.b{order}", page.number),
                block_type,
                label,
                bbox: normalized,
                content: fragment,
                markdown_span: span,
                reading_order: order,
                source,
                ocr_confidence: block.confidence.map(f64::from),
            });
        }
        page_md.push(PageMarkdown {
            page_number: page.number,
            markdown: this_page,
        });
        let has_dims = page.width > 0.0 && page.height > 0.0;
        page_blocks.push(PageBlocks {
            page_number: page.number,
            width: has_dims.then(|| f64::from(page.width * RENDER_SCALE)),
            height: has_dims.then(|| f64::from(page.height * RENDER_SCALE)),
            status: page.status,
            items,
        });
    }
    Assembled {
        html: render_html(&nodes, blocks_title.as_deref()),
        markdown,
        pages: parser.pages.then_some(page_md),
        blocks: parser.blocks.then_some(page_blocks),
        metadata: DocMetadata::default(),
        blocks_title,
    }
}

/// A PDF text string: UTF-16BE or UTF-8 with a byte-order mark, else PDFDocEncoding (read as
/// Windows-1252, which agrees on the printable range).
fn pdf_string(bytes: &[u8]) -> Option<String> {
    let text = if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        encoding_rs::UTF_16BE
            .decode_without_bom_handling(rest)
            .0
            .into_owned()
    } else if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        encoding_rs::WINDOWS_1252
            .decode_without_bom_handling(bytes)
            .0
            .into_owned()
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn info_metadata(info: &PdfInfo) -> DocMetadata {
    let text = |v: &Option<Box<[u8]>>| v.as_deref().and_then(pdf_string);
    let date = |d: &Option<hayro::hayro_syntax::object::DateTime>| {
        d.as_ref().map(|d| {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                d.year, d.month, d.day, d.hour, d.minute, d.second
            )
        })
    };
    DocMetadata {
        title: text(&info.title),
        author: text(&info.author),
        description: text(&info.subject),
        keywords: text(&info.keywords),
        created: date(&info.creation_date),
        modified: date(&info.modification_date),
        ..DocMetadata::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_strings_decode_all_three_encodings() {
        assert_eq!(pdf_string(b"Plain  title "), Some("Plain title".into()));
        assert_eq!(
            pdf_string(&[0xFE, 0xFF, 0x00, 0x48, 0x00, 0xE9]),
            Some("Hé".into())
        );
        assert_eq!(pdf_string(b"\xEF\xBB\xBFcaf\xC3\xA9"), Some("café".into()));
        assert_eq!(pdf_string(b"   "), None);
    }

    #[test]
    fn ocr_lines_scale_to_page_units_and_keep_order_without_boxes() {
        let page = crate::ocr::OcrPage {
            lines: vec![
                crate::ocr::OcrLine {
                    text: "Second".into(),
                    bbox: Some([20.0, 100.0, 220.0, 124.0]),
                    confidence: Some(0.9),
                },
                crate::ocr::OcrLine {
                    text: "First".into(),
                    bbox: Some([20.0, 40.0, 180.0, 64.0]),
                    confidence: None,
                },
            ],
        };
        let lines = lines_from_ocr(&page, 2.0);
        assert_eq!(lines[0].text(), "First");
        assert_eq!((lines[0].top, lines[0].bottom), (20.0, 32.0));
        assert_eq!(lines[1].confidence, Some(0.9));
        let unboxed = crate::ocr::OcrPage {
            lines: ["a b", "c"]
                .iter()
                .map(|t| crate::ocr::OcrLine {
                    text: (*t).into(),
                    bbox: None,
                    confidence: None,
                })
                .collect(),
        };
        let lines = lines_from_ocr(&unboxed, 2.0);
        assert!(lines[0].y < lines[1].y);
    }
}
