//! The streamable HTTP transport: who may talk to it, and how.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use common::{Fake, settings};
use fc_core::callers::Callers;
use fc_mcp::http::{Authorize, HttpSettings, router};
use fc_mcp::{McpServer, McpSettings};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

fn app(fake: &Arc<Fake>, settings: McpSettings, authorize: Authorize) -> Router {
    router(
        McpServer::new(fake.clone(), settings),
        HttpSettings {
            callers: Callers::of([127, 0, 0, 1].into())
                .and_hosts(&["MCP.example".into()])
                .and_origins(&["http://localhost:6274".into()]),
            authorize,
            shutdown: CancellationToken::new(),
        },
        "/mcp",
    )
}

fn open() -> Authorize {
    Arc::new(|_| Some("local".into()))
}

/// Two keys, two principals; no key is refused.
fn keyed() -> Authorize {
    Arc::new(|header| match header {
        Some("Bearer alice-key") => Some("alice".into()),
        Some("Bearer bob-key") => Some("bob".into()),
        _ => None,
    })
}

fn request(headers: &[(&str, &str)], body: &Value) -> Request<Body> {
    let mut builder = Request::post("/mcp");
    let defaults = [
        ("host", "127.0.0.1:3004"),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
    ];
    for (name, value) in defaults {
        if !headers.iter().any(|(n, _)| *n == name) {
            builder = builder.header(name, value);
        }
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn init() -> Value {
    json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
           "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})
}

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.unwrap()
}

async fn body(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Open a session and return its ID.
async fn session(app: &Router, headers: &[(&str, &str)]) -> String {
    let response = send(app, request(headers, &init())).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_session_handshake_and_calls() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let app = app(&fake, settings(), open());
    let response = send(&app, request(&[], &init())).await;
    let id = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        body(response).await["result"]["protocolVersion"],
        "2025-06-18"
    );
    let in_session = [
        ("mcp-session-id", id.as_str()),
        ("mcp-protocol-version", "2025-06-18"),
    ];
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(
        send(&app, request(&in_session, &note)).await.status(),
        StatusCode::ACCEPTED
    );
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(
        body(send(&app, request(&in_session, &ping)).await).await["result"],
        json!({})
    );
    // A client that can't stream gets plain JSON; one that can gets an event stream.
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "firecrawl_map", "arguments": {"url": "x.test"}}});
    let mut plain = in_session.to_vec();
    plain.push(("accept", "application/json"));
    let reply = body(send(&app, request(&plain, &call)).await).await;
    assert_eq!(reply["result"]["isError"], false);
    let response = send(&app, request(&in_session, &call)).await;
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let stream = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(stream.contains("event: message\ndata: {"), "{stream}");
    // Ending the session makes its ID unknown.
    let delete = |id: &str| {
        Request::delete("/mcp")
            .header("host", "localhost")
            .header("mcp-session-id", id)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        send(&app, delete(&id)).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&app, delete(&id)).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&app, request(&in_session, &ping)).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn progress_is_streamed_before_the_result() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/crawl", 200, json!({"success": true, "id": "j"}));
    fake.on(
        "GET /v2/crawl/j",
        200,
        json!({"success": true, "status": "scraping", "completed": 0, "total": 2}),
    );
    fake.on(
        "GET /v2/crawl/j",
        200,
        json!({"success": true, "status": "completed", "completed": 2, "total": 2, "data": []}),
    );
    let app = app(&fake, settings(), open());
    let id = session(&app, &[]).await;
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
        "name": "firecrawl_crawl", "arguments": {"url": "x.test"}, "_meta": {"progressToken": 7}}});
    let response = send(&app, request(&[("mcp-session-id", &id)], &call)).await;
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let messages: Vec<Value> = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0]["params"]["progressToken"], 7);
    assert_eq!(
        messages[2]["result"]["structuredContent"]["status"],
        "completed"
    );
}

