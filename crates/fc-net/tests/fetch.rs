//! TargetFetcher / RobotsCache / WebhookClient through the real reqwest stack against a local
//! fixture server (PROMPT.md M2, §7).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use fc_core::ErrorCode;
use fc_core::config::Config;
use fc_core::scrape::ProxyMode;
use fc_net::{
    FetchRequest, RobotsCache, StaticLookup, SystemLookup, TargetFetcher, WebhookClient,
    sign_payload,
};
use fc_policy::RobotsVerdict;
use fc_testkit::{FixtureServer, test_config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

fn loopback() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

async fn echo_headers(headers: HeaderMap) -> String {
    let mut lines: Vec<String> = headers
        .iter()
        .map(|(k, v)| format!("{}: {}", k.as_str(), v.to_str().unwrap_or("?")))
        .collect();
    lines.sort();
    lines.join("\n")
}

async fn gzip_bomb() -> Response {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(&vec![b'a'; 4 * 1024 * 1024]).unwrap();
    let compressed = enc.finish().unwrap();
    (
        [
            (header::CONTENT_ENCODING, "gzip"),
            (header::CONTENT_TYPE, "text/plain"),
        ],
        compressed,
    )
        .into_response()
}

async fn server() -> FixtureServer {
    let router = Router::new()
        .route(
            "/ok",
            get(|| async { "<html><title>ok</title><body>hello</body></html>" }),
        )
        .route("/echo", get(echo_headers))
        .route(
            "/to-metadata",
            get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data/") }),
        )
        .route("/loop", get(|| async { Redirect::temporary("/loop") }))
        .route("/to-echo", get(|| async { Redirect::temporary("/echo") }))
        .route("/big", get(|| async { vec![b'x'; 2 * 1024 * 1024] }))
        .route("/bomb", get(gzip_bomb))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }),
        )
        .route(
            "/challenge",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    [(header::SERVER, "cloudflare")],
                    "<title>Just a moment...</title>",
                )
            }),
        )
        .route(
            "/robots.txt",
            get(|| async { "User-agent: *\nDisallow: /private\nCrawl-delay: 1\n" }),
        )
        .route(
            "/hook",
            post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                let sig = headers
                    .get("x-firecrawl-signature")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if sig == sign_payload(b"secret", &body) {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        );
    FixtureServer::start(router).await
}

/// The CONNECT target a [`SocksProxy`] was asked to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SocksTarget {
    Ip(IpAddr, u16),
    Domain(String, u16),
}

/// What a [`SocksProxy`] observed.
#[derive(Debug, Clone, Default)]
struct SocksLog {
    connects: usize,
    target: Option<SocksTarget>,
}

/// A minimal SOCKS5 server for tests: accepts any number of connections, completes the
/// no-auth handshake, records the CONNECT target, and serves a canned HTTP/1.1 response
/// through the tunnel. Dropping it stops the listener.
struct SocksProxy {
    addr: SocketAddr,
    log: Arc<Mutex<SocksLog>>,
    handle: tokio::task::JoinHandle<()>,
}

impl SocksProxy {
    async fn start(response: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(SocksLog::default()));
        let state = log.clone();
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                if let Ok(mut log) = state.lock() {
                    log.connects += 1;
                }
                // Greeting: VER, NMETHODS, METHODS...
                let mut head = [0u8; 2];
                if sock.read_exact(&mut head).await.is_err() {
                    continue;
                }
                let mut methods = vec![0u8; usize::from(head[1])];
                if sock.read_exact(&mut methods).await.is_err() {
                    continue;
                }
                if sock.write_all(&[5, 0]).await.is_err() {
                    continue;
                }
                let Some(target) = read_connect_target(&mut sock).await else {
                    continue;
                };
                if let Ok(mut log) = state.lock() {
                    log.target = Some(target);
                }
                // Success reply: VER, REP, RSV, ATYP=IPv4, BND.ADDR, BND.PORT.
                if sock
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    continue;
                }
                // Drain the tunneled HTTP request before replying, so closing the tunnel
                // with unread data cannot RST the response.
                let mut seen = Vec::new();
                let mut chunk = [0u8; 512];
                while !seen.ends_with(b"\r\n\r\n") && seen.len() < 16 * 1024 {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        Self { addr, log, handle }
    }

    /// `socks5://<addr>` for this proxy.
    fn url(&self) -> String {
        format!("socks5://{}", self.addr)
    }

    /// Count the TCP connections that reached the proxy handshake.
    fn connects(&self) -> usize {
        self.log.lock().map(|l| l.connects).unwrap_or(0)
    }

    /// The last CONNECT target the proxy was handed.
    fn target(&self) -> Option<SocksTarget> {
        self.log.lock().ok().and_then(|l| l.target.clone())
    }
}

