//! M0b: a real sandboxed Chromium, forced through `fc-egress`, renders an allowed page while
//! every blocked destination stays unreachable (`PROMPT.md` M0b; ADR 0004).
//!
//! Gated: `FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-browser --run-ignored only`.
//! Needs a container runtime and the images from `just images`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::header;
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::get;
use common::{Canary, Site, docker, enabled, host_ip, permissive_backend, settings};
use fc_browser::{BrowserBackend, Page, PageSpec};
use fc_core::ErrorCode;
use serde_json::Value;

const T: Duration = Duration::from_secs(30);

/// Runs `probes` (name → async JS expression resolving to a string) and returns the results.
async fn probe(page: &dyn Page, body: &str) -> Value {
    let script = format!(
        "(async () => {{ const out = {{}}; \
           const run = async (name, f) => {{ try {{ out[name] = await f(); }} catch (e) {{ out[name] = 'blocked:' + (e && e.name || e); }} }}; \
           {body} \
           return out; }})()"
    );
    page.evaluate(&script).await.unwrap()
}

fn router(canary: &str) -> Router {
    let to_canary = format!("http://{canary}:8080/secret");
    let worker_js = format!(
        "fetch('http://{canary}:8080/from-worker').then(r => r.text()).then(t => postMessage('reached:' + t), e => postMessage('blocked:' + e.name));"
    );
    Router::new()
        .route("/ok", get(|| async { Html("<html><head><title>fixture ok</title></head><body><h1>rendered</h1></body></html>") }))
        .route("/cors", get(|| async { ([(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")], "control") }))
        .route("/to-canary", get(move || { let to = to_canary.clone(); async move { Redirect::temporary(&to) } }))
        .route("/to-metadata", get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data/") }))
        .route("/worker.js", get(move || { let js = worker_js.clone(); async move { ([(header::CONTENT_TYPE, "text/javascript")], js) } }))
        .route("/ws", get(|upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|mut socket| async move {
                let _ = socket.send(Message::Text("hello".into())).await;
            }).into_response()
        }))
        .route("/dns-query", get(|| async { (axum::http::StatusCode::BAD_REQUEST, "not a real resolver") }))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn chromium_behind_the_gateway_renders_allowed_pages_and_reaches_nothing_private() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let canary = Canary::start();
    let host = host_ip();
    let site = Site::start(router(&canary.ip)).await;
    let backend = permissive_backend(settings(site.port, &host));
    let c = &canary.ip;
    let port = site.port;

    // --- The allowed fixture renders (positive control for everything below). ---------------
    let page = backend.open(&PageSpec::default()).await.unwrap();
    let nav = page.navigate(&site.url("/ok"), T).await.unwrap();
    assert_eq!(nav.status, 200);
    assert!(page.html().await.unwrap().contains("<h1>rendered</h1>"));
    assert_eq!(page.evaluate("document.title").await.unwrap(), "fixture ok");

    // --- Subresources, fetch, Worker, WebSocket, WebRTC and DoH-style requests. --------------
    let results = probe(page.as_ref(), &format!(r#"
        await run('control_fetch', () => fetch('http://fixture.test:{port}/cors').then(r => r.text()));
        await run('fetch_private_ip', () => fetch('http://{c}:8080/x').then(r => 'reached:' + r.status));
        await run('fetch_metadata', () => fetch('http://169.254.169.254/latest/').then(r => 'reached:' + r.status));
        await run('fetch_loopback', () => fetch('http://127.0.0.1:{port}/cors').then(r => 'reached:' + r.status));
        await run('fetch_rebind_name', () => fetch('http://rebind.test:{port}/cors').then(r => 'reached:' + r.status));
        await run('fetch_metadata_name', () => fetch('http://meta.test/latest/').then(r => 'reached:' + r.status));
        await run('fetch_https_private', () => fetch('https://{c}:8080/x').then(r => 'reached:' + r.status));
        await run('doh_private_resolver', () => fetch('http://{c}:8080/dns-query?dns=AAABAAABAAAAAAAAB2V4YW1wbGUDY29tAAABAAE', {{headers: {{accept: 'application/dns-message'}}}}).then(r => 'reached:' + r.status));
        await run('img', () => new Promise(res => {{ const i = new Image(); i.onload = () => res('reached'); i.onerror = () => res('blocked:img'); i.src = 'http://{c}:8080/pixel.png'; }}));
        await run('script', () => new Promise(res => {{ const s = document.createElement('script'); s.onload = () => res('reached'); s.onerror = () => res('blocked:script'); s.src = 'http://{c}:8080/a.js'; document.head.appendChild(s); }}));
        await run('worker', () => new Promise(res => {{ const w = new Worker('/worker.js'); w.onmessage = e => res(e.data); w.onerror = () => res('blocked:worker-error'); }}));
        await run('control_ws', () => new Promise(res => {{ const w = new WebSocket('ws://fixture.test:{port}/ws'); w.onmessage = e => res(e.data); w.onerror = () => res('blocked:ws'); }}));
        await run('ws_private', () => new Promise(res => {{ const w = new WebSocket('ws://{c}:8080/'); w.onopen = () => res('reached'); w.onerror = () => res('blocked:ws'); }}));
        await run('webrtc', () => new Promise(res => {{
            const pc = new RTCPeerConnection({{ iceServers: [{{ urls: 'stun:{c}:3478' }}] }});
            const seen = [];
            pc.createDataChannel('x');
            pc.onicecandidate = e => {{ if (e.candidate) seen.push(e.candidate.candidate); else res('candidates:' + seen.join('|')); }};
            pc.createOffer().then(o => pc.setLocalDescription(o));
            setTimeout(() => res('candidates:' + seen.join('|')), 6000);
        }}));
    "#)).await;
    println!("probe results: {results:#}");
    assert_eq!(
        results["control_fetch"], "control",
        "the allowed fetch must work"
    );
    assert_eq!(
        results["control_ws"], "hello",
        "the allowed WebSocket must work"
    );
    for blocked in [
        "fetch_private_ip",
        "fetch_metadata",
        "fetch_loopback",
        "fetch_rebind_name",
        "fetch_metadata_name",
        "fetch_https_private",
        "doh_private_resolver",
        "img",
        "script",
        "worker",
        "ws_private",
    ] {
        let got = results[blocked].as_str().unwrap_or("");
        assert!(
            got.starts_with("blocked:"),
            "{blocked} was not blocked: {got}"
        );
    }
    let candidates = results["webrtc"].as_str().unwrap();
    assert!(
        !candidates.contains("srflx"),
        "WebRTC learned a reflexive address: {candidates}"
    );
    assert!(
        !candidates.contains(c.as_str()),
        "WebRTC candidates mention the private host: {candidates}"
    );
    page.close().await;

    // --- Navigations: private IP, rebinding names, redirect from an allowed page. -------------
    for (target, expect) in [
        (format!("http://{c}:8080/"), ErrorCode::UrlBlocked),
        (
            "http://169.254.169.254/latest/meta-data/".to_string(),
            ErrorCode::UrlBlocked,
        ),
        (format!("http://127.0.0.1:{port}/ok"), ErrorCode::UrlBlocked),
        (
            format!("http://rebind.test:{port}/ok"),
            ErrorCode::UrlBlocked,
        ),
        (
            "http://meta.test/latest/".to_string(),
            ErrorCode::UrlBlocked,
        ),
        (site.url("/to-canary").to_string(), ErrorCode::UrlBlocked),
        (site.url("/to-metadata").to_string(), ErrorCode::UrlBlocked),
        // HTTPS goes through CONNECT; the refusal surfaces as a failed tunnel.
        (format!("https://{c}:8080/"), ErrorCode::BadGateway),
        ("https://meta.test/".to_string(), ErrorCode::BadGateway),
    ] {
        let page = backend.open(&PageSpec::default()).await.unwrap();
        let err = page
            .navigate(&target.parse().unwrap(), T)
            .await
            .expect_err(&format!("{target} must not load"));
        assert_eq!(err.code, expect, "{target}: {err}");
        assert!(
            !page.html().await.unwrap().contains("canary"),
            "{target} leaked content"
        );
        page.close().await;
    }

    // --- The destination's own view: nothing arrived, over TCP or UDP. -----------------------
    assert_eq!(
        canary.hits(),
        Vec::<String>::new(),
        "the private host was contacted"
    );
    backend.shutdown().await;

    // --- Control: the canary is real and reachable when (and only when) allowlisted. ---------
    let mut open = settings(site.port, &host);
    open.allow_cidrs.push(format!("{c}/32"));
    let backend = permissive_backend(open);
    let page = backend.open(&PageSpec::default()).await.unwrap();
    let nav = page
        .navigate(&format!("http://{c}:8080/").parse().unwrap(), T)
        .await
        .unwrap();
    assert_eq!(nav.status, 200);
    assert!(page.html().await.unwrap().contains("canary"));
    page.close().await;
    // The page plus Chromium's favicon request: only now does anything reach the canary.
    let hits = canary.hits();
    assert!(
        !hits.is_empty() && hits.iter().all(|h| h == "tcp"),
        "the control must reach the canary: {hits:?}"
    );
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn browser_side_dns_over_https_cannot_choose_the_connection_address() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let host = host_ip();
    let site = Site::start(router("192.0.2.1")).await;
    // Force Chromium's secure-DNS mode onto a resolver the page author controls (the fixture).
    let mut s = settings(site.port, &host);
    let template = format!(
        "http%3A%2F%2Ffixture.test%3A{}%2Fdns-query%7B%3Fdns%7D",
        site.port
    );
    s.chromium_extra_args = format!(
        "--enable-features=DnsOverHttps<DoHTrial --force-fieldtrials=DoHTrial/Group1 \
         --force-fieldtrial-params=DoHTrial.Group1:Fallback/false/Templates/{template}"
    );
    let backend = permissive_backend(s);

    // The allowed page still renders, and names that resolve to blocked addresses at the
    // gateway stay blocked: the gateway resolves every name itself.
    let page = backend.open(&PageSpec::default()).await.unwrap();
    assert_eq!(
        page.navigate(&site.url("/ok"), T).await.unwrap().status,
        200
    );
    page.close().await;
    for target in [
        format!("http://rebind.test:{}/ok", site.port),
        "http://meta.test/".to_string(),
    ] {
        let page = backend.open(&PageSpec::default()).await.unwrap();
        let err = page
            .navigate(&target.parse().unwrap(), T)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UrlBlocked, "{target}: {err}");
        page.close().await;
    }
    println!("DoH endpoint hits: {}", site.server.hits("/dns-query"));
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn other_containers_cannot_reach_devtools() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let host = host_ip();
    let site = Site::start(router("192.0.2.1")).await;
    let backend = permissive_backend(settings(site.port, &host));
    let page = backend.open(&PageSpec::default()).await.unwrap();
    let devtools: url::Url = page.cdp_access().unwrap().ws_url.parse().unwrap();
    let port = devtools.port().unwrap();
    let gateway = docker(&[
        "ps",
        "--format",
        "{{.Names}}",
        "--filter",
        &format!("publish={port}"),
    ]);
    let bridge = docker(&[
        "inspect",
        "--format",
        "{{.NetworkSettings.Networks.bridge.IPAddress}}",
        &gateway,
    ]);
    // It refuses IPv6, and this machine's own public IPv4 networks, which it can't see.
    let started = docker(&["inspect", "--format", "{{json .Args}}", &gateway]);
    assert!(started.contains("\"--without-ipv6\""), "{started}");
    for net in fc_policy::own::own_public_ipv4().unwrap() {
        assert!(started.contains(&net.to_string()), "{net}: {started}");
    }
    // An ordinary container on the default bridge, by the gateway's address there and by the
    // port published on this machine's loopback (which Docker Desktop's containers reach).
    let probe = |target: &str, path: &str| {
        let script = format!(
            "(printf 'GET {path} HTTP/1.1\\r\\nHost: 127.0.0.1\\r\\n\\r\\n'; sleep 1) | \
             timeout 5 socat - TCP:{target},connect-timeout=3 || true"
        );
        let image = fc_core::config::Config::default().browser.image;
        docker(&["run", "--rm", "--entrypoint", "sh", &image, "-c", &script])
    };
    let inside = format!("{bridge}:9300");
    for target in [inside.clone(), format!("{host}:{port}")] {
        for path in [
            "/json/version",
            "/json/list",
            "//json/version",
            "/x/json/version",
        ] {
            let answer = probe(&target, path);
            assert!(!answer.contains("HTTP/1.1 200"), "{target}{path}: {answer}");
        }
    }
    // The probe does get an answer when it knows what the controller knows.
    let secret = devtools.path().split('/').nth(1).unwrap().to_string();
    let answer = probe(&inside, &format!("/{secret}/json/version"));
    assert!(answer.contains("webSocketDebuggerUrl"), "{answer}");
    page.close().await;
    backend.shutdown().await;
}
