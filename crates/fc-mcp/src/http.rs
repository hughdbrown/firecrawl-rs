//! The streamable HTTP transport: one endpoint, `POST` to send, `DELETE` to end a session.
//!
//! Every request passes three checks before anything is parsed: the `Host` header must name this
//! server (DNS rebinding), a browser's `Origin` must be allowed, and the API key must be valid
//! when keys are configured (a browser's preflight carries none). Sessions belong to the principal
//! that opened them.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::rpc;
use crate::server::{McpServer, PROTOCOL_VERSIONS, Session, Work};

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
/// Sessions of one principal. Most clients never end theirs.
const MAX_SESSIONS: usize = 256;
const IDLE: Duration = Duration::from_secs(3600);

/// Resolves an `Authorization` header to the principal it belongs to.
pub type Authorize = Arc<dyn Fn(Option<&str>) -> Option<String> + Send + Sync>;

/// Transport options.
#[derive(Clone)]
pub struct HttpSettings {
    /// Names (without port) the server may be addressed by.
    pub allowed_hosts: Vec<String>,
    /// Browser origins that may call it, such as `http://localhost:6274`.
    pub allowed_origins: Vec<String>,
    pub authorize: Authorize,
    /// Cancels every open call when it fires, so that none leaves a job behind.
    pub shutdown: CancellationToken,
}

impl std::fmt::Debug for HttpSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSettings")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_origins", &self.allowed_origins)
            .finish_non_exhaustive()
    }
}

impl HttpSettings {
    /// The names a server bound to `ip` answers to, plus `extra`.
    #[must_use]
    pub fn hosts(ip: IpAddr, extra: &[String]) -> Vec<String> {
        let mut hosts: Vec<String> = extra.iter().map(|h| h.to_ascii_lowercase()).collect();
        if ip.is_loopback() {
            hosts.extend(["127.0.0.1", "localhost", "::1"].map(String::from));
        }
        if !ip.is_unspecified() {
            hosts.push(ip.to_string());
        }
        hosts
    }
}

struct Entry {
    session: Arc<Session>,
    principal: String,
    used: Instant,
}

struct Shared {
    server: Arc<McpServer>,
    settings: HttpSettings,
    sessions: Mutex<HashMap<String, Entry>>,
}

/// The transport's router, serving `path`. Needs a Tokio runtime.
pub fn router(server: Arc<McpServer>, settings: HttpSettings, path: &str) -> Router {
    let shared = Arc::new(Shared {
        server,
        settings,
        sessions: Mutex::default(),
    });
    tokio::spawn({
        let shared = shared.clone();
        async move {
            shared.settings.shutdown.cancelled().await;
            for entry in shared.sessions().values() {
                entry.session.cancel_all();
            }
        }
    });
    Router::new().route(path, any(endpoint)).with_state(shared)
}

/// Why a request goes no further.
#[derive(Debug, Clone, Copy)]
struct Refusal(StatusCode, &'static str);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let body = rpc::error(&Value::Null, rpc::INVALID_REQUEST, self.1);
        let mut response = (self.0, axum::Json(body)).into_response();
        let extra = match self.0 {
            StatusCode::UNAUTHORIZED => Some((header::WWW_AUTHENTICATE, "Bearer")),
            StatusCode::METHOD_NOT_ALLOWED => Some((header::ALLOW, "POST, DELETE")),
            _ => None,
        };
        if let Some((name, value)) = extra {
            response
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        response
    }
}

