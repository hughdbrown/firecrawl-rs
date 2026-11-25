//! Error taxonomy shared by every crate.
//!
//! [`ErrorCode`] mirrors the documented Firecrawl error codes (see `spec/raw/errors.mdx`,
//! materialized by `cargo xtask fetch-spec`, and `docs/API_COMPAT.md`) plus a few ferrocrawl
//! extension codes, each with its HTTP status and retryability. The wire adapter renders
//! `{ "success": false, "error": ..., "code": ... }`.

use serde_json::Value;

/// Stable, machine-readable error classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// 400: request body failed validation.
    BadRequest,
    /// 400: the `url` is missing, malformed or uses an unsupported scheme.
    InvalidUrl,
    /// 400: the search category no longer exists (`github`).
    CategoryRemoved,
    /// 401: API key missing, malformed or unknown.
    Unauthorized,
    /// 403: the key may not use this endpoint or feature.
    Forbidden,
    /// 403: `checkPromptInjection` detected an injection attempt.
    PromptInjectionDetected,
    /// 403: the site cannot be scraped (policy).
    UnsupportedSite,
    /// 403 (ferrocrawl): the destination is blocked by the egress policy (SSRF guard).
    UrlBlocked,
    /// 403 (ferrocrawl): robots.txt disallows the URL for our user agent.
    RobotsBlocked,
    /// 403 (ferrocrawl): the active security profile forbids the requested option.
    ProfileForbidden,
    /// 404: job, resource or path not found (also used for foreign IDs).
    NotFound,
    /// 404: `lockdown` cache miss.
    LockdownCacheMiss,
    /// 404: `minAge` found no cached data.
    NoCachedData,
    /// 408: page load exceeded `timeout`.
    RequestTimeout,
    /// 409: state conflict.
    Conflict,
    /// 410: resource expired (e.g. pagination cursor or ZDR result).
    Gone,
    /// 413: request body too large.
    PayloadTooLarge,
    /// 415 (ferrocrawl): the body's content type is not one the endpoint takes.
    UnsupportedMediaType,
    /// 422: invalid schema or non-conforming model output.
    Unprocessable,
    /// 429: rate limit exceeded.
    RateLimited,
    /// 429: concurrency/budget limit reached.
    ConcurrencyLimited,
    /// 500: unhandled failure.
    Internal,
    /// 501 (ferrocrawl): known feature not implemented yet. Never a silent no-op.
    FeatureNotImplemented,
    /// 502: upstream returned an invalid response.
    BadGateway,
    /// 503: a required local component (browser, LLM, search) is unavailable or disabled.
    ServiceUnavailable,
    /// 504: upstream timed out.
    GatewayTimeout,
    /// 502 (ferrocrawl): browser actions may have run, but the outcome is unknown (§2.15.5).
    ActionOutcomeUnknown,
    /// 503 (ferrocrawl): no enforced egress boundary is available for the browser (M0b).
    BrowserEgressUnavailable,
    /// 503 (ferrocrawl): no sandbox is available for interact code (§1.6, M12).
    SandboxUnavailable,
}

impl ErrorCode {
    /// HTTP status code for this error.
    #[must_use]
    pub fn http_status(self) -> u16 {
        use ErrorCode::*;
        match self {
            BadRequest | InvalidUrl | CategoryRemoved => 400,
            Unauthorized => 401,
            Forbidden
            | PromptInjectionDetected
            | UnsupportedSite
            | UrlBlocked
            | RobotsBlocked
            | ProfileForbidden => 403,
            NotFound | LockdownCacheMiss | NoCachedData => 404,
            RequestTimeout => 408,
            Conflict => 409,
            Gone => 410,
            PayloadTooLarge => 413,
            UnsupportedMediaType => 415,
            Unprocessable => 422,
            RateLimited | ConcurrencyLimited => 429,
            Internal => 500,
            FeatureNotImplemented => 501,
            BadGateway | ActionOutcomeUnknown => 502,
            ServiceUnavailable | BrowserEgressUnavailable | SandboxUnavailable => 503,
            GatewayTimeout => 504,
        }
    }

