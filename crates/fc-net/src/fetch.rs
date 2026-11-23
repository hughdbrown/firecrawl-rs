//! `TargetFetcher`: fetches user-controlled URLs under the egress policy.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use fc_core::config::{Config, FetchConfig, ProxyConfig};
use fc_core::scrape::ProxyMode;
use fc_core::{ErrorCode, FcError, FcResult};
use fc_policy::EgressPolicy;
use fc_policy::egress::{check_request_headers, headers_for_redirect};
use futures::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::block::block_signal;
use crate::limiter::HostLimiter;
use crate::resolver::{DnsLookup, EgressDenied, GuardedResolver, ResolveError};

/// One fetch.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub url: Url,
    /// Caller-supplied headers (validated; they apply to the initial origin only).
    pub headers: BTreeMap<String, String>,
    pub user_agent: Option<String>,
    pub accept_language: Option<String>,
    pub proxy: ProxyMode,
    /// ISO country for country-tagged proxy pools.
    pub country: Option<String>,
    pub skip_tls_verification: bool,
    /// Overall page deadline (all redirect hops and the body).
    pub deadline: Duration,
    /// Politeness delay between request starts on the same host.
    pub host_delay: Duration,
    /// Body cap; defaults to `fetch.max_response_bytes`.
    pub max_bytes: Option<u64>,
    /// Keep the first `max_bytes` bytes of an oversized body instead of failing (e.g. the
    /// robots.txt fetch, where RFC 9309 §2.5 requires parsing the first 500 KiB of a larger
    /// file rather than discarding it).
    pub truncate_at_cap: bool,
}

impl FetchRequest {
    /// A plain GET with defaults.
    #[must_use]
    pub fn get(url: Url) -> Self {
        Self {
            url,
            headers: BTreeMap::new(),
            user_agent: None,
            accept_language: None,
            proxy: ProxyMode::Auto,
            country: None,
            skip_tls_verification: false,
            deadline: Duration::from_secs(60),
            host_delay: Duration::ZERO,
            max_bytes: None,
            truncate_at_cap: false,
        }
    }
}

/// A fetched response (body fully read and capped).
#[derive(Debug, Clone)]
pub struct FetchedResponse {
    /// Final URL after redirects.
    pub url: Url,
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// Every redirect target followed, in order.
    pub redirects: Vec<Url>,
    /// `direct`, the tier name (`basic` / `enhanced`), or `country:XX` when a country-tagged
    /// pool served the fetch.
    pub proxy_used: Cow<'static, str>,
    /// Human-readable warnings (e.g. requested proxy tier not configured).
    pub warnings: Vec<String>,
}

impl FetchedResponse {
    /// The `Content-Type` header, if present.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    proxy: Option<String>,
    insecure: bool,
}

#[derive(Debug)]
struct Inner {
    policy: Arc<EgressPolicy>,
    resolver: GuardedResolver,
    fetch: FetchConfig,
    proxies: ProxyConfig,
    clients: Mutex<HashMap<ClientKey, reqwest::Client>>,
    limiter: HostLimiter,
}

/// Fetcher for user-controlled URLs. Cheap to clone.
#[derive(Debug, Clone)]
pub struct TargetFetcher {
    inner: Arc<Inner>,
}

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

impl TargetFetcher {
    /// Build from configuration and a DNS lookup implementation.
    ///
    /// # Errors
    /// Invalid allowlist CIDRs.
    pub fn new(config: &Config, lookup: Arc<dyn DnsLookup>) -> FcResult<Self> {
        let policy = Arc::new(EgressPolicy::from_config(config)?);
        Ok(Self {
            inner: Arc::new(Inner {
                resolver: GuardedResolver::new(lookup, policy.clone()),
                policy,
                fetch: config.fetch.clone(),
                proxies: config.proxy.clone(),
                clients: Mutex::new(HashMap::new()),
                limiter: HostLimiter::new(config.fetch.per_host_concurrency),
            }),
        })
    }

    /// The egress policy in force.
    #[must_use]
    pub fn policy(&self) -> &EgressPolicy {
        &self.inner.policy
    }