fn refuse(status: StatusCode, message: &'static str) -> Response {
    Refusal(status, message).into_response()
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// The host without its port, lowercase and without IPv6 brackets.
fn bare_host(authority: &str) -> String {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.to_ascii_lowercase()
}

impl Shared {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The caller's origin, when it is a browser, or the refusal to send.
    fn known_caller(&self, headers: &HeaderMap) -> Result<Option<HeaderValue>, Refusal> {
        let host = text(headers, "host").map(bare_host);
        if !host.is_some_and(|h| self.settings.allowed_hosts.contains(&h)) {
            return Err(Refusal(StatusCode::FORBIDDEN, "Forbidden: unknown Host"));
        }
        let origin = headers.get(header::ORIGIN);
        if let Some(origin) = origin {
            let known = origin.to_str().is_ok_and(|o| {
                self.settings
                    .allowed_origins
                    .iter()
                    .any(|allowed| allowed.trim_end_matches('/').eq_ignore_ascii_case(o))
            });
            if !known {
                return Err(Refusal(StatusCode::FORBIDDEN, "Forbidden: unknown Origin"));
            }
        }
        Ok(origin.cloned())
    }

    /// The caller's principal, or the refusal to send.
    fn principal(&self, headers: &HeaderMap) -> Result<String, Refusal> {
        (self.settings.authorize)(text(headers, "authorization")).ok_or(Refusal(
            StatusCode::UNAUTHORIZED,
            "Unauthorized: Invalid token",
        ))
    }

    /// The caller's session. Unknown and foreign IDs look the same.
    fn session(&self, headers: &HeaderMap, principal: &str) -> Result<Arc<Session>, Refusal> {
        let Some(id) = text(headers, SESSION_HEADER) else {
            return Err(Refusal(
                StatusCode::BAD_REQUEST,
                "Bad Request: missing Mcp-Session-Id",
            ));
        };
        match self.sessions().get_mut(id) {
            Some(entry) if entry.principal == principal => {
                entry.used = Instant::now();
                Ok(entry.session.clone())
            }
            _ => Err(Refusal(StatusCode::NOT_FOUND, "Session not found")),
        }
    }

    fn open_session(&self, principal: &str) -> Result<(String, Arc<Session>), Refusal> {
        let mut sessions = self.sessions();
        sessions.retain(|_, e| e.used.elapsed() < IDLE || e.session.is_busy());
        let own = || sessions.iter().filter(|(_, e)| e.principal == principal);
        if own().count() >= MAX_SESSIONS {
            // Its client, if there still is one, is told to open a new session.
            let idle = own().filter(|(_, e)| !e.session.is_busy());
            let Some(oldest) = idle.min_by_key(|(_, e)| e.used).map(|(id, _)| id.clone()) else {
                return Err(Refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Service Unavailable: too many sessions",
                ));
            };
            sessions.remove(&oldest);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let session = Arc::new(Session::new(self.server.clone()));
        sessions.insert(
            id.clone(),
            Entry {
                session: session.clone(),
                principal: principal.to_string(),
                used: Instant::now(),
            },
        );
        Ok((id, session))
    }
}

async fn endpoint(State(shared): State<Arc<Shared>>, request: Request<Body>) -> Response {
    let origin = match shared.known_caller(request.headers()) {
        Ok(origin) => origin,
        Err(refusal) => return refusal.into_response(),
    };
    let response = match &origin {
        // A preflight carries no credentials.
        Some(_) if request.method() == Method::OPTIONS => preflight(),
        _ => dispatch(&shared, request).await,
    };
    match origin {
        Some(origin) => readable_by(origin, response),
        None => response,
    }
}

async fn dispatch(shared: &Shared, request: Request<Body>) -> Response {
    let principal = match shared.principal(request.headers()) {
        Ok(principal) => principal,
        Err(refusal) => return refusal.into_response(),
    };
    let method = request.method().clone();
    if method == Method::POST {
        post(shared, request, &principal).await
    } else if method == Method::DELETE {
        delete(shared, request.headers(), &principal)
    } else {
        // No server-initiated messages, so there is nothing to GET.
        refuse(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
    }
}

/// What a page of an allowed origin may send.
fn preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, DELETE"),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "authorization, content-type, mcp-protocol-version, mcp-session-id",
            ),
        ],
    )
        .into_response()
}

