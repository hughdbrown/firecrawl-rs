//! The egress proxy enforces the policy for real HTTP clients routed through it (M0b).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use axum::response::Redirect;
use axum::routing::get;
use fc_egress::EgressProxy;
use fc_net::{GuardedResolver, StaticLookup};
use fc_policy::EgressPolicy;
use fc_testkit::FixtureServer;
use tokio_util::sync::CancellationToken;

fn loopback() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

/// Start a proxy that allowlists loopback (for the fixture) on `ports`, with a static DNS table.
async fn proxy(
    allow_loopback: bool,
    ports: Vec<u16>,
    lookup: StaticLookup,
) -> (String, CancellationToken) {
    let allowlist = if allow_loopback {
        vec!["127.0.0.1/32".parse().unwrap()]
    } else {
        Vec::new()
    };
    let policy = Arc::new(EgressPolicy::new(true, allowlist, ports));
    let resolver = GuardedResolver::new(Arc::new(lookup), policy.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    tokio::spawn(EgressProxy::new(policy, resolver).serve(listener, shutdown.clone()));
    (format!("http://{addr}"), shutdown)
}

fn client(proxy_url: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy_url).unwrap())
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .unwrap()
}

async fn site() -> FixtureServer {
    FixtureServer::start(
        Router::new()
            .route("/ok", get(|| async { "through the proxy" }))
            .route(
                "/to-metadata",
                get(|| async { Redirect::temporary("http://169.254.169.254/latest/") }),
            )
            .route(
                "/to-private-name",
                get(|| async { Redirect::temporary("http://internal.test/") }),
            ),
    )
    .await
}

#[tokio::test]
async fn allowed_requests_pass_and_use_the_proxys_dns() {
    let s = site().await;
    // "site.test" resolves only in the proxy's table: success proves the proxy chose the address.
    let lookup = StaticLookup::new().with("site.test", &[loopback()]);
    let (proxy_url, _stop) = proxy(true, vec![s.port()], lookup).await;
    let response = client(&proxy_url)
        .get(s.url_on("site.test", "/ok"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "through the proxy");
}

#[tokio::test]
async fn private_destinations_are_refused_without_connecting() {
    let s = site().await;
    let lookup = StaticLookup::new().with("evil.test", &[loopback()]);
    // Loopback is NOT allowlisted here, as in production.
    let (proxy_url, _stop) = proxy(false, vec![s.port()], lookup).await;
    let c = client(&proxy_url);
    for url in [
        s.url("/ok").to_string(),
        s.url_on("evil.test", "/ok").to_string(),
    ] {
        let response = c.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 403, "{url}");
    }
    assert_eq!(s.hits("/ok"), 0);
}

#[tokio::test]
async fn redirects_to_private_targets_are_refused_at_the_next_request() {
    let s = site().await;
    let lookup = StaticLookup::new()
        .with("site.test", &[loopback()])
        .with("internal.test", &["10.0.0.8".parse().unwrap()]);
    let (proxy_url, _stop) = proxy(true, vec![80, s.port()], lookup).await;
    let c = client(&proxy_url);
    for path in ["/to-metadata", "/to-private-name"] {
        let response = c.get(s.url_on("site.test", path)).send().await.unwrap();
        assert_eq!(response.status(), 403, "{path}");
    }
}

#[tokio::test]
async fn rebinding_is_blocked_on_the_next_connection() {
    let s = site().await;
    let blocked: IpAddr = "10.0.0.9".parse().unwrap();
    let lookup =
        StaticLookup::new().with_sequence("rebind.test", vec![vec![loopback()], vec![blocked]]);
    let (proxy_url, _stop) = proxy(true, vec![s.port()], lookup).await;
    let c = client(&proxy_url);
    let url = s.url_on("rebind.test", "/ok");
    assert_eq!(c.get(url.clone()).send().await.unwrap().status(), 200);
    assert_eq!(c.get(url).send().await.unwrap().status(), 403);
    assert_eq!(s.hits("/ok"), 1);
}

