//! Errors for LLM-backed work, and their mapping onto the shared [`FcError`] taxonomy.
//!
//! Messages never contain page content: upstream bodies are truncated to a short excerpt and
//! schema-validation failures are reported with masked instance values, so an error is safe to
//! log for a zero-data-retention request.

use fc_core::{ErrorCode, FcError};

/// Longest upstream error excerpt kept in an error message.
const EXCERPT_CHARS: usize = 200;

/// Everything that can go wrong in an LLM-backed operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    /// LLM features are not configured (`llm.enabled = false`, or no model set).
    #[error("LLM features are disabled: {0}")]
    Disabled(String),
    /// The LLM configuration is unusable (bad base URL, unknown role).
    #[error("invalid LLM configuration: {0}")]
    Config(String),
    /// The endpoint could not be reached.
    #[error("LLM endpoint is unreachable: {0}")]
    Unavailable(String),
    /// The endpoint did not answer in time, or the operation's inference deadline passed.
    #[error("LLM request timed out: {0}")]
    Timeout(String),
    /// The endpoint answered with a non-success status.
    #[error("LLM endpoint returned HTTP {status}: {message}")]
    Http {
        /// Upstream status code.
        status: u16,
        /// Truncated upstream message.
        message: String,
    },
    /// The endpoint rejected a request because of its `response_format`. The structured-output
    /// layer falls back to prompt constraints when it sees this.
    #[error("LLM endpoint rejected response_format (HTTP {status}): {message}")]
    ResponseFormatUnsupported {
        /// Upstream status code.
        status: u16,
        /// Truncated upstream message.
        message: String,
    },
    /// The endpoint answered 2xx with a body that is not a chat-completions/embeddings result.
    #[error("LLM endpoint returned a malformed response: {0}")]
    MalformedResponse(String),
    /// The model's output could not be parsed or validated, even after the allowed repairs.
    #[error("model output did not conform after {attempts} attempt(s): {reason}")]
    NonConforming {
        /// Model calls made (first try plus repairs).
        attempts: u32,
        /// What was wrong with the last output (no instance values).
        reason: String,
    },
    /// The caller's JSON Schema is invalid or uses a forbidden `$ref`.
    #[error("invalid JSON schema: {0}")]
    InvalidSchema(String),
    /// The caller's request is invalid for this operation.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// An LLM work budget (chunks, output tokens, inference time) would be exceeded.
    #[error("LLM budget exceeded: {0}")]
    Budget(String),
    /// A zero-data-retention request selected an endpoint without ZDR approval.
    #[error("zero-data-retention request rejected: {0}")]
    ZdrNotApproved(String),
}

impl LlmError {
    /// Whether retrying the same request later could succeed.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Unavailable(_) | Self::Timeout(_) => true,
            Self::Http { status, .. } => *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

/// Shorten an upstream message for an error, on a character boundary.
pub(crate) fn excerpt(text: &str) -> String {
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(EXCERPT_CHARS).collect();
    if trimmed.chars().count() > EXCERPT_CHARS {
        out.push('…');
    }
    out
}

impl From<LlmError> for FcError {
    fn from(error: LlmError) -> Self {
        let message = error.to_string();
        match error {
            LlmError::Disabled(_) => FcError::unavailable(
                "the LLM endpoint",
                "set `llm.enabled = true` and `llm.model` in ferrocrawl.toml",
            ),
            LlmError::Config(_) => FcError::new(ErrorCode::ServiceUnavailable, message),
            LlmError::Unavailable(_) => FcError::new(ErrorCode::ServiceUnavailable, message),
            LlmError::Timeout(_) => FcError::new(ErrorCode::GatewayTimeout, message),
            LlmError::Http { .. }
            | LlmError::ResponseFormatUnsupported { .. }
            | LlmError::MalformedResponse(_) => FcError::new(ErrorCode::BadGateway, message),
            // The documented 422 covers both an invalid schema and a non-conforming result.
            LlmError::NonConforming { .. } | LlmError::InvalidSchema(_) => {
                FcError::new(ErrorCode::Unprocessable, message)
            }
            LlmError::InvalidRequest(_) => FcError::bad_request(message),
            LlmError::Budget(_) => FcError::new(ErrorCode::PayloadTooLarge, message),
            LlmError::ZdrNotApproved(_) => FcError::bad_request(message)
                .with_details(serde_json::json!({ "code": "zdr_endpoint_not_approved" })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_onto_the_shared_taxonomy() {
        let cases = [
            (LlmError::Disabled("off".into()), 503),
            (LlmError::Unavailable("refused".into()), 503),
            (LlmError::Timeout("30s".into()), 504),
            (
                LlmError::Http {
                    status: 500,
                    message: "boom".into(),
                },
                502,
            ),
            (LlmError::MalformedResponse("no choices".into()), 502),
            (
                LlmError::NonConforming {
                    attempts: 2,
                    reason: "not JSON".into(),
                },
                422,
            ),
            (LlmError::InvalidSchema("remote $ref".into()), 422),
            (LlmError::InvalidRequest("question too long".into()), 400),
            (LlmError::Budget("too many chunks".into()), 413),
            (LlmError::ZdrNotApproved("llm".into()), 400),
        ];
        for (error, status) in cases {
            let fc: FcError = error.clone().into();
            assert_eq!(fc.code.http_status(), status, "{error:?}");
        }
    }

    #[test]
    fn retryability_and_excerpts() {
        assert!(LlmError::Timeout("t".into()).retryable());
        assert!(
            LlmError::Http {
                status: 429,
                message: String::new()
            }
            .retryable()
        );
        assert!(
            !LlmError::Http {
                status: 400,
                message: String::new()
            }
            .retryable()
        );
        let long = "é".repeat(500);
        let short = excerpt(&long);
        assert_eq!(short.chars().count(), EXCERPT_CHARS + 1);
        assert_eq!(excerpt("  ok  "), "ok");
    }
}
