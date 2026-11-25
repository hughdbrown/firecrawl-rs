//! The REST API as the MCP tools and the CLI see it.
//!
//! Every tool and every CLI command becomes one or more [`ApiRequest`]s against the pinned REST
//! operations, sent through an [`ApiBackend`]: over HTTP to a running server, or straight into
//! the in-process router. Nothing here knows which, so a tool works as soon as its endpoint does.

use std::time::Duration;

use bytes::Bytes;
use http::Method;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};

/// Everything except RFC 3986 unreserved characters.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// The error code of an endpoint or option that this build does not serve.
pub const NOT_IMPLEMENTED: &str = "FEATURE_NOT_IMPLEMENTED";

/// One call to the REST API.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: Method,
    /// Absolute path with its query, such as `/v2/crawl/ID?skip=10`.
    pub path: String,
    pub content_type: Option<String>,
    pub headers: Vec<(&'static str, String)>,
    pub body: Bytes,
    /// The caller's own API key, when one was presented (streamable HTTP transport).
    pub bearer: Option<String>,
}

impl ApiRequest {
    fn new(method: Method, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            content_type: None,
            headers: Vec::new(),
            body: Bytes::new(),
            bearer: None,
        }
    }

    /// `GET path`.
    #[must_use]
    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::GET, path)
    }

    /// `DELETE path`.
    #[must_use]
    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::DELETE, path)
    }

    /// `OPTIONS path`: asks whether a route exists, with no side effects.
    #[must_use]
    pub fn options(path: impl Into<String>) -> Self {
        Self::new(Method::OPTIONS, path)
    }

    /// `POST path` without a body.
    #[must_use]
    pub fn post_empty(path: impl Into<String>) -> Self {
        Self::new(Method::POST, path)
    }

    /// `POST path` with a JSON body.
    #[must_use]
    pub fn post(path: impl Into<String>, body: &Value) -> Self {
        Self::with_json(Method::POST, path, body)
    }

    /// `method path` with a JSON body.
    #[must_use]
    pub fn with_json(method: Method, path: impl Into<String>, body: &Value) -> Self {
        Self {
            content_type: Some("application/json".into()),
            body: Bytes::from(body.to_string()),
            ..Self::new(method, path)
        }
    }

    /// `POST path` with one uploaded file and a JSON `options` part (the parse endpoint).
    #[must_use]
    pub fn upload(
        path: impl Into<String>,
        filename: &str,
        file_type: &str,
        file: &[u8],
        options: &Value,
    ) -> Self {
        // A random 128-bit boundary can't occur in the content except by chance.
        let boundary = format!("ferrocrawl-{}", uuid::Uuid::new_v4().simple());
        // Quotes and line breaks would end the header parameter.
        let name: String = filename
            .chars()
            .map(|c| if c == '"' || c.is_control() { '_' } else { c })
            .collect();
        let mut body = Vec::with_capacity(file.len() + 1024);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"{name}\"\r\nContent-Type: {file_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(file);
        body.extend_from_slice(
            format!(
                "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"options\"\r\n\r\n\
                 {options}\r\n--{boundary}--\r\n"
            )
            .as_bytes(),
        );
        Self {
            content_type: Some(format!("multipart/form-data; boundary={boundary}")),
            body: Bytes::from(body),
            ..Self::new(Method::POST, path)
        }
    }

    /// Add a request header.
    #[must_use]
    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    /// Send the request as the holder of `bearer`.
    #[must_use]
    pub fn as_caller(mut self, bearer: Option<&str>) -> Self {
        self.bearer = bearer.map(str::to_string);
        self
    }
}

/// What the API answered.
#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Bytes,
}

impl ApiResponse {
    /// A JSON response (tests and fakes).
    #[must_use]
    pub fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            retry_after: None,
            body: Bytes::from(body.to_string()),
        }
    }

    /// The body as JSON, or `null` when it is not JSON.
    #[must_use]
    pub fn value(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The JSON body of a successful call.
    ///
    /// # Errors
    /// A status outside 2xx, `success: false`, or a body that is not JSON.
    pub fn into_result(self) -> Result<Value, ApiFailure> {
        let ok = (200..300).contains(&self.status);
        if ok && self.body.is_empty() {
            return Ok(json!({ "success": true }));
        }
        let body = self.value();
        let refused = body.get("success") == Some(&Value::Bool(false));
        if ok && !refused && !body.is_null() {
            return Ok(body);
        }
        let message = ["error", "message"]
            .iter()
            .find_map(|key| body.get(*key))
            .map(|m| match m {
                Value::String(s) => s.clone(),
                other => other
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or_else(|| other.to_string(), str::to_string),
            })
            .unwrap_or_else(|| format!("the API answered HTTP {} without JSON", self.status));
        Err(ApiFailure {
            status: Some(self.status),
            code: body.get("code").and_then(Value::as_str).map(str::to_string),
            message,
            retry_after: self.retry_after,
            body: (!body.is_null()).then(|| Box::new(body)),
        })
    }
}

