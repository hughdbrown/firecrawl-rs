//! Parse options and resource limits.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::config::BudgetConfig;
use fc_core::scrape::{Parsers, PdfParser};

use crate::error::ParseError;

/// Hard bounds applied while parsing an untrusted document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseLimits {
    /// Largest accepted input. Firecrawl documents 50 MB per `/parse` request.
    pub max_input_bytes: u64,
    /// Most PDF pages parsed, whatever `maxPages` asks for (`budgets.max_pdf_pages`).
    pub max_pdf_pages: u32,
    /// Total bytes that may be inflated out of a ZIP container (DOCX, XLSX, PPTX, ODF, EPUB)
    /// during one parse.
    pub max_expanded_bytes: u64,
    /// Most entries a ZIP container may have.
    pub max_archive_entries: u64,
    /// Most pixels (width × height) of a decoded or rendered image
    /// (`budgets.max_screenshot_pixels`).
    pub max_image_pixels: u64,
    /// Most spreadsheet/CSV cells (bounding box of the used area, summed over sheets).
    pub max_cells: u64,
    /// Deepest element/group nesting accepted in XML, RTF and binary record trees.
    pub max_nesting: u64,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 50 * 1024 * 1024,
            max_pdf_pages: 2000,
            max_expanded_bytes: 256 * 1024 * 1024,
            max_archive_entries: 10_000,
            max_image_pixels: 50_000_000,
            max_cells: 2_000_000,
            max_nesting: 256,
        }
    }
}

impl ParseLimits {
    /// Limits taken from the operator's `[budgets]` section; the rest keep their defaults.
    #[must_use]
    pub fn from_budgets(budgets: &BudgetConfig) -> Self {
        Self {
            max_pdf_pages: budgets.max_pdf_pages,
            max_image_pixels: budgets.max_screenshot_pixels,
            max_input_bytes: budgets.max_upload_bytes,
            max_expanded_bytes: budgets.max_document_expanded_bytes,
            ..Self::default()
        }
    }
}

/// A flag the caller raises to stop a parse between pages, sheets and archive entries (for
/// example when the request deadline passes). Cloning shares the flag.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// A new, unraised flag.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the parse to stop; it returns [`ParseError::Cancelled`] at its next checkpoint.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn check(&self) -> Result<(), ParseError> {
        if self.is_cancelled() {
            Err(ParseError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// What to do with one document.
#[derive(Debug, Clone)]
pub struct ParseOptions {
    /// PDF parser settings from the wire `parsers` field. `None` (the caller sent `parsers`
    /// without a `pdf` entry) makes a PDF return [`ParseError::ParserDisabled`].
    pub pdf: Option<PdfParser>,
    /// Whether raster images may be OCR'd (`parsers` contains `image`).
    pub image: bool,
    /// Resource bounds.
    pub limits: ParseLimits,
    /// Cooperative cancellation.
    pub cancel: CancelFlag,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            pdf: Some(PdfParser::default()),
            image: true,
            limits: ParseLimits::default(),
            cancel: CancelFlag::new(),
        }
    }
}

impl ParseOptions {
    /// Options for a request: the domain `parsers` value (already validated by `fc-wire`) and
    /// the operator's budgets.
    #[must_use]
    pub fn from_request(parsers: &Parsers, budgets: &BudgetConfig) -> Self {
        Self {
            pdf: parsers.pdf.clone(),
            image: parsers.image,
            limits: ParseLimits::from_budgets(budgets),
            cancel: CancelFlag::new(),
        }
    }
}

/// What the caller knows about the bytes besides the bytes themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceHint<'a> {
    /// Upload file name or the last URL path segment. Only its extension is used.
    pub filename: Option<&'a str>,
    /// `Content-Type` of the multipart part or HTTP response.
    pub content_type: Option<&'a str>,
}

impl<'a> SourceHint<'a> {
    /// A hint with only a file name.
    #[must_use]
    pub fn filename(name: &'a str) -> Self {
        Self {
            filename: Some(name),
            content_type: None,
        }
    }

    /// A hint with only a content type.
    #[must_use]
    pub fn content_type(content_type: &'a str) -> Self {
        Self {
            filename: None,
            content_type: Some(content_type),
        }
    }
}