impl Drop for SocksProxy {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Read the CONNECT request after the greeting handshake: VER, CMD, RSV, ATYP, address, port.
async fn read_connect_target(sock: &mut TcpStream) -> Option<SocksTarget> {
    let mut head = [0u8; 4];
    sock.read_exact(&mut head).await.ok()?;
    let target = match head[3] {
        1 => {
            let mut octets = [0u8; 4];
            sock.read_exact(&mut octets).await.ok()?;
            SocksTarget::Ip(IpAddr::V4(octets.into()), read_u16(sock).await?)
        }
        3 => {
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).await.ok()?;
            let mut name = vec![0u8; usize::from(len[0])];
            sock.read_exact(&mut name).await.ok()?;
            SocksTarget::Domain(String::from_utf8(name).ok()?, read_u16(sock).await?)
        }
        4 => {
            let mut octets = [0u8; 16];
            sock.read_exact(&mut octets).await.ok()?;
            SocksTarget::Ip(IpAddr::V6(octets.into()), read_u16(sock).await?)
        }
        _ => return None,
    };
    Some(target)
}

async fn read_u16(sock: &mut TcpStream) -> Option<u16> {
    let mut buf = [0u8; 2];
    sock.read_exact(&mut buf).await.ok()?;
    Some(u16::from_be_bytes(buf))
}

/// A raw HTTP/1.1 response with `Content-Length` computed from `body`.
fn raw_http(status: u16, reason: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    out
}

fn fetcher(config: &Config, lookup: Arc<dyn fc_net::DnsLookup>) -> TargetFetcher {
    TargetFetcher::new(config, lookup).unwrap()
}

async fn get_url(f: &TargetFetcher, url: url::Url) -> fc_core::FcResult<fc_net::FetchedResponse> {
    f.fetch(&FetchRequest::get(url), &CancellationToken::new())
        .await
}

#[tokio::test]
async fn fetches_allowlisted_fixture() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let resp = get_url(&f, s.url("/ok")).await.unwrap();
    assert_eq!(resp.status, 200);
    assert!(String::from_utf8_lossy(&resp.body).contains("hello"));
    assert_eq!(resp.proxy_used, "direct");
}