/// A failed call.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiFailure {
    /// `None` when no response arrived.
    pub status: Option<u16>,
    pub code: Option<String>,
    pub message: String,
    pub retry_after: Option<Duration>,
    pub body: Option<Box<Value>>,
}

impl ApiFailure {
    /// The API could not be reached.
    #[must_use]
    pub fn unreachable(message: impl Into<String>) -> Self {
        Self {
            status: None,
            code: None,
            message: message.into(),
            retry_after: None,
            body: None,
        }
    }

    /// Whether the endpoint or option does not exist in this build.
    #[must_use]
    pub fn is_not_implemented(&self) -> bool {
        self.status == Some(501) || self.code.as_deref() == Some(NOT_IMPLEMENTED)
    }

    /// Whether the same call may succeed later.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self.status {
            None => true,
            Some(429 | 408 | 500 | 502 | 503 | 504) => true,
            Some(_) => false,
        }
    }

    /// `[CODE] message`, or just the message.
    #[must_use]
    pub fn describe(&self) -> String {
        match &self.code {
            Some(code) => format!("[{code}] {}", self.message),
            None => self.message.clone(),
        }
    }
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

impl std::error::Error for ApiFailure {}

/// Sends requests to the API.
#[async_trait::async_trait]
pub trait ApiBackend: Send + Sync + std::fmt::Debug {
    /// Send one request and read the whole response. Dropping the future abandons the request.
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiFailure>;

    /// Whether unavailable endpoints are worth probing for (false for the hosted service).
    fn probes(&self) -> bool {
        true
    }

    /// Send and require success.
    async fn json(&self, request: ApiRequest) -> Result<Value, ApiFailure> {
        self.send(request).await?.into_result()
    }
}

/// Percent-encode one path segment.
///
/// # Errors
/// An empty or dot segment, which URL parsers would treat as navigation.
pub fn segment(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw == "." || raw == ".." {
        return Err(format!("`{raw}` is not a valid ID"));
    }
    Ok(utf8_percent_encode(raw, SEGMENT).to_string())
}

/// A query string builder that skips empty values.
#[derive(Debug, Default)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// Add `key` for a JSON string, number or boolean; once per element of an array.
    #[must_use]
    pub fn add(mut self, key: &str, value: Option<&Value>) -> Self {
        match value {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    self = self.add(key, Some(item));
                }
            }
            Some(Value::String(s)) if s.is_empty() => {}
            Some(Value::String(s)) => self.0.push((key.into(), s.clone())),
            Some(other) => self.0.push((key.into(), other.to_string())),
        }
        self
    }

    /// Append to `path`.
    #[must_use]
    pub fn on(self, path: &str) -> String {
        if self.0.is_empty() {
            return path.to_string();
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(self.0)
            .finish();
        format!("{path}?{query}")
    }
}

/// Copy `map` without nulls, blank strings and empty collections.
#[must_use]
pub fn without_empty(map: Map<String, Value>) -> Map<String, Value> {
    map.into_iter()
        .filter(|(_, v)| match v {
            Value::Null => false,
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            _ => true,
        })
        .collect()
}

/// The path and query of a `next` URL, if it points into `prefix`. The origin is ignored: the
/// request always goes to the configured API, wherever the server believes it lives.
#[must_use]
pub fn next_path(next: &str, prefix: &str) -> Option<String> {
    let path = match url::Url::parse(next) {
        Ok(url) => match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        },
        Err(_) => next.to_string(),
    };
    let rest = path.strip_prefix(prefix)?;
    (rest.is_empty() || rest.starts_with(['?', '/'])).then_some(path)
}

/// Where a paged job lives and how it ended up.
pub const TERMINAL: &[&str] = &["completed", "failed", "cancelled"];