    /// Wire code string. Firecrawl codes are used verbatim where documented.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        use ErrorCode::*;
        match self {
            BadRequest => "BAD_REQUEST",
            InvalidUrl => "INVALID_URL",
            CategoryRemoved => "CATEGORY_REMOVED",
            Unauthorized => "UNAUTHORIZED",
            Forbidden => "FORBIDDEN",
            PromptInjectionDetected => "SCRAPE_PROMPT_INJECTION_DETECTED",
            UnsupportedSite => "UNSUPPORTED_SITE",
            UrlBlocked => "URL_BLOCKED",
            RobotsBlocked => "ROBOTS_BLOCKED",
            ProfileForbidden => "SECURITY_PROFILE_FORBIDDEN",
            NotFound => "NOT_FOUND",
            LockdownCacheMiss => "SCRAPE_LOCKDOWN_CACHE_MISS",
            NoCachedData => "SCRAPE_NO_CACHED_DATA",
            RequestTimeout => "SCRAPE_TIMEOUT",
            Conflict => "CONFLICT",
            Gone => "GONE",
            PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            UnsupportedMediaType => "UNSUPPORTED_MEDIA_TYPE",
            Unprocessable => "UNPROCESSABLE_ENTITY",
            RateLimited => "RATE_LIMIT_EXCEEDED",
            ConcurrencyLimited => "CONCURRENCY_LIMIT_REACHED",
            Internal => "INTERNAL_SERVER_ERROR",
            FeatureNotImplemented => "FEATURE_NOT_IMPLEMENTED",
            BadGateway => "BAD_GATEWAY",
            ActionOutcomeUnknown => "ACTION_OUTCOME_UNKNOWN",
            ServiceUnavailable => "SERVICE_UNAVAILABLE",
            GatewayTimeout => "GATEWAY_TIMEOUT",
            BrowserEgressUnavailable => "BROWSER_EGRESS_UNAVAILABLE",
            SandboxUnavailable => "SANDBOX_UNAVAILABLE",
        }
    }

    /// Whether a client may retry with backoff.
    #[must_use]
    pub fn retryable(self) -> bool {
        use ErrorCode::*;
        matches!(
            self,
            RequestTimeout
                | RateLimited
                | ConcurrencyLimited
                | Internal
                | BadGateway
                | ServiceUnavailable
                | GatewayTimeout
        )
    }
}

/// An error with a stable code, a human-readable message and optional structured details.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct FcError {
    /// Error class.
    pub code: ErrorCode,
    /// Human-readable message; safe to show to API callers (no internal error chains).
    pub message: String,
    /// Optional structured details (e.g. per-field validation errors).
    pub details: Option<Value>,
}

impl FcError {
    /// Build an error with a code and message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Attach structured details.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// 400 validation error.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    /// 404 not found (also returned for resources owned by another principal).
    pub fn not_found(what: &str) -> Self {
        Self::new(ErrorCode::NotFound, format!("{what} not found"))
    }

    /// 501 for a known-but-unbuilt feature; names the field so it is never a silent no-op.
    pub fn not_implemented(feature: &str) -> Self {
        Self::new(
            ErrorCode::FeatureNotImplemented,
            format!("`{feature}` is not implemented in this ferrocrawl build"),
        )
        .with_details(serde_json::json!({ "feature": feature }))
    }

    /// 503 for a disabled or missing local dependency.
    pub fn unavailable(component: &str, hint: &str) -> Self {
        Self::new(
            ErrorCode::ServiceUnavailable,
            format!("{component} is not available: {hint} (run `ferrocrawl doctor`)"),
        )
    }

    /// 500 with a generic message; the caller must log the internal cause separately.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

/// Result alias using [`FcError`].
pub type FcResult<T> = Result<T, FcError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_codes_and_statuses() {
        assert_eq!(
            ErrorCode::PromptInjectionDetected.as_str(),
            "SCRAPE_PROMPT_INJECTION_DETECTED"
        );
        assert_eq!(ErrorCode::PromptInjectionDetected.http_status(), 403);
        assert_eq!(
            ErrorCode::LockdownCacheMiss.as_str(),
            "SCRAPE_LOCKDOWN_CACHE_MISS"
        );
        assert_eq!(ErrorCode::LockdownCacheMiss.http_status(), 404);
        assert_eq!(ErrorCode::NoCachedData.http_status(), 404);
        assert!(ErrorCode::RateLimited.retryable());
        assert!(!ErrorCode::InvalidUrl.retryable());
        assert_eq!(ErrorCode::FeatureNotImplemented.http_status(), 501);
    }

    #[test]
    fn not_implemented_names_feature() {
        let err = FcError::not_implemented("formats.branding");
        assert!(err.message.contains("formats.branding"));
        assert_eq!(
            err.details,
            Some(serde_json::json!({"feature": "formats.branding"}))
        );
    }
}
