//! `PoliteClient`: a [`ServiceClient`] for shared public APIs. Paced, bounded, cached, and
//! quiet for a while after the service says it is over its limit.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use fc_core::{FcResult, PrincipalId};
use futures::StreamExt;
use http::{HeaderMap, Method, StatusCode};
use tokio::time::Instant;
use url::Url;

use crate::{HostLimiter, ServiceClient};

/// How long to leave a service alone when it gave no usable `Retry-After`.
const DEFAULT_PAUSE: Duration = Duration::from_secs(30);
const MAX_PAUSE: Duration = Duration::from_secs(15 * 60);

/// Why an upstream call did not produce a response. The message is safe to show to callers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpstreamError {
    #[error("timed out")]
    Timeout,
    #[error("rate limited")]
    RateLimited,
    #[error("unauthorized")]
    Unauthorized,
    #[error("not found")]
    NotFound,
    #[error("answered HTTP {0}")]
    Status(u16),
    #[error("unreachable")]
    Unreachable,
    #[error("sent an oversized response")]
    TooLarge,
    #[error("sent an unreadable response")]
    Invalid,
}

/// A successful response.
#[derive(Debug, Clone)]
pub struct UpstreamBody {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl UpstreamBody {
    /// Parse the body as JSON.
    ///
    /// # Errors
    /// [`UpstreamError::Invalid`].
    pub fn json(&self) -> Result<serde_json::Value, UpstreamError> {
        serde_json::from_slice(&self.body).map_err(|_| UpstreamError::Invalid)
    }

    /// The body as UTF-8 text.
    ///
    /// # Errors
    /// [`UpstreamError::Invalid`].
    pub fn text(&self) -> Result<&str, UpstreamError> {
        std::str::from_utf8(&self.body).map_err(|_| UpstreamError::Invalid)
    }
}

/// Limits of a [`PoliteClient`].
#[derive(Debug, Clone)]
pub struct PoliteSettings {
    pub timeout: Duration,
    /// Minimum delay between request starts.
    pub interval: Duration,
    pub concurrency: usize,
    pub max_bytes: usize,
    pub cache_ttl: Duration,
    pub cache_entries: u64,
}

/// One API call.
#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    pub method: Method,
    pub url: Url,
    pub headers: Vec<(Cow<'static, str>, String)>,
    pub body: Option<Bytes>,
}

impl UpstreamRequest {
    #[must_use]
    pub fn get(url: Url) -> Self {
        Self {
            method: Method::GET,
            url,
            headers: Vec::new(),
            body: None,
        }
    }

    #[must_use]
    pub fn header(mut self, name: impl Into<Cow<'static, str>>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A paced, caching client of one operator-configured service. Cloning shares state.
#[derive(Debug, Clone)]
pub struct PoliteClient {
    service: ServiceClient,
    settings: PoliteSettings,
    limiter: HostLimiter,
    cache: Arc<ResponseCache>,
    paused_until: Arc<Mutex<Option<Instant>>>,
}

impl PoliteClient {
    /// Build for `base_url` (from configuration only).
    ///
    /// # Errors
    /// Invalid base URL or client construction failure.
    pub fn new(base_url: &str, user_agent: &str, settings: PoliteSettings) -> FcResult<Self> {
        Ok(Self {
            service: ServiceClient::new(base_url, user_agent, settings.timeout)?,
            limiter: HostLimiter::new(settings.concurrency),
            cache: Arc::new(ResponseCache::new(
                settings.cache_ttl,
                usize::try_from(settings.cache_entries).unwrap_or(usize::MAX),
            )),
            paused_until: Arc::default(),
            settings,
        })
    }

    /// The URL of `segments` under the base. Each segment is percent-encoded, so caller input
    /// can't leave its place in the path.
    ///
    /// # Errors
    /// [`UpstreamError::Invalid`] for an empty or dot segment.
    pub fn url(&self, segments: &[&str]) -> Result<Url, UpstreamError> {
        let mut url = self.service.base().clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|()| UpstreamError::Invalid)?;
            path.pop_if_empty();
            for s in segments {
                if s.is_empty() || matches!(*s, "." | "..") {
                    return Err(UpstreamError::Invalid);
                }
                path.push(s);
            }
        }
        Ok(url)
    }

    /// Send a GET, or answer it from the principal's cache partition.
    ///
    /// # Errors
    /// Any [`UpstreamError`].
    pub async fn get(
        &self,
        principal: &PrincipalId,
        url: Url,
    ) -> Result<UpstreamBody, UpstreamError> {
        self.send(principal, UpstreamRequest::get(url)).await
    }