/// Collect every page of a job status response into one `data` array.
///
/// # Errors
/// A page that can't be read.
pub async fn collect_pages(
    backend: &dyn ApiBackend,
    bearer: Option<&str>,
    path: &str,
    id: &str,
    first: Value,
) -> Result<Value, ApiFailure> {
    let mut docs = match first.get("data") {
        Some(Value::Array(docs)) => docs.clone(),
        _ => Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    let mut next = first
        .get("next")
        .and_then(Value::as_str)
        .map(str::to_string);
    while let Some(target) = next.as_deref().and_then(|n| next_path(n, path)) {
        // A server that repeats a cursor must not loop us forever.
        if !seen.insert(target.clone()) {
            break;
        }
        let page = backend
            .json(ApiRequest::get(target).as_caller(bearer))
            .await?;
        if let Some(Value::Array(more)) = page.get("data") {
            docs.extend(more.iter().cloned());
        }
        next = page.get("next").and_then(Value::as_str).map(str::to_string);
    }
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    for key in ["status", "completed", "total", "creditsUsed", "expiresAt"] {
        if let Some(value) = first.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    out.insert("next".into(), Value::Null);
    if let Some(warning) = first.get("warning") {
        out.insert("warning".into(), warning.clone());
    }
    out.insert("data".into(), Value::Array(docs));
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_never_navigate() {
        assert_eq!(segment("a/b?c").unwrap(), "a%2Fb%3Fc");
        assert_eq!(segment("doi:10.1/x").unwrap(), "doi%3A10.1%2Fx");
        assert_eq!(segment("0197-ab_c.~").unwrap(), "0197-ab_c.~");
        for bad in ["", ".", ".."] {
            assert!(segment(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn next_links_stay_inside_their_job_on_the_configured_api() {
        let prefix = "/v2/crawl/abc";
        assert_eq!(
            next_path("https://elsewhere.test/v2/crawl/abc?skip=5", prefix).as_deref(),
            Some("/v2/crawl/abc?skip=5")
        );
        assert_eq!(
            next_path("/v2/crawl/abc?skip=5", prefix).as_deref(),
            Some("/v2/crawl/abc?skip=5")
        );
        assert_eq!(next_path("http://h/v2/crawl/abcdef?skip=5", prefix), None);
        assert_eq!(next_path("http://h/v2/team/credit-usage", prefix), None);
    }

    #[test]
    fn failures_carry_code_status_and_message() {
        let failure = ApiResponse::json(
            403,
            &json!({"success": false, "code": "URL_BLOCKED", "error": "no"}),
        )
        .into_result()
        .unwrap_err();
        assert_eq!(failure.describe(), "[URL_BLOCKED] no");
        assert!(!failure.retryable() && !failure.is_not_implemented());
        // A 200 that says it failed is a failure.
        let failure = ApiResponse::json(200, &json!({"success": false, "error": {"message": "x"}}))
            .into_result()
            .unwrap_err();
        assert_eq!(failure.message, "x");
        let html = ApiResponse {
            status: 502,
            retry_after: None,
            body: Bytes::from_static(b"<html>"),
        };
        assert!(html.into_result().unwrap_err().message.contains("502"));
        let gone = ApiResponse::json(
            501,
            &json!({"success": false, "code": NOT_IMPLEMENTED, "error": "later"}),
        );
        assert!(gone.into_result().unwrap_err().is_not_implemented());
    }

    #[test]
    fn uploads_carry_the_file_and_options_and_cannot_break_their_headers() {
        let request = ApiRequest::upload(
            "/v2/parse",
            "a\"\r\nX-Evil: 1.pdf",
            "application/pdf",
            b"%PDF\r\n--x",
            &json!({"formats": ["markdown"]}),
        );
        let body = String::from_utf8(request.body.to_vec()).unwrap();
        assert!(
            body.contains("filename=\"a___X-Evil: 1.pdf\"\r\n"),
            "{body}"
        );
        assert!(
            body.contains("\r\n\r\n%PDF\r\n--x\r\n--ferrocrawl-"),
            "{body}"
        );
        assert!(body.contains("{\"formats\":[\"markdown\"]}"), "{body}");
        let boundary = request.content_type.unwrap();
        let boundary = boundary.split("boundary=").nth(1).unwrap();
        assert!(body.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn query_strings_skip_empty_values_and_repeat_arrays() {
        let path = Query::default()
            .add("q", Some(&json!("a b&c")))
            .add("none", None)
            .add("empty", Some(&json!("")))
            .add("k", Some(&json!(3)))
            .add("author", Some(&json!(["x", "y"])))
            .on("/v2/x");
        assert_eq!(path, "/v2/x?q=a+b%26c&k=3&author=x&author=y");
        assert_eq!(Query::default().on("/v2/x"), "/v2/x");
    }
}
