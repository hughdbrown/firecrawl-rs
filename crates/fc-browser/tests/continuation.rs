//! M12 groundwork against a real Chromium and a real container runtime: carrying state between
//! contexts, keeping a rendered page open, and sweeping what a killed process left behind.
//!
//! Gated: `FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-browser --run-ignored only`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use common::{RUNTIME, Site, docker, enabled, host_ip, settings};
use fc_browser::instance::sweep_stale;
use fc_browser::{
    BrowserBackend, ChromiumBackend, ContainerIsolation, PageSpec, RenderRequest, render_open,
};
use fc_policy::EgressPolicy;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const PAGE: &str = r#"<!doctype html><html><head><title>State</title></head><body><script>
document.title = 'seen:' + (localStorage.getItem('k') || 'none') + ':' + (sessionStorage.getItem('s') || 'none');
</script></body></html>"#;

fn router() -> Router {
    Router::new()
        .route(
            "/set",
            get(|| async {
                (
                    [(header::SET_COOKIE, "sid=42; HttpOnly; Path=/")],
                    Html(PAGE),
                )
            }),
        )
        .route(
            "/page",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("none")
                    .to_string();
                Html(format!("{PAGE}<p id=c>{cookie}</p>")).into_response()
            }),
        )
}

fn backend(site: &Site, host: &str) -> ChromiumBackend {
    let s = settings(site.port, host);
    let policy = Arc::new(EgressPolicy::new(
        true,
        vec![format!("{host}/32").parse().unwrap()],
        s.allowed_ports.clone(),
    ));
    ChromiumBackend::new(ContainerIsolation::new(s), policy, None, 4, 1)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn state_moves_to_a_new_context_and_is_restored_only_once() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let site = Site::start(router()).await;
    let backend = backend(&site, &host_ip());
    let wait = Duration::from_secs(20);
    let request = RenderRequest {
        url: site.url("/set"),
        spec: PageSpec::default(),
        wait_for: Duration::ZERO,
        timeout: Duration::from_secs(60),
        actions: Vec::new(),
        before_actions: None,
        screenshot: None,
        style_dump: false,
        max_screenshot_pixels: 1_000_000,
    };
    let before = backend.free_pages().unwrap();
    let (rendered, page) = render_open(&backend, &request, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(rendered.navigation.status, 200);
    assert_eq!(
        backend.free_pages().unwrap(),
        before - 1,
        "the page stays open and counts against the pool"
    );
    page.evaluate("localStorage.setItem('k', 'v1'); sessionStorage.setItem('s', 'v2')")
        .await
        .unwrap();
    let state = page.export_state().await.unwrap();
    page.close().await;
    assert_eq!(state.url, site.url("/set").as_str());
    assert_eq!(state.local_storage["k"], "v1");
    assert_eq!(state.session_storage["s"], "v2");
    assert!(
        state.cookies.iter().any(|c| c["name"] == "sid"),
        "httpOnly cookies are part of the state: {:?}",
        state.cookies
    );

    // A fresh context knows nothing ...
    let fresh = backend.open(&PageSpec::default()).await.unwrap();
    fresh.navigate(&site.url("/page"), wait).await.unwrap();
    let seen = "document.title + '|' + document.getElementById('c').textContent";
    assert_eq!(
        fresh.evaluate(seen).await.unwrap(),
        json!("seen:none:none|none")
    );
    fresh.close().await;
    // ... and one with the state imported knows it before the page's own scripts run.
    let restored = backend.open(&PageSpec::default()).await.unwrap();
    restored.import_state(&state).await.unwrap();
    restored.navigate(&site.url("/page"), wait).await.unwrap();
    assert_eq!(
        restored.evaluate(seen).await.unwrap(),
        json!("seen:v1:v2|sid=42")
    );
    // Later navigations see what the page did since, not the restored snapshot again.
    restored
        .evaluate("localStorage.setItem('k', 'changed')")
        .await
        .unwrap();
    restored.navigate(&site.url("/page"), wait).await.unwrap();
    assert_eq!(
        restored.evaluate("document.title").await.unwrap(),
        json!("seen:changed:v2")
    );
    let access = restored.cdp_access().unwrap();
    assert!(access.context.is_some(), "a shared-browser context");
    assert!(access.ws_url.starts_with("ws://127.0.0.1:"));
    restored.close().await;
    backend.shutdown().await;
}

/// A saving page keeps its profile's lock for as long as it is open. Readers use the profile as
/// it was last saved, at once, and see the changes after the save.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn readers_do_not_wait_for_a_saving_session() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let site = Site::start(router()).await;
    let mut s = settings(site.port, &host_ip());
    s.slots = 3;
    let policy = Arc::new(EgressPolicy::new(
        true,
        s.allow_cidrs.iter().map(|c| c.parse().unwrap()).collect(),
        s.allowed_ports.clone(),
    ));
    let backend = ChromiumBackend::new(ContainerIsolation::new(s), policy, None, 4, 2);
    let root = tempfile::tempdir().unwrap();
    let spec = |save| PageSpec {
        profile: Some(fc_browser::ProfileSpec {
            dir: root.path().join("profile"),
            save_changes: save,
        }),
        ..PageSpec::default()
    };
    let wait = Duration::from_secs(20);
    let writer = backend.open(&spec(true)).await.unwrap();
    writer.navigate(&site.url("/page"), wait).await.unwrap();
    writer
        .evaluate("localStorage.setItem('k', 'written')")
        .await
        .unwrap();
    let reader = tokio::time::timeout(Duration::from_secs(60), backend.open(&spec(false)))
        .await
        .expect("a reader must not wait for the writer")
        .unwrap();
    reader.navigate(&site.url("/page"), wait).await.unwrap();
    assert_eq!(
        reader.evaluate("document.title").await.unwrap(),
        json!("seen:none:none")
    );
    reader.close().await;
    writer.close().await;
    let later = backend.open(&spec(false)).await.unwrap();
    later.navigate(&site.url("/page"), wait).await.unwrap();
    assert_eq!(
        later.evaluate("document.title").await.unwrap(),
        json!("seen:written:none")
    );
    later.close().await;
    backend.shutdown().await;
}