    /// Pre-check a URL's host against the egress policy, including its DNS answer, without
    /// fetching. Used before handing a URL to the browser so callers get a precise
    /// `URL_BLOCKED`; the egress gateway still enforces on every connection.
    ///
    /// # Errors
    /// `URL_BLOCKED` when the URL or any resolved address is denied. A DNS failure is not an
    /// error here: the fetch itself will report it.
    pub async fn precheck(&self, url: &Url) -> FcResult<()> {
        self.inner.policy.check_url(url)?;
        if let Some(url::Host::Domain(name)) = url.host()
            && let Err(ResolveError::Denied(violation)) =
                self.inner.resolver.resolve_checked(name).await
        {
            return Err(violation.into());
        }
        Ok(())
    }

    /// The configured default user agent.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.inner.fetch.user_agent
    }

    fn client(&self, key: &ClientKey) -> FcResult<reqwest::Client> {
        let mut clients = self
            .inner
            .clients
            .lock()
            .map_err(|_| FcError::internal("client cache poisoned"))?;
        if let Some(c) = clients.get(key) {
            return Ok(c.clone());
        }
        let timeouts = &self.inner.fetch.timeouts_ms;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(timeouts.connect))
            .read_timeout(Duration::from_millis(timeouts.body_idle))
            .user_agent(self.inner.fetch.user_agent.clone())
            .tls_danger_accept_invalid_certs(key.insecure)
            .tls_danger_accept_invalid_hostnames(key.insecure);
        builder = match &key.proxy {
            // Direct: our guarded resolver chooses every connection address. Environment proxies
            // are ignored unless `fetch.use_env_proxy` is set.
            None => {
                let b = builder.dns_resolver(Arc::new(self.inner.resolver.clone()));
                if self.inner.fetch.use_env_proxy {
                    b
                } else {
                    b.no_proxy()
                }
            }
            // Proxied: HTTP(S), `socks5h` and `socks4a` proxies resolve the target themselves
            // (they are part of the trust boundary); targets are pre-validated before each
            // request is sent. `socks5://` and `socks4://` make reqwest resolve the *target*
            // locally and hand the proxy a resolved address — that lookup must go through
            // the guard too, or the address the tunnel uses would be chosen by an unchecked
            // resolver (§1.6: no second unchecked lookup). Note this also guards the dial to
            // a *named* proxy host, so such proxies must resolve to policy-allowed addresses
            // (add private ones to `target_allowlist_cidrs`); IP-literal proxies are dialed
            // directly, without the resolver.
            Some(proxy) => {
                let b =
                    builder
                        .no_proxy()
                        .proxy(reqwest::Proxy::all(proxy).map_err(|e| {
                            FcError::internal(format!("invalid proxy URL in config: {e}"))
                        })?);
                if proxy_resolves_target_locally(proxy) {
                    b.dns_resolver(Arc::new(self.inner.resolver.clone()))
                } else {
                    b
                }
            }
        };
        let client = builder
            .build()
            .map_err(|e| FcError::internal(format!("HTTP client: {e}")))?;
        clients.insert(key.clone(), client.clone());
        Ok(client)
    }

    /// The proxy pool for `tier`, preferring a country-tagged pool for `country` when one is
    /// configured. Returns the pool and the label naming what actually serves the request
    /// (`country:XX`, or the tier name).
    fn pool(&self, tier: &'static str, country: Option<&str>) -> (Vec<String>, Cow<'static, str>) {
        if let Some(country) = country
            && let Some(pool) = self.inner.proxies.by_country.get(country)
            && !pool.is_empty()
        {
            return (pool.clone(), Cow::Owned(format!("country:{country}")));
        }
        match tier {
            "enhanced" => (self.inner.proxies.enhanced.clone(), Cow::Borrowed(tier)),
            _ => (self.inner.proxies.basic.clone(), Cow::Borrowed(tier)),
        }
    }

    /// Fetch a URL, following redirects under the policy, with proxy-tier handling.
    ///
    /// # Errors
    /// Policy violations (`URL_BLOCKED`, `INVALID_URL`), timeouts, oversized bodies, network
    /// failures and cancellation.
    pub async fn fetch(
        &self,
        req: &FetchRequest,
        cancel: &CancellationToken,
    ) -> FcResult<FetchedResponse> {
        check_request_headers(&req.headers)?;
        let deadline = req.deadline;
        let work = self.fetch_with_tiers(req);
        tokio::select! {
            () = cancel.cancelled() => Err(FcError::new(ErrorCode::Conflict, "request cancelled")),
            result = tokio::time::timeout(deadline, work) => match result {
                Ok(r) => r,
                Err(_) => Err(FcError::new(
                    ErrorCode::RequestTimeout,
                    format!("Request timed out after {} ms", deadline.as_millis()),
                )),
            },
        }
    }

    async fn fetch_with_tiers(&self, req: &FetchRequest) -> FcResult<FetchedResponse> {
        let country = req.country.as_deref();
        let mut warnings = Vec::new();
        let first_tier: &'static str = match req.proxy {
            ProxyMode::Enhanced => "enhanced",
            ProxyMode::Basic | ProxyMode::Auto => "basic",
        };
        let (first_pool, first_label) = self.pool(first_tier, country);
        if matches!(req.proxy, ProxyMode::Basic | ProxyMode::Enhanced) && first_pool.is_empty() {
            warnings.push(format!(
                "proxy `{first_tier}` requested but no {first_tier} proxy tier is configured; fetched directly."
            ));
        }
        if let Some(c) =
            country.filter(|c| *c != "US" && !self.inner.proxies.by_country.contains_key(*c))
        {
            warnings.push(format!(
                "location.country `{c}` has no country-tagged proxy; only language/locale were applied."
            ));
        }
        let mut response = self
            .fetch_via(req, first_pool.first().cloned(), first_label)
            .await?;
        if req.proxy == ProxyMode::Auto {
            let server = response
                .headers
                .get(http::header::SERVER)
                .and_then(|v| v.to_str().ok());
            let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
            if let Some(reason) = block_signal(status, server, &response.body) {
                // Escalate unambiguously on the enhanced tier: `pool` prefers a country-tagged
                // pool for the first attempt too, so "escalating" to it would only re-send the
                // request through the proxy that was just blocked.
                if let Some(proxy) = self.inner.proxies.enhanced.first().cloned() {
                    tracing::info!(url = %req.url, reason, "block signal; retrying on enhanced proxy tier");
                    response = self
                        .fetch_via(req, Some(proxy), Cow::Borrowed("enhanced"))
                        .await?;
                } else {
                    warnings.push(format!(
                        "The page looks blocked ({reason}); no enhanced proxy tier is configured to retry with."
                    ));
                }
            }
        }
        response.warnings.splice(0..0, warnings);
        Ok(response)
    }

    async fn fetch_via(
        &self,
        req: &FetchRequest,
        proxy: Option<String>,
        label: Cow<'static, str>,
    ) -> FcResult<FetchedResponse> {
        let proxied = proxy.is_some();
        let client = self.client(&ClientKey {
            proxy,
            insecure: req.skip_tls_verification,
        })?;
        let timeouts = &self.inner.fetch.timeouts_ms;
        let max_bytes = req.max_bytes.unwrap_or(self.inner.fetch.max_response_bytes);
        let mut url = req.url.clone();
        let mut headers = req.headers.clone();
        let mut redirects = Vec::new();
        loop {
            self.inner.policy.check_url(&url)?;
            if proxied && let Some(Host::Domain(name)) = url.host() {
                self.inner
                    .resolver
                    .resolve_checked(name)
                    .await
                    .map_err(resolve_error)?;
            }
            let host = url.host_str().unwrap_or_default().to_string();
            let _permit = self.inner.limiter.acquire(&host, req.host_delay).await;
            let request = build_request(&client, &url, req, &headers)?;
            let response = tokio::time::timeout(
                Duration::from_millis(timeouts.response_headers),
                client.execute(request),
            )
            .await
            .map_err(|_| {
                FcError::new(
                    ErrorCode::RequestTimeout,
                    format!("no response headers from {host} in time"),
                )
            })?
            .map_err(|e| map_reqwest_error(&e, &host))?;
            let status = response.status();
            if REDIRECT_STATUSES.contains(&status.as_u16())
                && let Some(location) = response.headers().get(http::header::LOCATION)
            {
                if redirects.len() >= self.inner.fetch.max_redirects {
                    return Err(FcError::new(
                        ErrorCode::BadGateway,
                        format!(
                            "too many redirects (max {})",
                            self.inner.fetch.max_redirects
                        ),
                    ));
                }
                let location = location
                    .to_str()
                    .map_err(|_| FcError::new(ErrorCode::BadGateway, "invalid Location header"))?;
                let next = url.join(location).map_err(|e| {
                    FcError::new(
                        ErrorCode::BadGateway,
                        format!("invalid redirect target: {e}"),
                    )
                })?;
                headers = headers_for_redirect(&url, &next, &headers);
                redirects.push(next.clone());
                url = next;
                continue;
            }
            let response_headers = response.headers().clone();
            if let Some(len) = response.content_length()
                && len > max_bytes
                && !req.truncate_at_cap
            {
                return Err(too_large(max_bytes));
            }
            let body = read_capped(
                response,
                max_bytes,
                Duration::from_millis(timeouts.body_idle),
                req.truncate_at_cap,
            )
            .await?;
            return Ok(FetchedResponse {
                url,
                status: status.as_u16(),
                headers: response_headers,
                body,
                redirects,
                proxy_used: if proxied {
                    label
                } else {
                    Cow::Borrowed("direct")
                },
                warnings: Vec::new(),
            });
        }
    }
}

