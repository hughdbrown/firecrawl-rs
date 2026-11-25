//! The parser worker: one untrusted document per killable process (`PROMPT.md` §2.15.6).
//!
//! [`run`] is the child side, behind the hidden `ferrocrawl parse-worker` subcommand. It reads
//! one request from stdin, limits its resources, parses, writes one JSON response to stdout and exits.
//!
//! ```text
//! stdin:   u32 header length | JSON header | document bytes until EOF
//! stdout:  JSON response until EOF
//! ```
//!
//! **Resource limits.** Once the document and OCR models are in memory, the worker lowers
//! its descriptor limit to prevent additional opens during normal parsing. It also limits CPU
//! time, file size, core dumps and address space. These are resource limits, not a
//! security sandbox: arbitrary native code could close an inherited descriptor and open another.
//! Tesseract needs child-process pipes, so that configuration keeps a larger descriptor limit.

use std::io::{Read, Write};

use fc_core::config::OcrConfig;
use fc_core::error::{ErrorCode, FcError};
use fc_core::scrape::{PdfMode, PdfParser};
use rustix::process::{Resource, Rlimit, setrlimit};
use serde::{Deserialize, Serialize};

use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::{DocFormat, FormatKind, detect_format};
use crate::ocr;
use crate::options::{CancelFlag, ParseLimits, ParseOptions, SourceHint};
use crate::output::ParsedOutput;
use crate::{DocParser, OcrEngine};

const MAX_HEADER_BYTES: u32 = 1024 * 1024;

/// Why a parse failed, in a form that survives the process boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// Not one of the supported formats.
    Unsupported,
    /// Input, expansion, page, pixel, cell or output budget exceeded.
    TooLarge,
    /// Recognized but broken.
    Malformed,
    /// Password-protected.
    Encrypted,
    /// Disabled by the request's `parsers`.
    Disabled,
    /// `mode: "fast"` found no embedded text.
    NoText,
    /// OCR is needed and not configured.
    OcrUnavailable,
    /// The parser process died (crash, memory limit).
    Crashed,
    /// The deadline passed; the parser was killed.
    TimedOut,
    /// The caller went away; the parser was killed.
    Cancelled,
    /// No parser slot became free in time.
    Busy,
    /// Anything else.
    Internal,
}

/// A failed parse. The message is safe to return to callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ParseFailure {
    /// What went wrong.
    pub kind: FailureKind,
    /// Explanation for the caller.
    pub message: String,
}

impl ParseFailure {
    pub(crate) fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<ParseError> for ParseFailure {
    fn from(err: ParseError) -> Self {
        let kind = match &err {
            ParseError::UnsupportedFormat { .. } => FailureKind::Unsupported,
            ParseError::InputTooLarge { .. } | ParseError::LimitExceeded { .. } => {
                FailureKind::TooLarge
            }
            ParseError::Malformed { .. } => FailureKind::Malformed,
            ParseError::Encrypted { .. } => FailureKind::Encrypted,
            ParseError::ParserDisabled(_) => FailureKind::Disabled,
            ParseError::NoText(_) => FailureKind::NoText,
            ParseError::OcrUnavailable(_) | ParseError::Ocr(ocr::OcrError::Unavailable { .. }) => {
                FailureKind::OcrUnavailable
            }
            ParseError::Cancelled => FailureKind::TimedOut,
            ParseError::Ocr(_) => FailureKind::Internal,
        };
        // `FcError` carries the caller-safe wording (no temp paths).
        let message = FcError::from(err).message;
        Self { kind, message }
    }
}

impl From<ParseFailure> for FcError {
    fn from(failure: ParseFailure) -> Self {
        let code = match failure.kind {
            FailureKind::Unsupported
            | FailureKind::Malformed
            | FailureKind::Encrypted
            | FailureKind::Disabled => ErrorCode::BadRequest,
            FailureKind::TooLarge => ErrorCode::PayloadTooLarge,
            FailureKind::NoText | FailureKind::Crashed => ErrorCode::Unprocessable,
            FailureKind::OcrUnavailable => ErrorCode::ServiceUnavailable,
            FailureKind::TimedOut => ErrorCode::RequestTimeout,
            FailureKind::Cancelled => ErrorCode::Conflict,
            FailureKind::Busy => ErrorCode::ConcurrencyLimited,
            FailureKind::Internal => ErrorCode::Internal,
        };
        FcError::new(code, failure.message)
    }
}

/// `PdfParser` in a serializable form.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PdfHeader {
    mode: String,
    max_pages: Option<u32>,
    pages: bool,
    blocks: bool,
    page_markers: bool,
}

impl From<&PdfParser> for PdfHeader {
    fn from(p: &PdfParser) -> Self {
        Self {
            mode: match p.mode {
                PdfMode::Fast => "fast",
                PdfMode::Auto => "auto",
                PdfMode::Ocr => "ocr",
            }
            .into(),
            max_pages: p.max_pages,
            pages: p.pages,
            blocks: p.blocks,
            page_markers: p.page_markers,
        }
    }
}

