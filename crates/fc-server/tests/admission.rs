//! Who may call the listeners: no page in the user's browser, by whatever trick.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod support;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use fc_core::config::Config;
use fc_server::{SERVED_OPERATIONS, admin_router, router};
use fc_testkit::{FixtureServer, test_config};
use serde_json::{Value, json};
use support::{App, Setup};
use tower::ServiceExt as _;

async fn app(config: Config) -> App {
    Setup::without_llm(config).start().await
}

type Headers<'a> = &'a [(&'a str, &'a str)];

async fn send(
    app: &Router,
    verb: &str,
    path: &str,
    headers: Headers<'_>,
    body: &str,
) -> (u16, Value) {
    let mut request = Request::builder().method(verb).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin"),
        "no page may read an answer"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

const ID: &str = "019a0000-0000-7000-8000-000000000001";

/// Every served operation with an ID filled in, and the routes outside the API.
fn routes() -> Vec<(&'static str, String)> {
    let mut routes: Vec<_> = SERVED_OPERATIONS
        .iter()
        .map(|(verb, path)| {
            let path = path
                .split('/')
                .map(|s| if s.starts_with('{') { ID } else { s });
            (*verb, path.collect::<Vec<_>>().join("/"))
        })
        .collect();
    for path in ["/livez", "/health", "/readyz", "/nowhere", "/v2/nowhere"] {
        routes.push(("GET", path.into()));
    }
    for path in links() {
        routes.push(("GET", path));
    }
    routes
}

fn links() -> Vec<String> {
    [
        format!("/v2/files/{ID}"),
        format!("/v2/interact/{ID}/cdp"),
        format!("/v2/interact/{ID}/live"),
        format!("/v2/interact/{ID}/live/ws"),
    ]
    .into()
}

const JSON: (&str, &str) = ("content-type", "application/json");

#[tokio::test]
async fn a_name_that_is_not_ours_reaches_nothing() {
    let app = app(test_config(&[])).await;
    let app = router(app.state.clone());
    for (verb, path) in routes() {
        for host in [
            "rebind.evil.example",
            "rebind.evil.example:3002",
            "192.168.1.5:3002",
            "",
        ] {
            let (status, body) = send(&app, verb, &path, &[("host", host), JSON], "{}").await;
            assert_eq!(status, 403, "{verb} {path} {host}: {body}");
            assert_eq!(body["code"], "FORBIDDEN");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("server.allowed_hosts")
            );
        }
        let (status, _) = send(&app, verb, &path, &[JSON], "{}").await;
        assert_eq!(status, 403, "{verb} {path} without a Host");
        let two = [("host", "localhost"), ("host", "evil.example")];
        assert_eq!(
            send(&app, verb, &path, &two, "").await.0,
            403,
            "{path} with two"
        );
    }
    // A request target that names its host.
    let (status, _) = send(
        &app,
        "GET",
        "http://evil.example/livez",
        &[("host", "localhost")],
        "",
    )
    .await;
    assert_eq!(status, 403);
    for host in [
        "127.0.0.1:3002",
        "localhost:3002",
        "[::1]:3002",
        "LocalHost:8080",
    ] {
        let (status, _) = send(&app, "GET", "/livez", &[("host", host)], "").await;
        assert_eq!(status, 200, "{host}");
    }
}

#[tokio::test]
async fn the_admin_listener_is_guarded_too() {
    let app = app(test_config(&[])).await;
    let admin = admin_router(app.state.clone());
    for headers in [
        &[][..],
        &[("host", "rebind.evil.example:3003")],
        &[
            ("host", "localhost:3003"),
            ("origin", "http://evil.example"),
        ],
    ] {
        for path in ["/metrics", "/nowhere"] {
            let (status, _) = send(&admin, "GET", path, headers, "").await;
            assert_eq!(status, 403, "{path} {headers:?}");
        }
    }
    let (status, _) = send(&admin, "GET", "/metrics", &[("host", "127.0.0.1:3003")], "").await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_page_of_another_origin_reaches_nothing() {
    let app = app(test_config(&[])).await;
    let app = router(app.state.clone());
    for (verb, path) in routes() {
        for origin in [
            "http://evil.example",
            "http://localhost:9999",
            "null",
            "file://",
        ] {
            let headers = [("host", "localhost:3002"), ("origin", origin), JSON];
            let (status, body) = send(&app, verb, &path, &headers, "{}").await;
            assert_eq!(status, 403, "{verb} {path} {origin}: {body}");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("server.allowed_origins")
            );
        }
        // Nor may it ask whether it might.
        let preflight = [
            ("host", "localhost:3002"),
            ("origin", "http://evil.example"),
            ("access-control-request-method", verb),
        ];
        assert_eq!(send(&app, "OPTIONS", &path, &preflight, "").await.0, 403);
    }
}

/// An image, a link or a hidden frame sends no `Origin`, but a browser says where it comes from.
#[tokio::test]
async fn a_request_that_another_site_makes_without_an_origin_reaches_no_operation() {
    let app = app(test_config(&[])).await;
    let app = router(app.state.clone());
    let from = |site: &'static str| [("host", "localhost:3002"), ("sec-fetch-site", site), JSON];
    for (verb, path) in routes() {
        let open = !path.starts_with("/v2/") && path != "/nowhere" || links().contains(&path);
        for site in ["cross-site", "same-site"] {
            let (status, _) = send(&app, verb, &path, &from(site), "{}").await;
            // Files and live views are embedded in other pages, and carry their own token.
            assert_eq!(status == 403, !open, "{verb} {path} {site}: {status}");
        }
        for site in ["same-origin", "none"] {
            let (status, _) = send(&app, verb, &path, &from(site), "{}").await;
            assert_ne!(status, 403, "{verb} {path} {site}");
        }
    }
}

