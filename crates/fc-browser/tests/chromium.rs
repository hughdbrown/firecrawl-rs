//! M6: the engine against a real Chromium behind the gateway — SPA rendering, login with
//! persistent profiles, infinite scroll, ad blocking, screenshots, PDF and emulation.
//!
//! Gated: `FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-browser --run-ignored only`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::response::Html;
use axum::routing::get;
use common::{Site, enabled, host_ip, settings};
use fc_adblock::AdBlocker;
use fc_browser::{
    BrowserBackend, ChromiumBackend, ContainerIsolation, PageSpec, ProfileSpec, RenderRequest,
    render,
};
use fc_core::scrape::{Action, Location, ScreenshotSpec};
use fc_policy::EgressPolicy;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const SPA: &str = r#"<!doctype html><html><head><title>SPA</title><meta name="viewport" content="width=device-width, initial-scale=1"></head><body><div id="root">loading</div>
<script>fetch('/api/items').then(r => r.json()).then(items => {
  document.getElementById('root').innerHTML = '<ul id="list">' + items.map(i => '<li>' + i + '</li>').join('') + '</ul>';
});</script></body></html>"#;

const LOGIN: &str = r#"<!doctype html><html><head><title>Login</title></head><body>
<div id="state"></div>
<form id="f"><input id="user" name="user"><button id="go" type="submit">Sign in</button></form>
<script>
const show = () => { const m = document.cookie.match(/user=([^;]+)/); document.getElementById('state').textContent = m ? 'welcome ' + m[1] : 'signed out'; };
document.getElementById('f').addEventListener('submit', e => { e.preventDefault();
  document.cookie = 'user=' + document.getElementById('user').value + '; max-age=86400; path=/';
  localStorage.setItem('seen', 'yes'); show(); });
show();
</script></body></html>"#;

const SCROLL: &str = r#"<!doctype html><html><head><title>Feed</title><style>.item{height:600px}</style></head><body>
<div id="feed"></div>
<script>
let n = 0; const add = () => { for (let i = 0; i < 3; i++) { const d = document.createElement('div'); d.className = 'item'; d.id = 'item-' + (++n); d.textContent = 'item ' + n; document.getElementById('feed').appendChild(d); } };
add(); window.addEventListener('scroll', () => { if (window.innerHeight + window.scrollY >= document.body.offsetHeight - 50 && n < 12) add(); });
</script></body></html>"#;

const ADS: &str = r#"<!doctype html><html><head><title>Ads</title>
<script src="/ads/tracker.js"></script></head><body>
<div id="cookie-banner" class="cookie-consent">We use cookies</div>
<p id="content">Real content</p>
<script>document.getElementById('content').dataset.ads = String(!!window.__adsLoaded);</script>
</body></html>"#;