#[tokio::test]
async fn a_host_allowlist_narrows_the_policy_and_never_widens_it() {
    let s = site().await;
    let lookup = StaticLookup::new()
        .with("media.test", &[loopback()])
        .with("cdn.media.test", &[loopback()])
        .with("other.test", &[loopback()])
        .with("private.media.test", &["10.0.0.8".parse().unwrap()]);
    let policy = Arc::new(EgressPolicy::new(
        true,
        vec!["127.0.0.1/32".parse().unwrap()],
        vec![80, s.port()],
    ));
    let resolver = GuardedResolver::new(Arc::new(lookup), policy.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    tokio::spawn(
        EgressProxy::new(policy, resolver)
            .with_allowed_hosts(vec!["media.test".into(), "169.254.169.254".into()])
            .serve(listener, stop.clone()),
    );
    let c = client(&proxy_url);
    for (url, status, kind) in [
        (s.url_on("media.test", "/ok"), 200, None),
        (s.url_on("cdn.media.test", "/ok"), 200, None),
        (s.url_on("other.test", "/ok"), 403, Some("host")),
        // An allowlisted host on a private address is still refused.
        (s.url_on("private.media.test", "/ok"), 403, Some("policy")),
        (
            "http://169.254.169.254/".parse().unwrap(),
            403,
            Some("policy"),
        ),
    ] {
        let response = c.get(url.clone()).send().await.unwrap();
        assert_eq!(response.status(), status, "{url}");
        let got = response.headers().get(fc_egress::REFUSAL_HEADER);
        assert_eq!(got.map(|v| v.to_str().unwrap()), kind, "{url}");
    }
    assert_eq!(s.hits("/ok"), 2);
    stop.cancel();
}

#[tokio::test]
async fn connect_tunnels_obey_the_policy() {
    let s = site().await;
    let (proxy_url, _stop) = proxy(false, vec![443, s.port()], StaticLookup::new()).await;
    // An HTTPS URL makes the client issue CONNECT; the tunnel to a metadata address is refused.
    let err = client(&proxy_url)
        .get("https://169.254.169.254/")
        .send()
        .await
        .unwrap_err();
    assert!(err.is_connect() || err.is_request(), "{err:?}");
    // A disallowed port is refused as well.
    let err = client(&proxy_url)
        .get("https://example.com:22/")
        .send()
        .await
        .unwrap_err();
    assert!(err.is_connect() || err.is_request(), "{err:?}");
}

#[tokio::test]
async fn connect_tunnel_carries_bytes_to_an_allowed_target() {
    // Tunnel raw bytes (plain HTTP inside CONNECT) to the fixture: proves the tunnel works.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = site().await;
    let lookup = StaticLookup::new().with("site.test", &[loopback()]);
    let (proxy_url, _stop) = proxy(true, vec![s.port()], lookup).await;
    let mut stream = tokio::net::TcpStream::connect(proxy_url.trim_start_matches("http://"))
        .await
        .unwrap();
    let connect = format!(
        "CONNECT site.test:{0} HTTP/1.1\r\nHost: site.test:{0}\r\n\r\n",
        s.port()
    );
    stream.write_all(connect.as_bytes()).await.unwrap();
    let mut buf = [0u8; 39];
    stream.read_exact(&mut buf).await.unwrap();
    assert!(buf.starts_with(b"HTTP/1.1 200"));
    stream
        .write_all(b"GET /ok HTTP/1.1\r\nHost: site.test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.ends_with("through the proxy"), "{response}");
}

#[tokio::test]
async fn networks_the_gateway_is_told_about_are_refused_by_address_and_by_name() {
    let s = site().await;
    let own: IpAddr = "2600:1:2:3::9".parse().unwrap();
    let lookup = StaticLookup::new().with("own.test", &[own]);
    let policy = EgressPolicy::new(true, Vec::new(), vec![80, 443, s.port()])
        .with_denied(vec!["2600:1:2:3::/64".parse().unwrap()]);
    let policy = Arc::new(policy);
    let resolver = GuardedResolver::new(Arc::new(lookup), policy.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    tokio::spawn(EgressProxy::new(policy, resolver).serve(listener, stop.clone()));
    let c = client(&proxy_url);
    for url in ["http://own.test/", "http://[2600:1:2:3::9]/"] {
        let response = c.get(url).send().await.unwrap();
        assert_eq!(response.status(), 403, "{url}");
        assert!(
            response.text().await.unwrap().contains("own network"),
            "{url}"
        );
    }
    assert!(c.get("https://own.test/").send().await.is_err(), "CONNECT");
    stop.cancel();
}

#[tokio::test]
async fn a_gateway_without_ipv6_reaches_dual_stack_sites_by_ipv4_only() {
    let s = site().await;
    let six: IpAddr = "2606:4700::1111".parse().unwrap();
    let lookup = StaticLookup::new()
        .with("both.test", &[six, loopback()])
        .with("six.test", &[six]);
    let allow = vec!["127.0.0.1/32".parse().unwrap()];
    let policy = EgressPolicy::new(true, allow, vec![80, 443, s.port()]).without_ipv6();
    let policy = Arc::new(policy);
    let resolver = GuardedResolver::new(Arc::new(lookup), policy.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    tokio::spawn(EgressProxy::new(policy, resolver).serve(listener, stop.clone()));
    let c = client(&proxy_url);
    let ok = c.get(s.url_on("both.test", "/ok")).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    for url in ["http://six.test/", "http://[2606:4700::1111]/"] {
        assert_eq!(c.get(url).send().await.unwrap().status(), 403, "{url}");
    }
    stop.cancel();
}