/// Let the page that sent the request read the answer. The key is in a header, so no cookies.
fn readable_by(origin: HeaderValue, mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(header::VARY, HeaderValue::from_static("origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(SESSION_HEADER),
    );
    response
}

fn delete(shared: &Shared, headers: &HeaderMap, principal: &str) -> Response {
    let session = match shared.session(headers, principal) {
        Ok(session) => session,
        Err(refusal) => return refusal.into_response(),
    };
    if let Some(id) = text(headers, SESSION_HEADER) {
        shared.sessions().remove(id);
    }
    session.cancel_all();
    StatusCode::NO_CONTENT.into_response()
}

async fn post(shared: &Shared, request: Request<Body>, principal: &str) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let json = text(&headers, "content-type").is_some_and(|t| {
        t.trim_start()
            .to_ascii_lowercase()
            .starts_with("application/json")
    });
    if !json {
        return refuse(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported Media Type: send application/json",
        );
    }
    let accept = text(&headers, "accept")
        .unwrap_or("*/*")
        .to_ascii_lowercase();
    let takes = |kind: &str| accept.contains(kind) || accept.contains("*/*");
    if !takes("application/json") && !takes("text/event-stream") {
        return refuse(
            StatusCode::NOT_ACCEPTABLE,
            "Not Acceptable: accept application/json and text/event-stream",
        );
    }
    if let Some(version) = text(&headers, VERSION_HEADER)
        && !PROTOCOL_VERSIONS.contains(&version)
    {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Bad Request: unsupported MCP-Protocol-Version",
        );
    }
    let Ok(body) = to_bytes(body, shared.server.max_message_bytes()).await else {
        return refuse(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Payload Too Large: the message exceeds the size limit",
        );
    };
    let bearer = text(&headers, "authorization")
        .and_then(|h| h.split_once(' '))
        .map(|(_, token)| token.trim().to_string());

    if is_initialize(&body) {
        let (id, session) = match shared.open_session(principal) {
            Ok(opened) => opened,
            Err(refusal) => return refusal.into_response(),
        };
        let mut response = answer(&session, &body, bearer, false).await;
        if let Ok(value) = HeaderValue::from_str(&id) {
            response.headers_mut().insert(SESSION_HEADER, value);
        }
        return response;
    }
    match shared.session(&headers, principal) {
        Ok(session) => answer(&session, &body, bearer, takes("text/event-stream")).await,
        Err(refusal) => refusal.into_response(),
    }
}

fn is_initialize(body: &[u8]) -> bool {
    serde_json::from_slice(body).is_ok_and(|message| {
        matches!(rpc::classify(message),
            rpc::Incoming::Request { method, .. } if method == "initialize")
    })
}

async fn answer(
    session: &Arc<Session>,
    body: &[u8],
    bearer: Option<String>,
    stream: bool,
) -> Response {
    match session.receive(body) {
        Work::Reply(replies) => match replies.into_iter().next() {
            None => StatusCode::ACCEPTED.into_response(),
            Some(error) => (StatusCode::BAD_REQUEST, axum::Json(error)).into_response(),
        },
        Work::Request(request) => {
            let streamed = stream && request.method == "tools/call";
            let (out, messages) = mpsc::channel::<Value>(64);
            let session = session.clone();
            // Detached: a dropped connection is not a cancellation.
            let task = tokio::spawn(async move {
                let reply = session.request(*request, bearer.as_deref(), &out).await;
                if let Some(reply) = &reply
                    && streamed
                {
                    let _ = out.send(reply.clone()).await;
                }
                reply
            });
            if streamed {
                return sse(messages);
            }
            match task.await {
                Ok(Some(reply)) => axum::Json(reply).into_response(),
                // Cancelled: there is no response to give.
                Ok(None) => StatusCode::ACCEPTED.into_response(),
                Err(_) => refuse(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
            }
        }
        Work::Batch { requests, replies } => {
            let (out, _messages) = mpsc::channel::<Value>(1);
            let answers = requests
                .into_iter()
                .map(|request| session.request(request, bearer.as_deref(), &out));
            let mut replies = replies;
            replies.extend(
                futures::future::join_all(answers)
                    .await
                    .into_iter()
                    .flatten(),
            );
            if replies.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                axum::Json(Value::Array(replies)).into_response()
            }
        }
    }
}

fn sse(messages: mpsc::Receiver<Value>) -> Response {
    let events = futures::stream::unfold(messages, |mut messages| async move {
        let message = messages.recv().await?;
        let event = Event::default().event("message").data(message.to_string());
        Some((Ok::<_, Infallible>(event), messages))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}
