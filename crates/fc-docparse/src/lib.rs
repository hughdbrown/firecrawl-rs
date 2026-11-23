//! Document parsing: PDF, Office and OpenDocument files, e-books, spreadsheets and images to
//! Markdown, with per-page Markdown and typed layout blocks for PDFs.
//!
//! # Entry points
//!
//! - [`DocParser::parse_bytes`] / [`DocParser::parse_path`] turn a document into a
//!   [`ParsedDocument`]. The scrape orchestrator calls `parse_bytes` on a fetched body; the
//!   multipart `/v2/parse` handler streams the upload to a temp file and calls `parse_path`.
//! - [`detect_format`] identifies a document from its bytes, file name and content type.
//! - [`supported_formats`] / [`supported_formats_json`] back `GET /v2/parse/formats`.
//! - [`ParseOptions::from_request`] maps the wire `parsers` field (already validated into
//!   [`fc_core::scrape::Parsers`]) and the operator's budgets onto parse options.
//! - [`ocr::OcrEngine`] is the OCR seam; [`ocr::engine_from_config`] builds the configured
//!   engine.
//!
//! # Safety on untrusted input
//!
//! Parsing is synchronous, CPU-bound and does no network I/O. Every parse is bounded by
//! [`ParseLimits`]: input size, PDF pages, inflated archive bytes and entry count, image
//! pixels, spreadsheet cells and nesting depth. ZIP entries are inflated through counting
//! readers, never trusting declared sizes. A [`CancelFlag`] stops a parse between pages,
//! sheets and archive entries. The only child process is the optional `tesseract` engine,
//! run without a shell. Callers run parses on a bounded blocking pool; a parser that must be
//! killable (a pathological PDF content stream cannot be interrupted mid-page) belongs behind
//! a process boundary, which is the caller's choice.
//!
//! # Formats
//!
//! | Format | How |
//! |---|---|
//! | PDF | `hayro` interpreter → glyph positions → layout heuristics; OCR for image-only pages |
//! | DOCX/DOCM, PPTX/PPTM | ZIP + XML |
//! | XLSX/XLSM, XLSB, XLS | `calamine`, behind used-area and expansion checks |
//! | ODT, ODP, ODS | ZIP + XML |
//! | DOC, PPT | compound file + the published binary record structures |
//! | RTF | built-in tokenizer |
//! | EPUB, HTML | HTML → Markdown through `fc-extract` |
//! | CSV, TXT, Markdown | direct |
//! | PNG, JPEG, JPEG 2000, TIFF, GIF, BMP, WebP, AVIF | decode → OCR |

mod archive;
mod doc;
mod document;
mod docx;
mod epub;
mod error;
mod format;
mod image_doc;
mod ir;
pub mod ocr;
mod odf;
mod ole;
mod ooxml;
mod options;
mod pdf;
mod ppt;
mod pptx;
mod rtf;
mod sheet;
mod text;
mod xml;

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

pub use document::{
    Block, BlockType, DocMetadata, PageBlocks, PageMarkdown, PageStatus, ParsedDocument,
};
pub use error::ParseError;
pub use format::{
    DocFormat, FormatInfo, FormatKind, detect_format, supported_formats, supported_formats_json,
};
pub use ocr::{OcrEngine, OcrError, OcrImage, OcrLine, OcrPage};
pub use options::{CancelFlag, ParseLimits, ParseOptions, SourceHint};
pub use pdf::RENDER_SCALE;

/// The document parser. Cheap to clone; share one per process.
#[derive(Debug, Clone, Default)]
pub struct DocParser {
    ocr: Option<Arc<dyn OcrEngine>>,
}

impl DocParser {
    /// A parser without OCR: documents with embedded text parse; image files and image-only
    /// PDF pages report [`ParseError::OcrUnavailable`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A parser that uses `engine` for image files and image-only PDF pages.
    #[must_use]
    pub fn with_ocr(engine: Arc<dyn OcrEngine>) -> Self {
        Self { ocr: Some(engine) }
    }

    /// Whether an OCR engine is attached (the `ocr_available` input of
    /// [`supported_formats`]).
    #[must_use]
    pub fn has_ocr(&self) -> bool {
        self.ocr.is_some()
    }

    /// The supported-formats list for this parser's configuration.
    #[must_use]
    pub fn formats(&self) -> Vec<FormatInfo> {
        supported_formats(self.has_ocr())
    }