impl PdfHeader {
    fn parser(&self) -> PdfParser {
        PdfParser {
            mode: match self.mode.as_str() {
                "fast" => PdfMode::Fast,
                "ocr" => PdfMode::Ocr,
                _ => PdfMode::Auto,
            },
            max_pages: self.max_pages,
            pages: self.pages,
            blocks: self.blocks,
            page_markers: self.page_markers,
        }
    }
}

/// Everything a parse needs besides the document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Header {
    filename: Option<String>,
    content_type: Option<String>,
    pdf: Option<PdfHeader>,
    image: bool,
    max_input_bytes: u64,
    max_pdf_pages: u32,
    max_expanded_bytes: u64,
    max_image_pixels: u64,
    ocr: OcrConfig,
    /// Process limits; `None` when parsing in-process.
    pub(crate) process: Option<ProcessLimits>,
    /// Report what the resource-limited process can still do instead of parsing (self-test).
    #[serde(default)]
    pub(crate) probe: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ProcessLimits {
    pub(crate) cpu_secs: u64,
    pub(crate) memory_bytes: u64,
}

impl Header {
    pub(crate) fn new(
        filename: Option<&str>,
        content_type: Option<&str>,
        options: &ParseOptions,
        ocr: &OcrConfig,
    ) -> Self {
        Self {
            filename: filename.map(str::to_owned),
            content_type: content_type.map(str::to_owned),
            pdf: options.pdf.as_ref().map(PdfHeader::from),
            image: options.image,
            max_input_bytes: options.limits.max_input_bytes,
            max_pdf_pages: options.limits.max_pdf_pages,
            max_expanded_bytes: options.limits.max_expanded_bytes,
            max_image_pixels: options.limits.max_image_pixels,
            ocr: ocr.clone(),
            process: None,
            probe: false,
        }
    }

    fn hint(&self) -> SourceHint<'_> {
        SourceHint {
            filename: self.filename.as_deref(),
            content_type: self.content_type.as_deref(),
        }
    }

    fn options(&self, cancel: CancelFlag) -> ParseOptions {
        ParseOptions {
            pdf: self.pdf.as_ref().map(PdfHeader::parser),
            image: self.image,
            limits: ParseLimits {
                max_input_bytes: self.max_input_bytes,
                max_pdf_pages: self.max_pdf_pages,
                max_expanded_bytes: self.max_expanded_bytes,
                max_image_pixels: self.max_image_pixels,
                ..ParseLimits::default()
            },
            cancel,
        }
    }

    /// The OCR engine, if this document might need one. Building it can read model files, so
    /// it must happen before the process is resource-limited.
    fn engine(&self, bytes: &[u8]) -> Option<std::sync::Arc<dyn OcrEngine>> {
        let format = detect_format(bytes, self.hint())?;
        let wanted = match format {
            DocFormat::Pdf => self.pdf.as_ref().is_some_and(|p| p.mode != "fast"),
            other => other.kind() == FormatKind::Image && self.image,
        };
        if !wanted {
            return None;
        }
        match ocr::engine_from_config(&self.ocr) {
            Ok(engine) => Some(engine),
            Err(e) => {
                tracing::debug!(error = %e, "parsing without OCR");
                None
            }
        }
    }

    /// Parse `bytes` in this process.
    pub(crate) fn parse(
        &self,
        bytes: &[u8],
        cancel: CancelFlag,
    ) -> Result<ParsedOutput, ParseFailure> {
        let engine = self.engine(bytes);
        self.parse_with(engine, bytes, cancel)
    }

    fn parse_with(
        &self,
        engine: Option<std::sync::Arc<dyn OcrEngine>>,
        bytes: &[u8],
        cancel: CancelFlag,
    ) -> Result<ParsedOutput, ParseFailure> {
        let parser = engine.map_or_else(DocParser::new, DocParser::with_ocr);
        let doc: ParsedDocument = parser.parse_bytes(bytes, self.hint(), &self.options(cancel))?;
        Ok(ParsedOutput::from(doc))
    }
}

/// What the child writes to stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Response {
    Parsed(Box<ParsedOutput>),
    Failed(ParseFailure),
    /// Answer to a probe: operations that still worked (empty when properly resource-limited).
    Probe(Vec<String>),
}

/// The child side: serve one request on stdin/stdout. Returns whether a response was written.
#[must_use]
pub fn run() -> bool {
    let response = match read_request() {
        Ok((header, bytes)) => serve(&header, &bytes),
        Err(message) => Response::Failed(ParseFailure::new(FailureKind::Internal, message)),
    };
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &response).is_ok() && out.flush().is_ok()
}

fn read_request() -> Result<(Header, Vec<u8>), &'static str> {
    let mut input = std::io::stdin().lock();
    let mut len = [0u8; 4];
    input
        .read_exact(&mut len)
        .map_err(|_| "the request header is missing")?;
    let len = u32::from_be_bytes(len);
    if len > MAX_HEADER_BYTES {
        return Err("the request header is too large");
    }
    let mut header = vec![0u8; len as usize];
    input
        .read_exact(&mut header)
        .map_err(|_| "the request header is truncated")?;
    let header: Header =
        serde_json::from_slice(&header).map_err(|_| "the request header is malformed")?;
    let mut bytes = Vec::new();
    // One byte over the limit is enough for the parser to report it.
    input
        .take(header.max_input_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| "the document could not be read")?;
    Ok((header, bytes))
}