/// What makes a browser ask first, if everything else should fail.
#[tokio::test]
async fn bodies_need_their_content_type() {
    let site = FixtureServer::start(Router::new().route("/a", get(|| async { "x" }))).await;
    let app = app(test_config(&[site.port()])).await;
    let app = router(app.state.clone());
    let body = json!({"url": site.url("/a").as_str()}).to_string();
    let host = ("host", "localhost:3002");
    for (verb, path) in SERVED_OPERATIONS.iter().filter(|(verb, _)| *verb != "GET") {
        let path = path
            .replace("{jobId}", ID)
            .replace("{sessionId}", ID)
            .replace("{id}", ID);
        for kind in [
            "text/plain",
            "text/plain; x=application/json",
            "application/x-www-form-urlencoded",
            "application/jsonp",
            "",
        ] {
            let (status, body) =
                send(&app, verb, &path, &[host, ("content-type", kind)], &body).await;
            assert_eq!(status, 415, "{verb} {path} {kind}: {body}");
            assert_eq!(body["code"], "UNSUPPORTED_MEDIA_TYPE");
        }
        assert_eq!(
            send(&app, verb, &path, &[host], &body).await.0,
            415,
            "{verb} {path}"
        );
        let form = ("content-type", "multipart/form-data; boundary=x");
        let (status, _) = send(&app, verb, &path, &[host, form], &body).await;
        assert_eq!(status == 415, path != "/v2/parse", "{verb} {path}");
    }
    assert_eq!(site.hits("/a"), 0);
    for kind in [
        "application/json",
        "application/json; charset=utf-8",
        "Application/JSON",
    ] {
        let headers = [host, ("content-type", kind)];
        let (status, body) = send(&app, "POST", "/v2/scrape", &headers, &body).await;
        assert_eq!(status, 200, "{kind}: {body}");
    }
    // Without a body there is nothing to have a type.
    let (status, _) = send(&app, "DELETE", &format!("/v2/crawl/{ID}"), &[host], "").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn the_configured_names_and_origins_are_known() {
    let mut config = test_config(&[]);
    config.server.public_base_url = "https://scrape.example:8443/api".into();
    config.server.artifact_origin = "https://files.example".into();
    config.server.allowed_hosts = vec!["box.local".into()];
    config.server.allowed_origins = vec!["https://app.example".into()];
    let app = app(config).await;
    let (public, admin) = (router(app.state.clone()), admin_router(app.state.clone()));
    for host in [
        "scrape.example",
        "files.example",
        "box.local:3002",
        "localhost",
    ] {
        assert_eq!(
            send(&public, "GET", "/readyz", &[("host", host)], "")
                .await
                .0,
            200,
            "{host}"
        );
        let (status, _) = send(&admin, "GET", "/metrics", &[("host", host)], "").await;
        assert_eq!(status, 200, "{host}");
    }
    for (host, origin, want) in [
        ("localhost:3002", "https://app.example", 200),
        ("localhost:3002", "https://scrape.example:8443", 200),
        // A page the server itself served, through a proxy and directly.
        ("scrape.example:8443", "https://scrape.example:8443", 200),
        ("localhost:3002", "http://localhost:3002", 200),
        // Files are kept on an origin of their own because they are not trusted.
        ("localhost:3002", "https://files.example", 403),
        ("localhost:3002", "https://scrape.example", 403),
    ] {
        let headers = [
            ("host", host),
            ("origin", origin),
            ("sec-fetch-site", "cross-site"),
        ];
        let (status, _) = send(&public, "GET", "/v2/crawl/active", &headers, "").await;
        assert_eq!(status, want, "{host} {origin}");
    }
}

/// On every address of a machine, behind keys.
#[tokio::test]
async fn a_shared_server_is_reached_by_address_and_by_its_configured_names() {
    let mut config = test_config(&[]);
    config.security.profile = fc_core::config::SecurityProfile::Shared;
    config.server.bind = "0.0.0.0:3002".parse().unwrap();
    config.server.public_base_url = "http://scrape.example:3002".into();
    config.server.api_keys.push(fc_core::config::ApiKeyConfig {
        principal: "alice".into(),
        key_sha256: support::sha256_hex("fc-alice"),
    });
    let app = app(config).await;
    let app = router(app.state.clone());
    let key = ("authorization", "Bearer fc-alice");
    for (host, want) in [
        ("192.168.1.5:3002", StatusCode::OK),
        ("[fd00::5]:3002", StatusCode::OK),
        ("scrape.example:3002", StatusCode::OK),
        ("127.0.0.1:3002", StatusCode::OK),
        ("other.example:3002", StatusCode::FORBIDDEN),
    ] {
        let (status, body) =
            send(&app, "GET", "/v2/crawl/active", &[("host", host), key], "").await;
        assert_eq!(status, want, "{host}: {body}");
    }
    let (status, _) = send(
        &app,
        "GET",
        "/v2/crawl/active",
        &[("host", "192.168.1.5")],
        "",
    )
    .await;
    assert_eq!(status, 401);
}