    /// Parse a document held in memory.
    ///
    /// The format is detected from the bytes first and from `hint` second. Errors are
    /// [`ParseError`]s, which convert into the wire-facing `FcError`.
    pub fn parse_bytes(
        &self,
        bytes: &[u8],
        hint: SourceHint<'_>,
        opts: &ParseOptions,
    ) -> Result<ParsedDocument, ParseError> {
        let size = bytes.len() as u64;
        if size > opts.limits.max_input_bytes {
            return Err(ParseError::InputTooLarge {
                size,
                limit: opts.limits.max_input_bytes,
            });
        }
        opts.cancel.check()?;
        if bytes.is_empty() {
            return Err(ParseError::UnsupportedFormat {
                detail: "the file is empty".into(),
            });
        }
        if is_encrypted_ooxml(bytes) {
            return Err(ParseError::Encrypted { format: "office" });
        }
        let format = detect_format(bytes, hint).ok_or_else(|| ParseError::UnsupportedFormat {
            detail: match (hint.filename, hint.content_type) {
                (Some(name), _) => format!("`{name}` is not a recognized document"),
                (None, Some(ct)) => format!("content type `{ct}` is not a recognized document"),
                (None, None) => "the content is not a recognized document".into(),
            },
        })?;
        self.parse_as(bytes, format, hint, opts)
    }

    /// Parse a document from a file (for example a streamed upload in a temp directory).
    ///
    /// The file size is checked against [`ParseLimits::max_input_bytes`] before anything is
    /// read, and no more than that many bytes are ever loaded.
    pub fn parse_path(
        &self,
        path: &Path,
        hint: SourceHint<'_>,
        opts: &ParseOptions,
    ) -> Result<ParsedDocument, ParseError> {
        let io = |source: std::io::Error| ParseError::Io {
            path: path.display().to_string(),
            source,
        };
        let file = File::open(path).map_err(io)?;
        let size = file.metadata().map_err(io)?.len();
        let limit = opts.limits.max_input_bytes;
        if size > limit {
            return Err(ParseError::InputTooLarge { size, limit });
        }
        let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        // The file can grow between the size check and the read; never read past the limit.
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(io)?;
        let hint = SourceHint {
            filename: hint
                .filename
                .or_else(|| path.file_name().and_then(|n| n.to_str())),
            content_type: hint.content_type,
        };
        self.parse_bytes(&bytes, hint, opts)
    }

    /// Parse bytes as a known format, skipping detection.
    pub fn parse_as(
        &self,
        bytes: &[u8],
        format: DocFormat,
        hint: SourceHint<'_>,
        opts: &ParseOptions,
    ) -> Result<ParsedDocument, ParseError> {
        let size = bytes.len() as u64;
        if size > opts.limits.max_input_bytes {
            return Err(ParseError::InputTooLarge {
                size,
                limit: opts.limits.max_input_bytes,
            });
        }
        // The format readers and the libraries under them are written not to panic, but a
        // parser bug must never take the server down with it: an unwinding panic becomes a
        // "malformed" error for this one document.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.dispatch(bytes, format, hint, opts)
        }));
        let mut doc = match outcome {
            Ok(result) => result?,
            Err(_) => {
                return Err(ParseError::malformed(
                    format.name(),
                    "the parser failed on this file's structure",
                ));
            }
        };
        doc.format = format;
        Ok(doc)
    }

    fn dispatch(
        &self,
        bytes: &[u8],
        format: DocFormat,
        hint: SourceHint<'_>,
        opts: &ParseOptions,
    ) -> Result<ParsedDocument, ParseError> {
        let ocr = self.ocr.as_deref();
        Ok(match format {
            DocFormat::Pdf => {
                let parser = opts.pdf.as_ref().ok_or(ParseError::ParserDisabled("pdf"))?;
                pdf::parse(bytes, parser, opts, ocr)?
            }
            DocFormat::Docx => docx::parse(bytes, opts)?,
            DocFormat::Pptx => pptx::parse(bytes, opts)?,
            DocFormat::Xlsx => sheet::parse_xlsx(bytes, opts)?,
            DocFormat::Xlsb => sheet::parse_xlsb(bytes, opts)?,
            DocFormat::Xls => sheet::parse_xls(bytes, opts)?,
            DocFormat::Csv => sheet::parse_csv(bytes, opts)?,
            DocFormat::Odt | DocFormat::Odp | DocFormat::Ods => odf::parse(bytes, format, opts)?,
            DocFormat::Doc => doc::parse(bytes, opts)?,
            DocFormat::Ppt => ppt::parse(bytes, opts)?,
            DocFormat::Rtf => rtf::parse(bytes, opts)?,
            DocFormat::Epub => epub::parse(bytes, opts)?,
            DocFormat::Html => text::parse_html(bytes, hint),
            DocFormat::Markdown => text::parse_markdown(bytes),
            DocFormat::Text => text::parse_text(bytes),
            DocFormat::Png
            | DocFormat::Jpeg
            | DocFormat::Jp2
            | DocFormat::Tiff
            | DocFormat::Gif
            | DocFormat::Bmp
            | DocFormat::Webp
            | DocFormat::Avif => {
                if !opts.image {
                    return Err(ParseError::ParserDisabled("image"));
                }
                image_doc::parse(bytes, format, opts, ocr)?
            }
        })
    }
}

/// A password-protected OOXML file is a compound file wrapping an `EncryptedPackage`.
fn is_encrypted_ooxml(bytes: &[u8]) -> bool {
    ole::is_cfb(bytes)
        && ole::Cfb::open(bytes, "office").is_ok_and(|cfb| cfb.has_stream("EncryptedPackage"))
}