#[tokio::test]
async fn default_config_blocks_loopback_without_connecting() {
    let s = server().await;
    let mut cfg = Config::default();
    cfg.fetch.allowed_ports.push(s.port()); // isolate the address rule from the port rule
    let err = get_url(&fetcher(&cfg, Arc::new(SystemLookup)), s.url("/ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);
    assert_eq!(s.hits("/ok"), 0);
}

#[tokio::test]
async fn default_config_rejects_nondefault_port() {
    let s = server().await;
    let err = get_url(
        &fetcher(&Config::default(), Arc::new(SystemLookup)),
        s.url("/ok"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);
    assert!(err.message.contains("port"));
}

#[tokio::test]
async fn hostname_resolving_to_private_address_is_blocked_before_connecting() {
    let s = server().await;
    let mut cfg = Config::default();
    cfg.fetch.allowed_ports.push(s.port());
    let lookup = Arc::new(StaticLookup::new().with("evil.test", &[loopback()]));
    let err = get_url(&fetcher(&cfg, lookup), s.url_on("evil.test", "/ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked, "{err:?}");
    assert_eq!(s.hits("/ok"), 0);
}

#[tokio::test]
async fn connection_uses_the_validated_address() {
    // "ok.test" exists only in our static table: reaching the fixture proves the connection used
    // the address our guarded resolver returned, not a second system lookup.
    let s = server().await;
    let lookup = Arc::new(StaticLookup::new().with("ok.test", &[loopback()]));
    let resp = get_url(
        &fetcher(&test_config(&[s.port()]), lookup),
        s.url_on("ok.test", "/ok"),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(s.hits("/ok"), 1);
}

#[tokio::test]
async fn rebinding_to_a_private_address_is_blocked_on_the_next_connection() {
    let s = server().await;
    let cfg = test_config(&[s.port()]);
    let blocked: IpAddr = "10.0.0.9".parse().unwrap();
    let lookup = Arc::new(
        StaticLookup::new().with_sequence("rebind.test", vec![vec![loopback()], vec![blocked]]),
    );
    let first = get_url(
        &fetcher(&cfg, lookup.clone()),
        s.url_on("rebind.test", "/ok"),
    )
    .await;
    assert!(first.is_ok());
    // A new fetcher has no pooled connection, so it must resolve (and validate) again.
    let second = get_url(&fetcher(&cfg, lookup), s.url_on("rebind.test", "/ok"))
        .await
        .unwrap_err();
    assert_eq!(second.code, ErrorCode::UrlBlocked);
    assert_eq!(s.hits("/ok"), 1);
}

#[tokio::test]
async fn redirect_to_metadata_address_is_blocked() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let err = get_url(&f, s.url("/to-metadata")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);
}

#[tokio::test]
async fn redirect_loops_are_capped() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let err = get_url(&f, s.url("/loop")).await.unwrap_err();
    assert!(err.message.contains("too many redirects"), "{err:?}");
    assert_eq!(s.hits("/loop"), 11);
}

#[tokio::test]
async fn caller_headers_survive_same_origin_and_are_stripped_cross_origin() {
    let s = server().await;
    let lookup = Arc::new(StaticLookup::new().with("other.test", &[loopback()]));
    let f = fetcher(&test_config(&[s.port()]), lookup);
    let mut req = FetchRequest::get(s.url("/to-echo"));
    req.headers
        .insert("Authorization".into(), "Bearer secret".into());
    req.headers.insert("X-Api-Key".into(), "k".into());
    let same = f.fetch(&req, &CancellationToken::new()).await.unwrap();
    let echoed = String::from_utf8_lossy(&same.body).to_string();
    assert!(echoed.contains("authorization: Bearer secret") && echoed.contains("x-api-key: k"));
    assert_eq!(same.redirects.len(), 1);

    // Same path, but the redirect now crosses to another origin.
    let cross_router = Router::new().route(
        "/x",
        get({
            let target = s.url_on("other.test", "/echo").to_string();
            move || async move { Redirect::temporary(&target) }
        }),
    );
    let hop = FixtureServer::start(cross_router).await;
    let f = fetcher(
        &test_config(&[s.port(), hop.port()]),
        Arc::new(StaticLookup::new().with("other.test", &[loopback()])),
    );
    let mut req = FetchRequest::get(hop.url("/x"));
    req.headers
        .insert("Authorization".into(), "Bearer secret".into());
    req.headers.insert("X-Api-Key".into(), "k".into());
    let cross = f.fetch(&req, &CancellationToken::new()).await.unwrap();
    let echoed = String::from_utf8_lossy(&cross.body).to_string();
    assert!(!echoed.contains("authorization"), "{echoed}");
    assert!(!echoed.contains("x-api-key"), "{echoed}");
}

#[tokio::test]
async fn forbidden_caller_headers_are_rejected() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let mut req = FetchRequest::get(s.url("/ok"));
    req.headers.insert("Host".into(), "internal.example".into());
    let err = f.fetch(&req, &CancellationToken::new()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
    assert_eq!(s.hits("/ok"), 0);
}

#[tokio::test]
async fn bodies_over_the_cap_fail_including_decompression_bombs() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    for path in ["/big", "/bomb"] {
        let mut req = FetchRequest::get(s.url(path));
        req.max_bytes = Some(1024 * 1024);
        let err = f.fetch(&req, &CancellationToken::new()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::PayloadTooLarge, "{path}");
    }
}

#[tokio::test]
async fn page_deadline_and_cancellation() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let mut req = FetchRequest::get(s.url("/slow"));
    req.deadline = Duration::from_millis(300);
    let err = f.fetch(&req, &CancellationToken::new()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestTimeout);

    let cancel = CancellationToken::new();
    cancel.cancel();
    req.deadline = Duration::from_secs(30);
    let started = tokio::time::Instant::now();
    assert!(f.fetch(&req, &cancel).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn auto_proxy_warns_when_blocked_without_enhanced_tier() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let resp = get_url(&f, s.url("/challenge")).await.unwrap();
    assert_eq!(resp.status, 403);
    assert!(
        resp.warnings
            .iter()
            .any(|w| w.contains("no enhanced proxy tier")),
        "{:?}",
        resp.warnings
    );
}

#[tokio::test]
async fn socks5_proxy_target_address_comes_from_the_guarded_resolver() {
    // "target.test" exists only in the static table, so the address handed to the socks
    // proxy proves reqwest's local (socks5) target resolution went through GuardedResolver
    // rather than the system resolver.
    let proxy = SocksProxy::start(raw_http(200, "OK", &[], "ok")).await;
    let mut cfg = test_config(&[]);
    cfg.proxy.basic = vec![proxy.url()];
    let public: IpAddr = "93.184.215.14".parse().unwrap();
    let lookup = Arc::new(StaticLookup::new().with("target.test", &[public]));
    let f = fetcher(&cfg, lookup);
    let mut req = FetchRequest::get(url::Url::parse("http://target.test/").unwrap());
    req.proxy = ProxyMode::Basic;
    let resp = f.fetch(&req, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.proxy_used, "basic");
    assert_eq!(proxy.connects(), 1);
    assert_eq!(
        proxy.target(),
        Some(SocksTarget::Ip(public, 80)),
        "the tunnel target must be the guarded resolver's answer"
    );
}

#[tokio::test]
async fn socks5_rebinding_to_a_private_address_is_blocked() {
    // Pre-validation sees the first (public) answer; reqwest's connect-time lookup — the one
    // that chooses the tunnel address for socks5 — sees the rebound private answer and must
    // refuse, before the proxy is ever contacted.
    let proxy = SocksProxy::start(raw_http(200, "OK", &[], "ok")).await;
    let mut cfg = test_config(&[]);
    cfg.proxy.basic = vec![proxy.url()];
    let public: IpAddr = "93.184.215.14".parse().unwrap();
    let private: IpAddr = "10.0.0.9".parse().unwrap();
    let lookup = Arc::new(
        StaticLookup::new().with_sequence("rebind.test", vec![vec![public], vec![private]]),
    );
    let f = fetcher(&cfg, lookup);
    let mut req = FetchRequest::get(url::Url::parse("http://rebind.test/").unwrap());
    req.proxy = ProxyMode::Basic;
    let err = f.fetch(&req, &CancellationToken::new()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked, "{err:?}");
    assert_eq!(
        proxy.connects(),
        0,
        "a denied target must not reach the proxy"
    );
    assert_eq!(proxy.target(), None);
}

#[tokio::test]
async fn auto_escalation_uses_the_enhanced_tier_not_the_country_pool() {
    // The DE pool serves the first attempt; the block-signal retry must go to the enhanced
    // tier, never back through the same country proxy that was just blocked.
    let blocked_body = "<title>Just a moment...</title>";
    let country = SocksProxy::start(raw_http(
        403,
        "Forbidden",
        &[("Server", "cloudflare")],
        blocked_body,
    ))
    .await;
    let enhanced = SocksProxy::start(raw_http(200, "OK", &[], "ok")).await;
    let mut cfg = test_config(&[]);
    cfg.proxy
        .by_country
        .insert("DE".into(), vec![country.url()]);
    cfg.proxy.enhanced = vec![enhanced.url()];
    let public: IpAddr = "93.184.215.14".parse().unwrap();
    let f = fetcher(
        &cfg,
        Arc::new(StaticLookup::new().with("target.test", &[public])),
    );
    let mut req = FetchRequest::get(url::Url::parse("http://target.test/").unwrap());
    req.proxy = ProxyMode::Auto;
    req.country = Some("DE".into());
    let resp = f.fetch(&req, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.proxy_used, "enhanced");
    assert_eq!(
        country.connects(),
        1,
        "the retry must not reuse the country pool"
    );
    assert_eq!(enhanced.connects(), 1);
    assert_eq!(enhanced.target(), Some(SocksTarget::Ip(public, 80)));
}

#[tokio::test]
async fn country_pool_serving_is_reported_in_proxy_used() {
    let proxy = SocksProxy::start(raw_http(200, "OK", &[], "ok")).await;
    let mut cfg = test_config(&[]);
    cfg.proxy.by_country.insert("DE".into(), vec![proxy.url()]);
    let public: IpAddr = "93.184.215.14".parse().unwrap();
    let f = fetcher(
        &cfg,
        Arc::new(StaticLookup::new().with("target.test", &[public])),
    );
    let mut req = FetchRequest::get(url::Url::parse("http://target.test/").unwrap());
    req.proxy = ProxyMode::Basic;
    req.country = Some("DE".into());
    let resp = f.fetch(&req, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.proxy_used, "country:DE");
}

#[tokio::test]
async fn unconfigured_requested_tier_fetches_directly_with_a_warning() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    for (mode, tier) in [
        (ProxyMode::Basic, "basic"),
        (ProxyMode::Enhanced, "enhanced"),
    ] {
        let mut req = FetchRequest::get(s.url("/ok"));
        req.proxy = mode;
        let resp = f.fetch(&req, &CancellationToken::new()).await.unwrap();
        assert_eq!(resp.status, 200, "{tier}");
        assert_eq!(resp.proxy_used, "direct", "{tier}");
        assert!(
            resp.warnings.iter().any(|w| w.contains(&format!(
                "proxy `{tier}` requested but no {tier} proxy tier is configured"
            ))),
            "{tier}: {:?}",
            resp.warnings
        );
    }
}

#[tokio::test]
async fn robots_cache_applies_rules() {
    let s = server().await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let cache = RobotsCache::new(f, Duration::from_secs(3600));
    let rules = cache.rules(&s.url("/a"), "ferrocrawl/0.1").await;
    assert_eq!(
        rules.check(s.url("/private/x").as_str()),
        RobotsVerdict::Disallowed
    );
    assert_eq!(
        rules.check(s.url("/public").as_str()),
        RobotsVerdict::Allowed
    );
    assert_eq!(rules.crawl_delay(), Some(Duration::from_secs(1)));
    let _ = cache.rules(&s.url("/b"), "ferrocrawl/0.1").await;
    assert_eq!(
        s.hits("/robots.txt"),
        1,
        "robots.txt must be cached per origin"
    );
}

#[tokio::test]
async fn unreachable_robots_means_disallow_all() {
    // Nothing listens on this port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let f = fetcher(&test_config(&[port]), Arc::new(SystemLookup));
    let cache = RobotsCache::new(f, Duration::from_secs(3600));
    let url = url::Url::parse(&format!("http://127.0.0.1:{port}/x")).unwrap();
    assert_eq!(
        cache.rules(&url, "ferrocrawl").await.check(url.as_str()),
        RobotsVerdict::Disallowed
    );
}

#[tokio::test]
async fn oversized_robots_txt_is_parsed_up_to_the_cap() {
    // RFC 9309 §2.5: a robots.txt larger than the 512 KiB floor is parsed up to the cap, not
    // discarded (discarding it would lift the site's restrictions entirely).
    let router = Router::new().route(
        "/robots.txt",
        get(|| async {
            let mut body = String::from("User-agent: *\nDisallow: /private\n");
            body.push_str(&"a".repeat(600 * 1024));
            body
        }),
    );
    let s = FixtureServer::start(router).await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    let cache = RobotsCache::new(f, Duration::from_secs(3600));
    let rules = cache.rules(&s.url("/x"), "ferrocrawl").await;
    assert_eq!(
        rules.check(s.url("/private/y").as_str()),
        RobotsVerdict::Disallowed
    );
    assert_eq!(rules.check(s.url("/open").as_str()), RobotsVerdict::Allowed);
}

#[tokio::test]
async fn robots_cache_evicts_beyond_its_bound() {
    // A table holding two entries: the least recently fetched origin is evicted, and a
    // revisit refetches it.
    let a = server().await;
    let b = server().await;
    let c = server().await;
    let f = fetcher(
        &test_config(&[a.port(), b.port(), c.port()]),
        Arc::new(SystemLookup),
    );
    let cache = RobotsCache::with_max_entries(f, Duration::from_secs(3600), 2);
    let _ = cache.rules(&a.url("/x"), "ferrocrawl").await;
    let _ = cache.rules(&b.url("/x"), "ferrocrawl").await;
    let _ = cache.rules(&c.url("/x"), "ferrocrawl").await; // the table is full: evicts `a`
    assert_eq!(a.hits("/robots.txt"), 1);
    let _ = cache.rules(&a.url("/y"), "ferrocrawl").await; // refetched
    assert_eq!(
        a.hits("/robots.txt"),
        2,
        "the least recently fetched entry must be evicted"
    );
    assert_eq!(b.hits("/robots.txt"), 1);
}

#[tokio::test]
async fn webhooks_are_signed_and_policy_checked() {
    let s = server().await;
    let client = WebhookClient::new(&test_config(&[s.port()]), Arc::new(SystemLookup)).unwrap();
    let payload = br#"{"type":"crawl.completed"}"#;
    let status = client
        .deliver(
            &s.url("/hook"),
            payload,
            &Default::default(),
            Some(b"secret"),
        )
        .await
        .unwrap();
    assert_eq!(status, 200);
    let unsigned = client
        .deliver(&s.url("/hook"), payload, &Default::default(), None)
        .await
        .unwrap();
    assert_eq!(unsigned, 401);

    let mut cfg = Config::default();
    cfg.fetch.allowed_ports.push(s.port());
    let strict = WebhookClient::new(&cfg, Arc::new(SystemLookup)).unwrap();
    let err = strict
        .deliver(&s.url("/hook"), payload, &Default::default(), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);
}

#[tokio::test]
async fn webhook_reserved_headers_are_rejected() {
    // Content-Type and the signature header are set by the client; a caller value would be
    // appended next to them and make receivers verify the wrong signature.
    let s = server().await;
    let client = WebhookClient::new(&test_config(&[s.port()]), Arc::new(SystemLookup)).unwrap();
    for reserved in [
        "X-Firecrawl-Signature",
        "x-firecrawl-signature",
        "Content-Type",
        "content-type",
    ] {
        let mut headers = BTreeMap::new();
        headers.insert(reserved.to_string(), "spoof".to_string());
        let err = client
            .deliver(&s.url("/hook"), br#"{}"#, &headers, Some(b"secret"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest, "{reserved}: {err:?}");
    }
    assert_eq!(
        s.hits("/hook"),
        0,
        "rejected headers must not reach the webhook"
    );
    // Caller auth headers remain allowed.
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_string(), "Bearer t".to_string());
    let status = client
        .deliver(&s.url("/hook"), br#"{}"#, &headers, None)
        .await
        .unwrap();
    assert_eq!(
        status, 401,
        "allowed headers must reach the webhook unsigned"
    );
    assert_eq!(s.hits("/hook"), 1);
}

#[tokio::test]
async fn body_is_returned_exactly() {
    let router = Router::new().route("/bytes", get(|| async { Body::from(vec![0u8, 1, 2, 255]) }));
    let s = FixtureServer::start(router).await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    assert_eq!(
        get_url(&f, s.url("/bytes")).await.unwrap().body.as_ref(),
        &[0u8, 1, 2, 255]
    );
}

/// This machine's own globally routable address, if it has one. Connecting a UDP socket sends
/// nothing; it only makes the system choose a source address.
fn own_public_address() -> Option<IpAddr> {
    ["[2001:4860::1]:9", "192.0.0.9:9"].iter().find_map(|to| {
        let any = if to.starts_with('[') {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let socket = std::net::UdpSocket::bind(any).ok()?;
        socket.connect(to).ok()?;
        let ip = socket.local_addr().ok()?.ip();
        fc_policy::egress::blocked_range(ip).is_none().then_some(ip)
    })
}

#[tokio::test]
async fn this_machines_own_public_address_is_refused_without_connecting() {
    let Some(own) = own_public_address() else {
        eprintln!("this machine has no public address of its own: nothing to refuse");
        return;
    };
    let listener = TcpListener::bind((own, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = Config::default();
    config.fetch.allowed_ports.push(port);
    let lookup = Arc::new(StaticLookup::new().with("own.test", &[own]));
    let fetcher = TargetFetcher::new(&config, lookup.clone()).unwrap();
    let cancel = CancellationToken::new();
    let literal = format!("http://{}/", SocketAddr::new(own, port));
    for target in [literal.clone(), format!("http://own.test:{port}/")] {
        let url: url::Url = target.parse().unwrap();
        let mut request = FetchRequest::get(url.clone());
        request.deadline = Duration::from_secs(3);
        let e = fetcher.fetch(&request, &cancel).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::UrlBlocked, "{target}: {e}");
        assert!(fetcher.precheck(&url).await.is_err(), "{target}");
        let webhooks = WebhookClient::new(&config, lookup.clone()).unwrap();
        let e = webhooks
            .deliver(&url, b"{}", &BTreeMap::new(), None)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::UrlBlocked, "{target}: {e}");
    }
    let reached = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(reached.is_err(), "the listener was contacted");
    // An operator who means it can allow it.
    config.security.target_allowlist_cidrs = vec![own.to_string()];
    let allowed = TargetFetcher::new(&config, lookup).unwrap();
    assert!(allowed.precheck(&literal.parse().unwrap()).await.is_ok());
}
