//! `POST /v2/parse` (multipart upload) and `GET /v2/parse/formats`.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Extension, Multipart, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use fc_core::config::Config;
use fc_core::scrape::ScrapeOptions;
use fc_core::{ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_docparse::DocumentSource;
use fc_scrape::Upload;
use serde_json::{Value, json};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::{ApiError, AppState, internal};

/// Room for part headers, boundaries and the `options` part.
const MULTIPART_OVERHEAD: usize = 1024 * 1024 + 64 * 1024;
const MAX_OPTIONS_BYTES: usize = 1024 * 1024;
const MAX_FILENAME_BYTES: usize = 1024;
/// Uploads up to this size stay in memory.
const SPOOL_ABOVE: usize = 1024 * 1024;

/// Bounds the uploads being received at once.
#[derive(Debug, Clone)]
pub struct Uploads {
    permits: Arc<Semaphore>,
}

impl Uploads {
    pub(crate) fn new(config: &Config) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(config.budgets.max_concurrent_uploads)),
        }
    }

    async fn slot(&self, queue: Duration) -> FcResult<OwnedSemaphorePermit> {
        tokio::time::timeout(queue, self.permits.clone().acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                FcError::new(
                    ErrorCode::ConcurrencyLimited,
                    "Concurrency limit reached: too many uploads are in progress",
                )
            })
    }
}

pub(crate) fn routes(config: &Config) -> Router<AppState> {
    let limit = usize::try_from(config.budgets.max_upload_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(MULTIPART_OVERHEAD);
    Router::new()
        .route("/v2/parse", post(parse).layer(DefaultBodyLimit::max(limit)))
        .route("/v2/parse/formats", get(formats))
}

async fn formats(State(state): State<AppState>) -> Response {
    let formats: Vec<Value> = state
        .scraper
        .documents()
        .formats()
        .await
        .iter()
        .map(fc_docparse::FormatInfo::to_json)
        .collect();
    (
        [(header::CACHE_CONTROL, "private, max-age=3600")],
        axum::Json(json!({ "success": true, "data": { "formats": formats } })),
    )
        .into_response()
}

async fn parse(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let form = form.map_err(|_| invalid_form())?;
    let timeouts = &state.config.fetch.timeouts_ms;
    let slot = state
        .uploads
        .slot(Duration::from_millis(timeouts.queue))
        .await?;
    let received = receive(&state, form).await?;
    let deadline = Instant::now() + received.options.timeout;
    let zdr = received.options.zero_data_retention;
    let doc = state
        .scraper
        .parse_upload(
            Upload {
                source: received.body.source(),
                filename: received.filename,
                content_type: received.content_type,
                deadline,
            },
            &principal,
            &received.options,
            &state.shutdown,
        )
        .await?;
    drop(received.body);
    drop(slot);
    // The ID belongs to its caller (feedback needs that), but no content is kept: an upload's
    // result exists only in this response. Under ZDR not even the ID is.
    if !zdr
        && let Some(id) = doc
            .metadata
            .scrape_id
            .as_deref()
            .and_then(|s| s.parse::<JobId>().ok())
    {
        let now = state.clock.now_utc();
        let expires = now
            + Duration::from_secs(
                state
                    .config
                    .storage
                    .job_retention_hours
                    .saturating_mul(3600),
            );
        state
            .store
            .put_scrape(id, &principal, None, now, expires)
            .await
            .map_err(|e| internal("recording a parse", &e))?;
    }
    Ok(axum::Json(
        json!({ "success": true, "data": fc_wire::document_to_wire(&doc) }),
    ))
}

struct Received {
    body: Body,
    filename: String,
    content_type: Option<String>,
    options: ScrapeOptions,
}

/// An upload. Small ones, and every one that might turn out to be zero-data-retention, stay in
/// memory; the rest go to a private temporary file that is removed with this value.
enum Body {
    Memory(Bytes),
    File(TempPath),
}

impl Body {
    fn source(&self) -> DocumentSource {
        match self {
            Body::Memory(bytes) => DocumentSource::Bytes(bytes.clone()),
            Body::File(path) => DocumentSource::File(path.to_path_buf()),
        }
    }
}

fn invalid_form() -> ApiError {
    ApiError(FcError::bad_request("Invalid multipart form-data request."))
}

fn too_large(limit: u64) -> ApiError {
    ApiError(FcError::new(
        ErrorCode::PayloadTooLarge,
        format!("Payload Too Large: files may be at most {limit} bytes"),
    ))
}

/// Read every part. Parts may come in any order; unknown ones are ignored.
async fn receive(state: &AppState, mut form: Multipart) -> Result<Received, ApiError> {
    let limit = state.config.budgets.max_upload_bytes;
    let idle = Duration::from_millis(state.config.fetch.timeouts_ms.body_idle);
    let mut options: Option<ScrapeOptions> = None;
    let mut file: Option<(Body, String, Option<String>)> = None;
    while let Some(mut field) = timed(idle, form.next_field()).await?.map_err(form_error)? {
        match field.name() {
            Some("file") => {
                if file.is_some() {
                    return Err(ApiError(FcError::bad_request(
                        "exactly one `file` part is allowed",
                    )));
                }
                let filename: String = field
                    .file_name()
                    .map(base_name)
                    .filter(|n| !n.is_empty())
                    .unwrap_or("upload")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                if filename.len() > MAX_FILENAME_BYTES {
                    return Err(ApiError(FcError::bad_request("the file name is too long")));
                }
                let content_type = field.content_type().map(str::to_owned);
                // Until the options are known this could be a zero-data-retention request.
                let may_spool = options.as_ref().is_some_and(|o| !o.zero_data_retention);
                let body = read_file(&mut field, limit, idle, may_spool).await?;
                file = Some((body, filename, content_type));
            }
            Some("options") => {
                if options.is_some() {
                    return Err(ApiError(FcError::bad_request(
                        "exactly one `options` part is allowed",
                    )));
                }
                let raw = read_options(&mut field, idle).await?;
                let value: Value = serde_json::from_slice(&raw).map_err(|e| {
                    ApiError(FcError::bad_request(format!(
                        "Bad Request: options is not valid JSON ({e})"
                    )))
                })?;
                let parsed = fc_wire::parse_parse_options(Some(&value))?;
                // Refuse an impossible request before its file is received.
                state.scraper.check_options(&parsed)?;
                options = Some(parsed);
            }
            _ => {
                while timed(idle, field.chunk())
                    .await?
                    .map_err(form_error)?
                    .is_some()
                {}
            }
        }
    }
    let (body, filename, content_type) = file.ok_or_else(|| {
        ApiError(FcError::bad_request(
            "Invalid multipart form-data request. The `file` part is required.",
        ))
    })?;
    let options = match options {
        Some(options) => options,
        None => fc_wire::parse_parse_options(None)?,
    };
    Ok(Received {
        body,
        filename,
        content_type,
        options,
    })
}

fn base_name(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name).trim()
}