#[tokio::test]
async fn rebinding_and_foreign_pages_are_refused() {
    let fake = Arc::new(Fake::default());
    let app = app(&fake, settings(), open());
    for (host, status) in [
        ("127.0.0.1:3004", 200),
        ("localhost", 200),
        ("LOCALHOST:1", 200),
        ("[::1]:3004", 200),
        ("mcp.example:443", 200),
        ("evil.example", 403),
        ("127.0.0.1.evil.example", 403),
        ("localhost.evil.example:3004", 403),
        ("", 403),
    ] {
        let response = send(&app, request(&[("host", host)], &init())).await;
        assert_eq!(response.status(), status, "{host}");
    }
    for (origin, status) in [
        ("http://localhost:6274", 200),
        ("http://localhost:3000", 403),
        ("https://evil.example", 403),
        ("http://localhost:6274.evil.example", 403),
        ("null", 403),
    ] {
        let response = send(&app, request(&[("origin", origin)], &init())).await;
        assert_eq!(response.status(), status, "{origin}");
    }
    // Without a Host header at all.
    let bare = Request::post("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(init().to_string()))
        .unwrap();
    assert_eq!(send(&app, bare).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_request_needs_a_valid_key_and_sessions_are_not_shared() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let app = app(&fake, settings(), keyed());
    let response = send(&app, request(&[], &init())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");
    for bad in ["Bearer nope", "alice-key", "Basic alice-key"] {
        let response = send(&app, request(&[("authorization", bad)], &init())).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{bad}");
    }
    let alice = ("authorization", "Bearer alice-key");
    let id = session(&app, &[alice]).await;
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    // Neither no key nor another principal's key reaches alice's session.
    let response = send(&app, request(&[("mcp-session-id", &id)], &ping)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bob = ("authorization", "Bearer bob-key");
    let foreign = send(&app, request(&[bob, ("mcp-session-id", &id)], &ping)).await;
    let unknown = send(&app, request(&[bob, ("mcp-session-id", "x")], &ping)).await;
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    assert_eq!(body(foreign).await, body(unknown).await);
    let missing = send(&app, request(&[alice], &ping)).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    // The API is called with the caller's own key.
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "firecrawl_map", "arguments": {"url": "x.test"}}});
    let response = send(&app, request(&[alice, ("mcp-session-id", &id)], &call)).await;
    to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert_eq!(
        fake.last("POST /v2/map").bearer.as_deref(),
        Some("alice-key")
    );
}

#[tokio::test]
async fn malformed_requests_are_refused() {
    let fake = Arc::new(Fake::default());
    let mut small = settings();
    small.max_message_bytes = 500;
    let app = app(&fake, small, open());
    let id = session(&app, &[]).await;
    let sid = ("mcp-session-id", id.as_str());
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    for (headers, want) in [
        (vec![sid, ("content-type", "text/plain")], 415),
        (vec![sid, ("accept", "text/html")], 406),
        (vec![sid, ("mcp-protocol-version", "1999-01-01")], 400),
    ] {
        let response = send(&app, request(&headers, &ping)).await;
        assert_eq!(response.status(), want, "{headers:?}");
    }
    let big =
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"x": "y".repeat(600)}});
    assert_eq!(
        send(&app, request(&[sid], &big)).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let junk = Request::post("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("mcp-session-id", &id)
        .body(Body::from("{nope"))
        .unwrap();
    let response = send(&app, junk).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body(response).await["error"]["code"], -32700);
    for method in ["GET", "PUT", "OPTIONS"] {
        let request = Request::builder()
            .method(method)
            .uri("/mcp")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let response = send(&app, request).await;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method}"
        );
        assert_eq!(response.headers()["allow"], "POST, DELETE");
    }
}