fn serve(header: &Header, bytes: &[u8]) -> Response {
    let Some(limits) = header.process else {
        return Response::Failed(ParseFailure::new(
            FailureKind::Internal,
            "the request carries no process limits",
        ));
    };
    let engine = header.engine(bytes);
    let needs_child = header.ocr.engine == "tesseract" && engine.is_some();
    if let Err(message) = limit_resources(limits, needs_child) {
        return Response::Failed(ParseFailure::new(FailureKind::Internal, message));
    }
    if header.probe {
        return Response::Probe(still_possible(limits.memory_bytes));
    }
    match header.parse_with(engine, bytes, CancelFlag::new()) {
        Ok(output) => Response::Parsed(Box::new(output)),
        Err(failure) => Response::Failed(failure),
    }
}

/// Give up everything parsing doesn't need.
fn limit_resources(limits: ProcessLimits, needs_child: bool) -> Result<(), &'static str> {
    let fixed = |n: u64| Rlimit {
        current: Some(n),
        maximum: Some(n),
    };
    let _ = setrlimit(Resource::Core, fixed(0));
    let _ = setrlimit(Resource::Cpu, fixed(limits.cpu_secs.max(1)));
    let memory = limits
        .memory_bytes
        .saturating_add(mapped_floor().unwrap_or(0));
    setrlimit(Resource::As, fixed(memory))
        .map_err(|_| "the parser process could not set its memory limit")?;
    let descriptors = if needs_child {
        64
    } else {
        let _ = setrlimit(Resource::Fsize, fixed(0));
        3
    };
    setrlimit(Resource::Nofile, fixed(descriptors))
        .map_err(|_| "the parser process could not set its descriptor limit")
}

/// The smallest address-space limit the kernel accepts, where it refuses one below what is
/// already mapped. macOS does, and maps hundreds of GiB (the shared cache and allocator
/// reservations) into every process, so there a limit only makes sense on top of that.
/// `None` where any limit is accepted (Linux: the limit covers the whole process).
fn mapped_floor() -> Option<u64> {
    const STEP: u64 = 1024 * 1024;
    // Only the soft limit, which can be raised again.
    let accepts = |bytes: u64| {
        let limit = Rlimit {
            current: Some(bytes),
            maximum: None,
        };
        setrlimit(Resource::As, limit).is_ok()
    };
    if accepts(STEP) {
        return None;
    }
    let (mut low, mut high) = (STEP, 1 << 47);
    while high - low > STEP {
        let middle = low + (high - low) / 2;
        if accepts(middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    Some(high)
}

fn still_possible(memory_bytes: u64) -> Vec<String> {
    let mut possible = Vec::new();
    // More than the limit, the rounding of `mapped_floor` and what was freed by now.
    let over = memory_bytes.saturating_add(64 * 1024 * 1024);
    let over = usize::try_from(over).unwrap_or(usize::MAX);
    if Vec::<u8>::new().try_reserve_exact(over).is_ok() {
        possible.push("memory".into());
    }
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        possible.push("sockets".into());
    }
    if std::fs::File::open("/etc/hosts").is_ok() {
        possible.push("files".into());
    }
    if std::process::Command::new("/bin/sh")
        .args(["-c", "true"])
        .stdin(std::process::Stdio::piped())
        .status()
        .is_ok()
    {
        possible.push("processes".into());
    }
    possible
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_survive_the_boundary_and_map_to_documented_codes() {
        for (kind, code) in [
            (FailureKind::Unsupported, ErrorCode::BadRequest),
            (FailureKind::Malformed, ErrorCode::BadRequest),
            (FailureKind::Encrypted, ErrorCode::BadRequest),
            (FailureKind::Disabled, ErrorCode::BadRequest),
            (FailureKind::TooLarge, ErrorCode::PayloadTooLarge),
            (FailureKind::NoText, ErrorCode::Unprocessable),
            (FailureKind::Crashed, ErrorCode::Unprocessable),
            (FailureKind::OcrUnavailable, ErrorCode::ServiceUnavailable),
            (FailureKind::TimedOut, ErrorCode::RequestTimeout),
            (FailureKind::Cancelled, ErrorCode::Conflict),
            (FailureKind::Busy, ErrorCode::ConcurrencyLimited),
            (FailureKind::Internal, ErrorCode::Internal),
        ] {
            let json =
                serde_json::to_string(&Response::Failed(ParseFailure::new(kind, "why"))).unwrap();
            let Response::Failed(back) = serde_json::from_str(&json).unwrap() else {
                panic!("not a failure: {json}");
            };
            assert_eq!(back.kind, kind);
            assert_eq!(FcError::from(back).code, code, "{kind:?}");
        }
    }
}