fn build_request(
    client: &reqwest::Client,
    url: &Url,
    req: &FetchRequest,
    headers: &BTreeMap<String, String>,
) -> FcResult<reqwest::Request> {
    let mut builder = client.get(url.clone()).header(
        http::header::ACCEPT,
        "text/html,application/xhtml+xml,application/xml;q=0.9,application/pdf,*/*;q=0.8",
    );
    if let Some(ua) = &req.user_agent {
        builder = builder.header(http::header::USER_AGENT, ua);
    }
    if let Some(lang) = &req.accept_language {
        builder = builder.header(http::header::ACCEPT_LANGUAGE, lang);
    }
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| FcError::bad_request(format!("invalid header name `{name}`")))?;
        let value = HeaderValue::from_str(value)
            .map_err(|_| FcError::bad_request(format!("invalid value for header `{name}`")))?;
        builder = builder.header(name, value);
    }
    builder
        .build()
        .map_err(|e| FcError::bad_request(format!("invalid request: {e}")))
}

async fn read_capped(
    response: reqwest::Response,
    max_bytes: u64,
    idle: Duration,
    truncate: bool,
) -> FcResult<Bytes> {
    let mut stream = response.bytes_stream();
    let mut buf = BytesMut::new();
    loop {
        let next = tokio::time::timeout(idle, stream.next())
            .await
            .map_err(|_| FcError::new(ErrorCode::RequestTimeout, "response body stalled"))?;
        match next {
            None => break,
            Some(Ok(chunk)) => {
                if (buf.len() + chunk.len()) as u64 > max_bytes {
                    if truncate {
                        // Keep the first `max_bytes` bytes and stop reading (callers such as
                        // the robots.txt fetch parse the prefix instead of failing).
                        let room = usize::try_from(max_bytes.saturating_sub(buf.len() as u64))
                            .unwrap_or(usize::MAX);
                        buf.extend_from_slice(&chunk[..room.min(chunk.len())]);
                        break;
                    }
                    return Err(too_large(max_bytes));
                }
                buf.extend_from_slice(&chunk);
            }
            Some(Err(e)) => return Err(map_reqwest_error(&e, "")),
        }
    }
    Ok(buf.freeze())
}

