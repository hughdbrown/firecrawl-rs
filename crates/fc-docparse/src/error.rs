//! Parse errors and their mapping onto the shared error taxonomy.

use fc_core::error::{ErrorCode, FcError};

use crate::ocr::OcrError;

/// Why a document could not be parsed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    /// The bytes are not one of the supported formats (see [`crate::supported_formats`]).
    #[error("unsupported or unrecognized file format: {detail}")]
    UnsupportedFormat {
        /// What was looked at (file name, content type) and why it did not match.
        detail: String,
    },
    /// The input is larger than [`crate::ParseLimits::max_input_bytes`].
    #[error("the file is {size} bytes; the limit is {limit} bytes")]
    InputTooLarge {
        /// Actual size in bytes.
        size: u64,
        /// Configured limit in bytes.
        limit: u64,
    },
    /// A resource budget was exceeded while parsing (expanded archive size, archive entry
    /// count, image pixels, spreadsheet cells, nesting depth).
    #[error("{what} exceeds the configured limit of {limit}")]
    LimitExceeded {
        /// The bounded quantity.
        what: &'static str,
        /// Configured limit.
        limit: u64,
    },
    /// The file is recognized but structurally invalid.
    #[error("the {format} file is malformed: {detail}")]
    Malformed {
        /// Short format name (`pdf`, `docx`, ...).
        format: &'static str,
        /// What was wrong.
        detail: String,
    },
    /// The file is encrypted or password-protected.
    #[error("the {format} file is encrypted or password-protected")]
    Encrypted {
        /// Short format name.
        format: &'static str,
    },
    /// The request's `parsers` option disables the parser this file needs. The caller returns
    /// the raw bytes instead (Firecrawl returns the PDF as base64 for `parsers: []`).
    #[error("the `{0}` parser is disabled by the `parsers` option")]
    ParserDisabled(&'static str),
    /// `mode: "fast"` was requested but the document has no embedded text.
    #[error("no extractable text: {0}")]
    NoText(String),
    /// The document needs OCR and no OCR engine is configured.
    #[error("OCR is required but not available: {0}")]
    OcrUnavailable(String),
    /// The OCR engine failed.
    #[error("OCR failed: {0}")]
    Ocr(#[from] OcrError),
    /// The cancellation flag in [`crate::ParseOptions`] was raised.
    #[error("parsing was cancelled")]
    Cancelled,
    /// Reading the input file failed.
    #[error("could not read the input file {path}: {source}")]
    Io {
        /// Path that was read.
        path: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

impl ParseError {
    pub(crate) fn malformed(format: &'static str, detail: impl Into<String>) -> Self {
        Self::Malformed {
            format,
            detail: detail.into(),
        }
    }
}

impl From<ParseError> for FcError {
    /// Map onto the wire taxonomy. Messages stay safe for API callers: the temp-file path of an
    /// I/O failure is not included.
    fn from(err: ParseError) -> Self {
        let code = match &err {
            ParseError::UnsupportedFormat { .. }
            | ParseError::Malformed { .. }
            | ParseError::Encrypted { .. }
            | ParseError::ParserDisabled(_) => ErrorCode::BadRequest,
            ParseError::InputTooLarge { .. } | ParseError::LimitExceeded { .. } => {
                ErrorCode::PayloadTooLarge
            }
            ParseError::NoText(_) => ErrorCode::Unprocessable,
            ParseError::OcrUnavailable(_) => ErrorCode::ServiceUnavailable,
            ParseError::Cancelled => ErrorCode::RequestTimeout,
            ParseError::Ocr(_) | ParseError::Io { .. } => ErrorCode::Internal,
        };
        let message = match &err {
            ParseError::Io { .. } => "could not read the uploaded file".to_owned(),
            ParseError::OcrUnavailable(why) => {
                format!("OCR is required but not available: {why} (run `ferrocrawl doctor`)")
            }
            other => other.to_string(),
        };
        FcError::new(code, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_to_wire_codes_without_leaking_paths() {
        let too_big: FcError = ParseError::InputTooLarge { size: 9, limit: 1 }.into();
        assert_eq!(too_big.code, ErrorCode::PayloadTooLarge);
        let io: FcError = ParseError::Io {
            path: "/tmp/secret-upload".into(),
            source: std::io::Error::other("boom"),
        }
        .into();
        assert_eq!(io.code, ErrorCode::Internal);
        assert!(!io.message.contains("secret-upload"));
        let ocr: FcError = ParseError::OcrUnavailable("no engine".into()).into();
        assert_eq!(ocr.code, ErrorCode::ServiceUnavailable);
        let fast: FcError = ParseError::NoText("scanned".into()).into();
        assert_eq!(fast.code, ErrorCode::Unprocessable);
    }
}