const STYLED: &str = r#"<!doctype html><html><head><title>Brand</title><style>
body{background:#ffffff;color:#222222;font-family:Georgia,serif;font-size:16px;margin:0;padding:16px}
h1{font-size:40px;color:#0a58ca} button{background:#0a58ca;color:#ffffff;border-radius:6px;padding:8px 16px}
.tall{height:3000px}
</style></head><body><h1>Brand</h1><p>Paragraph text for the body copy.</p><button>Buy</button><div class="tall"></div></body></html>"#;

fn router() -> Router {
    Router::new()
        .route("/spa", get(|| async { Html(SPA) }))
        .route(
            "/api/items",
            get(|| async { axum::Json(json!(["alpha", "beta", "gamma"])) }),
        )
        .route("/login", get(|| async { Html(LOGIN) }))
        .route("/scroll", get(|| async { Html(SCROLL) }))
        .route("/ads", get(|| async { Html(ADS) }))
        .route(
            "/ads/tracker.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    "window.__adsLoaded = true;",
                )
            }),
        )
        .route("/styled", get(|| async { Html(STYLED) }))
        .route(
            "/echo",
            get(|headers: HeaderMap| async move {
                let token = headers
                    .get("x-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("none")
                    .to_string();
                let ua = headers
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let lang = headers
                    .get("accept-language")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                (
                    [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
                    axum::Json(json!({ "token": token, "ua": ua, "lang": lang })),
                )
            }),
        )
}

/// A backend whose page-level policy matches the gateway's, as in production.
fn backend(site: &Site, host: &str, adblock: Option<Arc<AdBlocker>>) -> ChromiumBackend {
    let mut s = settings(site.port, host);
    // A second name for the same fixture: a different origin for the header-scoping check.
    s.gateway_hosts
        .push(("other.test".into(), host.to_string()));
    let policy = Arc::new(EgressPolicy::new(
        true,
        vec![format!("{host}/32").parse().unwrap()],
        s.allowed_ports.clone(),
    ));
    ChromiumBackend::new(ContainerIsolation::new(s), policy, adblock, 4, 1)
}

fn request(site: &Site, path: &str) -> RenderRequest {
    RenderRequest {
        url: site.url(path),
        spec: PageSpec::default(),
        wait_for: Duration::ZERO,
        timeout: Duration::from_secs(45),
        actions: Vec::new(),
        before_actions: None,
        screenshot: None,
        style_dump: false,
        max_screenshot_pixels: 50_000_000,
    }
}

fn png_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    let be = |i: usize| u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    (be(16), be(20))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn renders_spas_runs_actions_and_captures_screenshots_and_pdfs() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let host = host_ip();
    let site = Site::start(router()).await;
    let backend = backend(&site, &host, None);
    let cancel = CancellationToken::new();

    // SPA: the content exists only after the page's script fetched and rendered it.
    let out = render(&backend, &request(&site, "/spa"), &cancel)
        .await
        .unwrap();
    assert_eq!(out.navigation.status, 200);
    assert!(
        out.html
            .contains("<li>alpha</li><li>beta</li><li>gamma</li>"),
        "{}",
        out.html
    );

    // Infinite scroll: each scroll action loads more items; `wait` sees them arrive.
    let mut req = request(&site, "/scroll");
    req.actions = vec![
        Action::Scroll {
            down: true,
            selector: None,
        },
        Action::Scroll {
            down: true,
            selector: None,
        },
        Action::Scroll {
            down: true,
            selector: None,
        },
        Action::Scroll {
            down: true,
            selector: None,
        },
        Action::Wait {
            duration: None,
            selector: Some("#item-6".into()),
        },
        Action::Scrape,
        Action::ExecuteJavascript {
            script: "document.querySelectorAll('.item').length".into(),
        },
        Action::Scroll {
            down: false,
            selector: None,
        },
    ];
    let out = render(&backend, &req, &cancel).await.unwrap();
    assert!(
        out.actions.javascript_returns[0].as_u64().unwrap() >= 6,
        "{:?}",
        out.actions.javascript_returns
    );
    assert!(out.actions.scrapes[0].1.contains("item-6"));
    assert!(out.actions.scrapes[0].0.ends_with("/scroll"));

    // Screenshots (viewport, full page, JPEG quality, custom viewport) and PDF.
    let mut req = request(&site, "/styled");
    req.screenshot = Some(ScreenshotSpec {
        full_page: true,
        ..ScreenshotSpec::default()
    });
    req.style_dump = true;
    req.actions = vec![
        Action::Screenshot(ScreenshotSpec::default()),
        Action::Screenshot(ScreenshotSpec {
            quality: Some(60),
            ..ScreenshotSpec::default()
        }),
        Action::Screenshot(ScreenshotSpec {
            viewport: Some((640, 480)),
            ..ScreenshotSpec::default()
        }),
        Action::GeneratePdf {
            format: Some("A4".into()),
            landscape: true,
            scale: None,
        },
    ];
    let out = render(&backend, &req, &cancel).await.unwrap();
    assert_eq!(
        png_size(&out.actions.screenshots[0]),
        (1280, 800),
        "default desktop viewport"
    );
    assert_eq!(
        &out.actions.screenshots[1][..2],
        &[0xFF, 0xD8],
        "quality selects JPEG"
    );
    assert_eq!(
        png_size(&out.actions.screenshots[2]),
        (640, 480),
        "custom viewport"
    );
    let (w, h) = png_size(out.screenshot.as_ref().unwrap());
    assert!(
        w == 1280 && h > 3000,
        "full page captures the whole document: {w}x{h}"
    );
    assert_eq!(&out.actions.pdfs[0][..5], b"%PDF-");
    // The style dump feeds `branding`.
    let branding = fc_extract::branding_from_styles(out.style_dump.as_ref().unwrap());
    assert_eq!(branding["colors"]["background"], "#ffffff", "{branding}");
    assert_eq!(
        branding["components"]["buttonPrimary"]["background"], "#0a58ca",
        "{branding}"
    );
    assert_eq!(
        branding["typography"]["fontFamilies"]["primary"], "Georgia",
        "{branding}"
    );

    // The pixel budget caps a full-page capture.
    let mut req = request(&site, "/styled");
    req.screenshot = Some(ScreenshotSpec {
        full_page: true,
        ..ScreenshotSpec::default()
    });
    req.max_screenshot_pixels = 1280 * 1000;
    let out = render(&backend, &req, &cancel).await.unwrap();
    assert_eq!(png_size(out.screenshot.as_ref().unwrap()), (1280, 1000));

    // A selector that never appears is a timeout naming the action.
    let mut req = request(&site, "/spa");
    req.timeout = Duration::from_secs(4);
    req.actions = vec![Action::Wait {
        duration: None,
        selector: Some("#never".into()),
    }];
    let err = render(&backend, &req, &cancel).await.unwrap_err();
    assert_eq!(err.code.as_str(), "SCRAPE_TIMEOUT", "{err}");

    // A click on a missing element is a caller error naming the action.
    let mut req = request(&site, "/spa");
    req.actions = vec![Action::Click {
        selector: "#missing".into(),
        all: false,
    }];
    let err = render(&backend, &req, &cancel).await.unwrap_err();
    assert!(err.message.starts_with("actions[0]:"), "{err}");
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn emulation_headers_and_ad_blocking_apply_per_page() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let host = host_ip();
    let site = Site::start(router()).await;
    let blocker = Arc::new(AdBlocker::from_lists(&["/ads/tracker.js\n"]));
    let backend = backend(&site, &host, Some(blocker));
    let cancel = CancellationToken::new();
    let port = site.port;

    // Mobile + location emulation, a caller user agent, and caller headers scoped to the
    // navigation's origin (a second origin for the same server must not receive them).
    let mut req = request(&site, "/spa");
    req.spec = PageSpec {
        user_agent: Some("ferrocrawl-test/1.0".into()),
        accept_language: Some("de-DE,de;q=0.9".into()),
        mobile: true,
        location: Some(Location {
            country: "DE".into(),
            languages: vec!["de-DE".into()],
        }),
        headers: [("X-Token".to_string(), "secret".to_string())].into(),
        ..PageSpec::default()
    };
    req.actions = vec![Action::ExecuteJavascript {
        script: format!(
            "(async () => ({{ \
               width: window.innerWidth, touch: navigator.maxTouchPoints > 0, ua: navigator.userAgent, \
               tz: Intl.DateTimeFormat().resolvedOptions().timeZone, lang: navigator.language, \
               same: await fetch('/echo').then(r => r.json()), \
               cross: await fetch('http://other.test:{port}/echo').then(r => r.json()) }}))()"
        ),
    }];
    let out = render(&backend, &req, &cancel).await.unwrap();
    let v = &out.actions.javascript_returns[0];
    assert_eq!(v["width"], 390, "{v}");
    assert_eq!(v["touch"], true, "{v}");
    assert_eq!(v["ua"], "ferrocrawl-test/1.0", "{v}");
    assert_eq!(v["tz"], "Europe/Berlin", "{v}");
    assert_eq!(v["lang"], "de-DE", "{v}");
    assert_eq!(v["same"]["token"], "secret", "{v}");
    assert_eq!(v["same"]["ua"], "ferrocrawl-test/1.0", "{v}");
    assert!(
        v["same"]["lang"].as_str().unwrap().starts_with("de-DE"),
        "{v}"
    );
    assert_eq!(
        v["cross"]["token"], "none",
        "caller headers leaked to another origin: {v}"
    );

    // blockAds: the tracker script is refused in the page; without it the script runs.
    let mut req = request(&site, "/ads");
    req.spec.block_ads = true;
    let out = render(&backend, &req, &cancel).await.unwrap();
    assert!(out.html.contains(r#"data-ads="false""#), "{}", out.html);
    assert!(out.blocked_requests >= 1);
    assert_eq!(
        site.server.hits("/ads/tracker.js"),
        0,
        "a blocked request must not leave the browser"
    );
    let out = render(&backend, &request(&site, "/ads"), &cancel)
        .await
        .unwrap();
    assert!(out.html.contains(r#"data-ads="true""#), "{}", out.html);
    assert_eq!(out.blocked_requests, 0);

    // Each page is its own incognito context: state set by one is invisible to the next.
    let mut req = request(&site, "/login");
    req.actions = vec![
        Action::Click {
            selector: "#user".into(),
            all: false,
        },
        Action::Write { text: "ada".into() },
        Action::Press {
            key: "Enter".into(),
        },
        Action::Wait {
            duration: Some(Duration::from_millis(200)),
            selector: None,
        },
    ];
    let out = render(&backend, &req, &cancel).await.unwrap();
    assert!(out.html.contains("welcome ada"), "{}", out.html);
    let out = render(&backend, &request(&site, "/login"), &cancel)
        .await
        .unwrap();
    assert!(
        out.html.contains("signed out"),
        "incognito contexts must not share cookies: {}",
        out.html
    );
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chromium: set FERROCRAWL_BROWSER_TESTS=1 and pass --run-ignored"]
async fn profiles_persist_only_with_save_changes_and_are_separate_per_directory() {
    assert!(
        enabled(),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-Chromium suites"
    );
    let host = host_ip();
    let site = Site::start(router()).await;
    let backend = backend(&site, &host, None);
    let cancel = CancellationToken::new();
    // Under the working directory: the container runtime must be able to mount it.
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let alice = fc_browser::profile_path(root.path(), "alice", "shop");
    let bob = fc_browser::profile_path(root.path(), "bob", "shop");
    let login = |dir: &std::path::Path, save: bool, user: &str| {
        let mut req = request(&site, "/login");
        req.spec.profile = Some(ProfileSpec {
            dir: dir.to_path_buf(),
            save_changes: save,
        });
        req.actions = vec![
            Action::Click {
                selector: "#user".into(),
                all: false,
            },
            Action::Write { text: user.into() },
            Action::Click {
                selector: "#go".into(),
                all: false,
            },
            Action::Wait {
                duration: Some(Duration::from_millis(300)),
                selector: None,
            },
        ];
        req
    };
    let visit = |dir: &std::path::Path| {
        let mut req = request(&site, "/login");
        req.spec.profile = Some(ProfileSpec {
            dir: dir.to_path_buf(),
            save_changes: false,
        });
        req
    };

    // Without saveChanges nothing is written back.
    let out = render(&backend, &login(&alice, false, "ada"), &cancel)
        .await
        .unwrap();
    assert!(out.html.contains("welcome ada"), "{}", out.html);
    let out = render(&backend, &visit(&alice), &cancel).await.unwrap();
    assert!(
        out.html.contains("signed out"),
        "saveChanges=false must not persist: {}",
        out.html
    );

    // With saveChanges the cookie survives into a later session on the same profile...
    let out = render(&backend, &login(&alice, true, "ada"), &cancel)
        .await
        .unwrap();
    assert!(out.html.contains("welcome ada"), "{}", out.html);
    let out = render(&backend, &visit(&alice), &cancel).await.unwrap();
    assert!(
        out.html.contains("welcome ada"),
        "the saved profile was not restored: {}",
        out.html
    );

    // ...and another principal's profile of the same name sees none of it.
    let out = render(&backend, &visit(&bob), &cancel).await.unwrap();
    assert!(
        out.html.contains("signed out"),
        "profiles leaked across principals: {}",
        out.html
    );
    backend.shutdown().await;
}