fn exists(kind: &[&str], name: &str) -> bool {
    let mut args = kind.to_vec();
    args.push(name);
    Command::new(RUNTIME)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

/// Containers whose owner is gone are removed; those of live processes, of other hosts and of
/// anything unlabelled are left alone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn stale_containers_and_networks_are_swept_and_live_ones_are_not() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let dir = tempfile::tempdir().unwrap();
    let tag = format!("{:08x}", std::process::id() ^ 0x5eed_1234);
    let host = String::from_utf8(Command::new("hostname").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let dead = dir.path().join("dead.lock");
    // Held until everything exists: other test processes sweep too.
    let dying = std::fs::File::create(&dead).unwrap();
    dying.lock().unwrap();
    let live = dir.path().join("live.lock");
    let held = std::fs::File::create(&live).unwrap();
    held.lock().unwrap();
    let lock = |path: &std::path::Path| format!("ferrocrawl.lock={}", path.display());
    let on = |name: &str| format!("ferrocrawl.host={name}");
    let network = format!("ferrocrawl-sweep-net-{tag}");
    docker(&[
        "network",
        "create",
        "--internal",
        "--label",
        &lock(&dead),
        "--label",
        &on(&host),
        &network,
    ]);
    let [dead_volume, live_volume] = [("dead", &dead), ("live", &live)].map(|(name, owner)| {
        let full = format!("ferrocrawl-sweep-vol-{name}-{tag}");
        let (owner, here) = (lock(owner), on(&host));
        docker(&[
            "volume", "create", "--label", &owner, "--label", &here, &full,
        ]);
        full
    });
    let image = fc_core::config::Config::default().browser.image;
    let start = |name: &str, labels: &[String]| {
        let full = format!("ferrocrawl-sweep-{name}-{tag}");
        let mut args = vec!["run", "-d", "--name", &full, "--entrypoint", "sleep"];
        for label in labels {
            args.extend(["--label", label]);
        }
        args.extend([image.as_str(), "300"]);
        docker(&args);
        full
    };
    let stale = start("stale", &[lock(&dead), on(&host)]);
    docker(&["network", "connect", &network, &stale]);
    let owned = start("owned", &[lock(&live), on(&host)]);
    let elsewhere = start("elsewhere", &[lock(&dead), on("another-host")]);
    let unlabelled = start("unlabelled", &[]);

    sweep_stale(RUNTIME).await;
    assert!(exists(&["inspect"], &stale), "its owner is still alive");
    drop(dying);
    sweep_stale(RUNTIME).await;
    let state = [
        exists(&["inspect"], &stale),
        exists(&["network", "inspect"], &network),
        exists(&["volume", "inspect"], &dead_volume),
        exists(&["volume", "inspect"], &live_volume),
        exists(&["inspect"], &owned),
        exists(&["inspect"], &elsewhere),
        exists(&["inspect"], &unlabelled),
    ];
    for name in [&stale, &owned, &elsewhere, &unlabelled] {
        let _ = Command::new(RUNTIME).args(["rm", "-f", name]).output();
    }
    let _ = Command::new(RUNTIME)
        .args(["network", "rm", &network])
        .output();
    let volumes = [dead_volume.as_str(), &live_volume];
    let _ = Command::new(RUNTIME)
        .args(["volume", "rm", "-f"])
        .args(volumes)
        .output();
    assert_eq!(state, [false, false, false, true, true, true, true]);
}