    /// Send a request, or answer it from the principal's cache partition. Header values are not
    /// part of the cache key: they are operator credentials or fixed `Accept` values, and the
    /// key includes every `Accept`.
    ///
    /// # Errors
    /// Any [`UpstreamError`].
    pub async fn send(
        &self,
        principal: &PrincipalId,
        request: UpstreamRequest,
    ) -> Result<UpstreamBody, UpstreamError> {
        if request.url.origin() != self.service.base().origin() {
            return Err(UpstreamError::Invalid);
        }
        let accept = request
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("accept"))
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let key = format!(
            "{}\n{}\n{}\n{accept}\n{}",
            principal.as_str(),
            request.method,
            request.url,
            request
                .body
                .as_deref()
                .map(String::from_utf8_lossy)
                .unwrap_or_default()
        );
        if let Some(hit) = self.cache.get(&key) {
            return Ok(hit);
        }
        if self.is_paused() {
            return Err(UpstreamError::RateLimited);
        }
        let host = request.url.host_str().unwrap_or_default().to_string();
        let permit = self.limiter.acquire(&host, self.settings.interval);
        let _permit = tokio::time::timeout(self.settings.timeout, permit)
            .await
            .map_err(|_| UpstreamError::Timeout)?;
        // A request that was queued while another one hit the limit must not be sent either.
        if self.is_paused() {
            return Err(UpstreamError::RateLimited);
        }
        let response = tokio::time::timeout(self.settings.timeout, self.exchange(request))
            .await
            .map_err(|_| UpstreamError::Timeout)??;
        self.cache.put(key, response.clone());
        Ok(response)
    }

    async fn exchange(&self, request: UpstreamRequest) -> Result<UpstreamBody, UpstreamError> {
        let mut builder = self
            .service
            .http()
            .request(request.method, request.url.clone());
        for (name, value) in request.headers {
            builder = builder.header(name.as_ref(), value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().await.map_err(|e| {
            let timed_out = e.is_timeout();
            // The URL can carry an operator key, so it is dropped from the log.
            tracing::debug!(error = %e.without_url(), host = request.url.host_str(), "upstream");
            if timed_out {
                UpstreamError::Timeout
            } else {
                UpstreamError::Unreachable
            }
        })?;
        let status = response.status();
        let headers = response.headers().clone();
        if over_limit(status, &headers) {
            self.pause(retry_after(&headers));
            return Err(UpstreamError::RateLimited);
        }
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(UpstreamError::Unauthorized);
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => return Err(UpstreamError::NotFound),
            s if !s.is_success() => return Err(UpstreamError::Status(s.as_u16())),
            _ => {}
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                if e.is_timeout() {
                    UpstreamError::Timeout
                } else {
                    UpstreamError::Unreachable
                }
            })?;
            if body.len() + chunk.len() > self.settings.max_bytes {
                return Err(UpstreamError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(UpstreamBody {
            status: status.as_u16(),
            headers,
            body: body.into(),
        })
    }

    fn is_paused(&self) -> bool {
        self.paused_until
            .lock()
            .is_ok_and(|until| until.is_some_and(|t| t > Instant::now()))
    }

    fn pause(&self, duration: Duration) {
        if let Ok(mut until) = self.paused_until.lock() {
            *until = Some(Instant::now() + duration.min(MAX_PAUSE));
        }
    }
}

/// `429`, `503` with `Retry-After`, and GitHub's `403` with an exhausted quota.
fn over_limit(status: StatusCode, headers: &HeaderMap) -> bool {
    match status {
        StatusCode::TOO_MANY_REQUESTS => true,
        StatusCode::SERVICE_UNAVAILABLE => headers.contains_key(http::header::RETRY_AFTER),
        StatusCode::FORBIDDEN => {
            headers.contains_key(http::header::RETRY_AFTER)
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|v| v.as_bytes() == b"0")
        }
        _ => false,
    }
}

fn retry_after(headers: &HeaderMap) -> Duration {
    headers
        .get(http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_PAUSE, Duration::from_secs)
}

/// A bounded cache with one lifetime for all entries. Eviction is oldest-first.
#[derive(Debug)]
struct ResponseCache {
    ttl: Duration,
    max: usize,
    entries: Mutex<HashMap<String, (Instant, UpstreamBody)>>,
}

impl ResponseCache {
    fn new(ttl: Duration, max: usize) -> Self {
        Self {
            ttl,
            max,
            entries: Mutex::default(),
        }
    }

    fn get(&self, key: &str) -> Option<UpstreamBody> {
        let mut entries = self.entries.lock().ok()?;
        match entries.get(key) {
            Some((at, body)) if at.elapsed() < self.ttl => Some(body.clone()),
            Some(_) => {
                entries.remove(key);
                None
            }
            None => None,
        }
    }

    fn put(&self, key: String, body: UpstreamBody) {
        if self.max == 0 || self.ttl.is_zero() {
            return;
        }
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= self.max {
            entries.retain(|_, (at, _)| at.elapsed() < self.ttl);
        }
        while entries.len() >= self.max {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(key, (Instant::now(), body));
    }
}
