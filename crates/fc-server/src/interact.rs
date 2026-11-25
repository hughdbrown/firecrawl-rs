//! Interact API and capability URLs. Browser state stays in the shared interact service.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use fc_browser::{PageSpec, ProfileSpec};
use fc_core::{ErrorCode, FcError, JobId, PrincipalId};
use fc_interact::{
    InteractService, NewSession, Scope, ScrapeCall, Session, SessionUrls, Work, WorkOutput,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{ApiError, AppState, internal, parse_json};

impl AppState {
    /// Serve browser sessions. The scraper must use the service's backend and retention sink.
    #[must_use]
    pub fn with_interact(mut self, service: InteractService) -> Self {
        self.interact = Some(service);
        self
    }
}

pub(crate) fn routes() -> Router<AppState> {
    let mut routes = Router::new().route("/v2/scrape/{id}/interact", post(interact).delete(stop));
    // The pinned spec names these `/v2/interact`; the pinned SDKs call `/v2/browser`.
    for base in ["/v2/interact", "/v2/browser"] {
        routes = routes
            .route(base, post(create).get(list))
            .route(&format!("{base}/{{id}}/execute"), post(execute))
            .route(&format!("{base}/{{id}}"), delete(end));
    }
    routes
}

/// A session's own URLs, which carry a random token instead of an API key.
pub(crate) fn capability_routes() -> Router<AppState> {
    Router::new()
        .route("/v2/interact/{id}/cdp", get(cdp))
        .route("/v2/interact/{id}/live", get(view))
        .route("/v2/interact/{id}/live/ws", get(view_socket))
}

fn service(state: &AppState) -> Result<&InteractService, ApiError> {
    state.interact.as_ref().ok_or_else(|| {
        FcError::unavailable("interact", "the browser session service is not configured").into()
    })
}

fn timestamp(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn output(out: WorkOutput) -> Value {
    json!({
        "success": out.success,
        "stdout": out.stdout,
        "result": out.result,
        "stderr": out.stderr,
        "exitCode": out.exit_code,
        "killed": out.killed,
        "error": out.error,
    })
}

async fn create(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let request = fc_wire::parse_session_request(&parse_json(body)?)?;
    fc_interact::check_session_fields(
        request.zero_data_retention,
        request.record_session,
        request.profile.is_some(),
    )?;
    let spec = PageSpec {
        block_ads: request.block_ads,
        user_agent: Some(state.scraper.fetcher().user_agent().into()),
        accept_language: request.location.as_ref().map(fc_scrape::accept_language),
        location: request.location,
        profile: request.profile.map(|p| ProfileSpec {
            dir: fc_browser::profile_path(
                std::path::Path::new(&state.config.browser.profiles_dir),
                principal.as_str(),
                &p.name,
            ),
            save_changes: p.save_changes,
        }),
        ..PageSpec::default()
    };
    let service = service(&state)?;
    let session = service
        .create(
            &principal,
            &NewSession {
                ttl: request.ttl,
                activity_ttl: request
                    .activity_ttl
                    .unwrap_or(Duration::from_secs(state.config.interact.activity_ttl_secs)),
                stream_web_view: request.stream_web_view,
                zero_data_retention: request.zero_data_retention,
                spec,
            },
        )
        .await?;
    let mut response = json!({
        "success": true,
        "id": session.id.to_string(),
        "expiresAt": timestamp(session.expires_at),
    });
    add_urls(&mut response, service.urls(&session));
    Ok(Json(response))
}

/// Add the URLs a session has. The schemas of sessions don't allow null ones.
fn add_urls(value: &mut Value, urls: Option<SessionUrls>) {
    let Some(urls) = urls else { return };
    value["cdpUrl"] = urls.cdp.into();
    if let Some(url) = urls.live {
        value["liveViewUrl"] = url.into();
    }
    if let Some(url) = urls.control {
        value["interactiveLiveViewUrl"] = url.into();
    }
}

#[derive(Deserialize)]
struct ListQuery {
    status: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let active = match query.status.as_deref() {
        None => None,
        Some("active") => Some(true),
        Some("destroyed") => Some(false),
        Some(_) => return Err(FcError::bad_request("status must be active or destroyed").into()),
    };
    let sessions: Vec<Value> = service(&state)?
        .list(&principal, active)
        .await?
        .into_iter()
        .map(|entry| {
            let record = entry.record;
            let mut value = json!({
                "id": record.id.to_string(),
                "status": if record.active { "active" } else { "destroyed" },
                "streamWebView": record.stream_web_view,
                "createdAt": timestamp(record.created_at),
                "lastActivity": timestamp(record.last_activity),
            });
            add_urls(&mut value, entry.urls);
            value
        })
        .collect();
    Ok(Json(json!({"success": true, "sessions": sessions})))
}

async fn execute(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let work = Work::Code(fc_wire::parse_execute_request(&parse_json(body)?)?);
    Ok(Json(output(
        service(&state)?.execute(&principal, &id, work).await?,
    )))
}

async fn end(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ended = service(&state)?.delete(&principal, &id).await?;
    Ok(Json(json!({
        "success": true,
        "sessionDurationMs": u64::try_from(ended.duration.as_millis()).unwrap_or(u64::MAX),
        "creditsBilled": ended.credits,
    })))
}

fn scrape_id(id: &str) -> Result<JobId, ApiError> {
    id.parse()
        .map_err(|_| FcError::bad_request("Invalid job ID format.").into())
}

async fn interact(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = scrape_id(&id)?;
    let request = fc_wire::parse_interact_request(&parse_json(body)?)?;
    // Unknown, expired and foreign scrapes all look the same to the caller.
    let record = state
        .store
        .get_scrape(id, &principal, state.clock.now_utc())
        .await
        .map_err(|e| internal("loading scrape for interact", &e))?
        .ok_or_else(|| FcError::not_found("Job"))?;
    let work = match request.work {
        fc_wire::InteractWork::Code(code) => Work::Code(code),
        fc_wire::InteractWork::Prompt { task, timeout } => Work::Prompt { task, timeout },
    };
    let service = service(&state)?;
    let (session, out) = service
        .interact(
            &principal,
            id,
            &record,
            ScrapeCall {
                work,
                zero_data_retention: request.zero_data_retention,
                record_session: request.record_session,
                has_profile: request.has_profile,
                url: request.url,
            },
            async |url| {
                let fetcher = state.scraper.fetcher();
                fetcher.precheck(url).await?;
                if state.config.fetch.respect_robots_default
                    && state
                        .scraper
                        .robots()
                        .rules(url, fetcher.user_agent())
                        .await
                        .check(url.as_str())
                        == fc_policy::RobotsVerdict::Disallowed
                {
                    return Err(FcError::new(
                        ErrorCode::RobotsBlocked,
                        "robots.txt disallows this URL",
                    ));
                }
                Ok(())
            },
        )
        .await?;
    let answer = out.output.clone();
    let mut response = output(out);
    if let Some(answer) = answer {
        response["output"] = answer.into();
    }
    for field in ["cdpUrl", "liveViewUrl", "interactiveLiveViewUrl"] {
        response[field] = Value::Null;
    }
    add_urls(&mut response, service.urls(&session));
    Ok(Json(response))
}

async fn stop(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    service(&state)?
        .stop_scrape(&principal, scrape_id(&id)?)
        .await?;
    Ok(Json(json!({"success": true})))
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: String,
}

async fn authorize(
    state: &AppState,
    id: &str,
    query: &TokenQuery,
    headers: &HeaderMap,
) -> Result<(Arc<Session>, Scope), ApiError> {
    let caller = headers
        .get("authorization")
        .map(|header| {
            state
                .auth
                .authenticate(header.to_str().ok())
                .map_err(|_| FcError::not_found("Browser session"))
        })
        .transpose()?;
    Ok(service(state)?
        .authorize(id, &query.token, caller.as_ref())
        .await?)
}

async fn cdp(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<TokenQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let (session, scope) = authorize(&state, &id, &query, &headers).await?;
    if scope != Scope::Cdp {
        return Err(FcError::not_found("Browser session").into());
    }
    let gate = session.gate()?.clone();
    Ok(upgrade
        .max_message_size(fc_interact::cdp_proxy::MAX_CLIENT_MESSAGE)
        .on_upgrade(move |socket| async move {
            let (input, from_client) = mpsc::channel(32);
            let (to_client, output) = mpsc::channel(32);
            tokio::select! {
                () = gate.pump(from_client, to_client) => {},
                () = bridge(socket, input, output) => {},
            }
        }))
}

async fn view(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<TokenQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (_, scope) = authorize(&state, &id, &query, &headers).await?;
    if scope == Scope::Cdp {
        return Err(FcError::not_found("Browser session").into());
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let html = fc_interact::live::PAGE.replace("NONCE", &nonce).replace(
        "CONTROL",
        if scope == Scope::Control {
            "true"
        } else {
            "false"
        },
    );
    // Framing is allowed: the documented use of a live view is an `<iframe>` in the caller's page.
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
         img-src data:; connect-src 'self'"
    );
    let headers = [
        ("content-security-policy", csp.as_str()),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
    ];
    Ok((headers, Html(html)).into_response())
}

async fn view_socket(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<TokenQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let (session, scope) = authorize(&state, &id, &query, &headers).await?;
    if scope == Scope::Cdp {
        return Err(FcError::not_found("Browser session").into());
    }
    let service = service(&state)?.clone();
    Ok(upgrade.max_message_size(16 * 1024).on_upgrade(move |socket| async move {
        let (input, from_client) = mpsc::channel(32);
        let (to_client, output) = mpsc::channel(32);
        tokio::select! {
            _ = service.live_view(&session, scope == Scope::Control, to_client, from_client) => {},
            () = bridge(socket, input, output) => {},
        }
    }))
}

async fn bridge(
    socket: WebSocket,
    input: mpsc::Sender<String>,
    mut output: mpsc::Receiver<String>,
) {
    let (mut sink, mut stream) = socket.split();
    let receive = async {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Text(text) => {
                    if input.send(text.to_string()).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    let send = async {
        while let Some(text) = output.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    };
    tokio::select! { () = receive => {}, () = send => {} }
}
