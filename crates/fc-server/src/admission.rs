//! What a request must look like before anything reads it: no page in a browser may drive the API.
//!
//! A server on loopback has no login and can be reached by every page that the user opens, so this
//! is what keeps pages out. `crate::auth` then decides who a program acts for.

use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::HttpBody as _;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use fc_core::callers::{Callers, Refused};
use fc_core::config::ServerConfig;
use fc_core::{ErrorCode, FcError};

use crate::ApiError;

/// Who may call the listener at `ip`.
pub(crate) fn callers(server: &ServerConfig, ip: IpAddr) -> Callers {
    // Not pages of `artifact_origin`: it is apart because what it serves is not trusted.
    Callers::of(ip)
        .and_hosts(&server.allowed_hosts)
        .and_host_of(&server.public_base_url)
        .and_host_of(&server.artifact_origin)
        .and_origins(&server.allowed_origins)
        .and_origin_of(&server.public_base_url)
        .and_own_pages()
}

/// Let only `callers` reach `router`.
pub(crate) fn guard<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    callers: Callers,
) -> Router<S> {
    router.layer(from_fn_with_state(Arc::new(callers), admit))
}

fn forbidden(message: &str) -> Response {
    ApiError(FcError::new(ErrorCode::Forbidden, message)).into_response()
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    // An unreadable value is none that is known.
    headers.get(name).map(|v| v.to_str().unwrap_or_default())
}

async fn admit(State(callers): State<Arc<Callers>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let mut hosts: Vec<&str> = headers
        .get_all(HOST)
        .iter()
        .map(|v| v.to_str().unwrap_or_default())
        .collect();
    hosts.extend(request.uri().authority().map(|a| a.as_str()));
    match callers.admit(&hosts, text(headers, ORIGIN.as_str())) {
        Ok(()) => next.run(request).await,
        Err(Refused::Host) => {
            forbidden("Forbidden: unknown Host. Add the name to server.allowed_hosts.")
        }
        Err(Refused::Origin) => {
            forbidden("Forbidden: unknown Origin. Add it to server.allowed_origins.")
        }
    }
}

/// Further rules for the API itself, unlike the links that other pages may embed.
pub(crate) fn api<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    router.layer(from_fn(api_only))
}

async fn api_only(request: Request, next: Next) -> Response {
    let headers = request.headers();
    // Images, links and frames send no `Origin`. One that was sent has been found to be known.
    let elsewhere = matches!(
        text(headers, "sec-fetch-site"),
        Some("cross-site" | "same-site")
    );
    if elsewhere && !headers.contains_key(ORIGIN) {
        return forbidden("Forbidden: a page of another site made this request");
    }
    if !request.body().is_end_stream() && !takes(request.uri().path(), headers) {
        return ApiError(FcError::new(
            ErrorCode::UnsupportedMediaType,
            "Unsupported Media Type: send Content-Type: application/json",
        ))
        .into_response();
    }
    next.run(request).await
}

/// Whether the body is of a kind that the API reads. A page can't send JSON without asking first.
fn takes(path: &str, headers: &HeaderMap) -> bool {
    let kind = text(headers, CONTENT_TYPE.as_str()).unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("application/json")
        || (path == "/v2/parse" && kind.eq_ignore_ascii_case("multipart/form-data"))
}