async fn timed<T>(idle: Duration, read: impl Future<Output = T>) -> Result<T, ApiError> {
    tokio::time::timeout(idle, read).await.map_err(|_| {
        ApiError(FcError::new(
            ErrorCode::RequestTimeout,
            "Request Timeout: the upload stalled",
        ))
    })
}

#[expect(clippy::needless_pass_by_value, reason = "used as a map_err function")]
fn form_error(e: axum::extract::multipart::MultipartError) -> ApiError {
    if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        ApiError(FcError::new(
            ErrorCode::PayloadTooLarge,
            "Payload Too Large",
        ))
    } else {
        invalid_form()
    }
}

async fn read_options(field: &mut Field<'_>, idle: Duration) -> Result<Vec<u8>, ApiError> {
    let mut raw = Vec::new();
    while let Some(chunk) = timed(idle, field.chunk()).await?.map_err(form_error)? {
        if raw.len() + chunk.len() > MAX_OPTIONS_BYTES {
            return Err(too_large(MAX_OPTIONS_BYTES as u64));
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

async fn read_file(
    field: &mut Field<'_>,
    limit: u64,
    idle: Duration,
    may_spool: bool,
) -> Result<Body, ApiError> {
    let spool_error = |e: &dyn std::fmt::Display| internal("spooling an upload", e);
    let mut memory = Vec::new();
    let mut spool: Option<(tokio::fs::File, TempPath)> = None;
    let mut size: u64 = 0;
    while let Some(chunk) = timed(idle, field.chunk()).await?.map_err(form_error)? {
        size += chunk.len() as u64;
        if size > limit {
            return Err(too_large(limit));
        }
        if spool.is_none() && may_spool && memory.len() + chunk.len() > SPOOL_ABOVE {
            let temp = NamedTempFile::new().map_err(|e| spool_error(&e))?;
            let (file, path) = temp.into_parts();
            let mut file = tokio::fs::File::from_std(file);
            file.write_all(&memory).await.map_err(|e| spool_error(&e))?;
            memory = Vec::new();
            spool = Some((file, path));
        }
        match spool.as_mut() {
            Some((file, _)) => file.write_all(&chunk).await.map_err(|e| spool_error(&e))?,
            None => memory.extend_from_slice(&chunk),
        }
    }
    if size == 0 {
        return Err(ApiError(FcError::bad_request("the uploaded file is empty")));
    }
    match spool {
        Some((mut file, path)) => {
            file.flush().await.map_err(|e| spool_error(&e))?;
            Ok(Body::File(path))
        }
        None => Ok(Body::Memory(Bytes::from(memory))),
    }
}