fn too_large(max: u64) -> FcError {
    FcError::new(
        ErrorCode::PayloadTooLarge,
        format!("response body exceeds the {max}-byte limit"),
    )
}

/// Whether a proxy URL's scheme makes reqwest resolve the fetch target *locally*: `socks5` and
/// `socks4` hand the proxy an already-resolved address. `socks5h`, `socks4a` and `http(s)`
/// send the target *name* to the proxy, which resolves it (part of the trust boundary).
/// Unparseable URLs are reported by `reqwest::Proxy::all` when the client is built.
fn proxy_resolves_target_locally(proxy: &str) -> bool {
    matches!(
        Url::parse(proxy).ok().map(|u| u.scheme().to_ascii_lowercase()),
        Some(s) if s == "socks5" || s == "socks4"
    )
}

fn resolve_error(e: ResolveError) -> FcError {
    match e {
        ResolveError::Denied(v) => v.into(),
        ResolveError::Dns(e) => {
            FcError::new(ErrorCode::BadGateway, format!("DNS lookup failed: {e}"))
        }
    }
}

/// Map a reqwest error, recovering an egress denial from the source chain.
fn map_reqwest_error(err: &reqwest::Error, host: &str) -> FcError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if let Some(denied) = e.downcast_ref::<EgressDenied>() {
            return denied.0.clone().into();
        }
        source = e.source();
    }
    if err.is_timeout() {
        FcError::new(
            ErrorCode::RequestTimeout,
            format!("timed out connecting to or reading from {host}"),
        )
    } else if err.is_connect() {
        FcError::new(
            ErrorCode::BadGateway,
            format!("could not connect to {host}"),
        )
    } else {
        FcError::new(ErrorCode::BadGateway, format!("fetch failed: {err}"))
    }
}