#[tokio::test]
async fn a_call_is_cancelled_by_a_later_request_of_its_session() {
    let fake = Arc::new(Fake::default());
    fake.hang("POST /v2/scrape");
    let app = app(&fake, settings(), open());
    let (id, other) = (session(&app, &[]).await, session(&app, &[]).await);
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "firecrawl_scrape", "arguments": {"url": "x.test"}}});
    let response = send(&app, request(&[("mcp-session-id", &id)], &call)).await;
    let stop =
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 2}});
    let stream = tokio::spawn(to_bytes(response.into_body(), 1 << 20));
    // Request IDs belong to a session: another one's cancellation does nothing.
    send(&app, request(&[("mcp-session-id", &other)], &stop)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!stream.is_finished());
    send(&app, request(&[("mcp-session-id", &id)], &stop)).await;
    let bytes = tokio::time::timeout(Duration::from_secs(5), stream)
        .await
        .unwrap();
    assert!(
        bytes.unwrap().unwrap().is_empty(),
        "a cancelled call has no response"
    );
}

#[tokio::test]
async fn only_an_initialize_request_opens_a_session() {
    let fake = Arc::new(Fake::default());
    let app = app(&fake, settings(), open());
    for bad in [
        json!({"jsonrpc": "2.0", "method": "initialize"}),
        json!({"id": 1, "method": "initialize"}),
        json!({"jsonrpc": "2.0", "id": null, "method": "initialize"}),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": []}),
    ] {
        let response = send(&app, request(&[], &bad)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
        assert!(!response.headers().contains_key("mcp-session-id"), "{bad}");
    }
}

#[tokio::test]
async fn abandoned_sessions_give_way_to_new_ones_of_the_same_principal() {
    let fake = Arc::new(Fake::default());
    let app = app(&fake, settings(), keyed());
    let (alice, bob) = (
        ("authorization", "Bearer alice-key"),
        ("authorization", "Bearer bob-key"),
    );
    let bobs = session(&app, &[bob]).await;
    let mut ids = Vec::new();
    for _ in 0..257 {
        ids.push(session(&app, &[alice]).await);
    }
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let mut status = Vec::new();
    for (who, id) in [(alice, &ids[0]), (alice, &ids[256]), (bob, &bobs)] {
        let response = send(&app, request(&[who, ("mcp-session-id", id)], &ping)).await;
        status.push(response.status().as_u16());
    }
    assert_eq!(status, [404, 200, 200]);
}

/// What a browser does: a preflight without credentials, then the request, whose answer the page
/// sees only with the right headers.
#[tokio::test]
async fn a_page_of_an_allowed_origin_can_use_the_server() {
    let fake = Arc::new(Fake::default());
    let app = app(&fake, settings(), keyed());
    let preflight = |origin: &str| {
        Request::builder()
            .method("OPTIONS")
            .uri("/mcp")
            .header("host", "localhost:3004")
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization,content-type",
            )
            .body(Body::empty())
            .unwrap()
    };
    let origin = "http://localhost:6274";
    let response = send(&app, preflight(origin)).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let header = |response: &Response, name: &str| {
        response
            .headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_ascii_lowercase())
            .unwrap_or_default()
    };
    assert_eq!(header(&response, "access-control-allow-origin"), origin);
    assert_eq!(header(&response, "vary"), "origin");
    assert!(header(&response, "access-control-allow-methods").contains("delete"));
    let allowed = header(&response, "access-control-allow-headers");
    for name in [
        "authorization",
        "content-type",
        "mcp-session-id",
        "mcp-protocol-version",
    ] {
        assert!(allowed.contains(name), "{name}: {allowed}");
    }
    let sent = [("origin", origin), ("authorization", "Bearer alice-key")];
    let response = send(&app, request(&sent, &init())).await;
    assert_eq!(header(&response, "access-control-allow-origin"), origin);
    assert!(header(&response, "access-control-expose-headers").contains("mcp-session-id"));
    // Errors too, or the page could not tell why.
    let response = send(&app, request(&sent[..1], &init())).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header(&response, "access-control-allow-origin"), origin);
    // Nothing is granted to other origins, and credentials (cookies) to none.
    let response = send(&app, preflight("https://evil.example")).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "access-control-allow-origin"), "");
}
