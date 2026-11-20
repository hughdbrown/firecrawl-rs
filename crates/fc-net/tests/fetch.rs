//! TargetFetcher / RobotsCache / WebhookClient through the real reqwest stack against a local
//! fixture server (PROMPT.md M2, §7).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::io::Write as _;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use fc_core::ErrorCode;
use fc_core::config::Config;
use fc_net::{
    FetchRequest, RobotsCache, StaticLookup, SystemLookup, TargetFetcher, WebhookClient,
    sign_payload,
};
use fc_policy::RobotsVerdict;
use fc_testkit::{FixtureServer, test_config};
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
async fn body_is_returned_exactly() {
    let router = Router::new().route("/bytes", get(|| async { Body::from(vec![0u8, 1, 2, 255]) }));
    let s = FixtureServer::start(router).await;
    let f = fetcher(&test_config(&[s.port()]), Arc::new(SystemLookup));
    assert_eq!(
        get_url(&f, s.url("/bytes")).await.unwrap().body.as_ref(),
        &[0u8, 1, 2, 255]
    );
}
