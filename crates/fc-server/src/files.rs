//! Artifact storage and delivery: `GET /v2/files/{id}` (`PROMPT.md` §2.15.4).
//!
//! Screenshots, PDFs and media are stored under opaque IDs. A file is served to its owner
//! (bearer key) or to anyone holding the signed URL the scrape response carried; everything
//! else gets the same 404 as an unknown ID.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::header::{self, AUTHORIZATION, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use fc_core::config::Config;
use fc_core::{ArtifactSink, Clock, FcError, FcResult, JobId, PrincipalId};
use fc_store::Store;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::{ApiError, AppState};

/// Stores artifacts and mints signed URLs for them.
#[derive(Debug, Clone)]
pub struct Artifacts {
    store: Store,
    blob_dir: PathBuf,
    base_url: String,
    secret: Arc<Vec<u8>>,
    retention: Duration,
    signed_ttl: Duration,
    clock: Arc<dyn Clock>,
}

impl Artifacts {
    /// Build from configuration. An empty `storage.signing_secret` gets a random per-process
    /// secret, so signed URLs stop working at restart (the owner's key still does).
    #[must_use]
    pub fn new(config: &Config, store: Store, clock: Arc<dyn Clock>) -> Self {
        let secret = if config.storage.signing_secret.is_empty() {
            uuid::Uuid::new_v4()
                .as_bytes()
                .iter()
                .chain(uuid::Uuid::new_v4().as_bytes())
                .copied()
                .collect()
        } else {
            config.storage.signing_secret.as_bytes().to_vec()
        };
        let origin = if config.server.artifact_origin.is_empty() {
            &config.server.public_base_url
        } else {
            &config.server.artifact_origin
        };
        Self {
            store,
            blob_dir: PathBuf::from(&config.storage.blob_dir),
            base_url: origin.trim_end_matches('/').to_string(),
            secret: Arc::new(secret),
            retention: Duration::from_secs(config.storage.artifact_retention_hours * 3600),
            signed_ttl: Duration::from_secs(config.storage.signed_url_ttl_secs),
            clock,
        }
    }

    fn signature(&self, id: JobId, expires: i64) -> String {
        // HMAC accepts keys of any length, so construction can't fail; fall back to an empty
        // tag (which never verifies) rather than panic.
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&self.secret) else {
            return String::new();
        };
        mac.update(format!("{id}.{expires}").as_bytes());
        mac.finalize()
            .into_bytes()
            .iter()
            .fold(String::with_capacity(64), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            })
    }

    /// The expiring URL reported for an artifact stored at `now`.
    fn signed_url(&self, id: JobId, now: time::OffsetDateTime) -> String {
        let expires = (now + self.signed_ttl.min(self.retention)).unix_timestamp();
        format!(
            "{}/v2/files/{id}?expires={expires}&signature={}",
            self.base_url,
            self.signature(id, expires)
        )
    }

    /// Whether `signature` is valid for `id` until `expires` and not yet expired.
    fn verify(&self, id: JobId, expires: i64, signature: &str) -> bool {
        let expected = self.signature(id, expires);
        !expected.is_empty()
            && expires > self.clock.now_utc().unix_timestamp()
            && bool::from(expected.as_bytes().ct_eq(signature.as_bytes()))
    }

    /// Delete expired artifacts (rows and blobs).
    pub async fn purge_expired(&self) {
        if let Err(e) = self
            .store
            .purge_expired_artifacts(&self.blob_dir, self.clock.now_utc())
            .await
        {
            tracing::warn!(error = %e, "artifact retention sweep failed");
        }
    }
}

#[async_trait::async_trait]
impl ArtifactSink for Artifacts {
    async fn store(
        &self,
        owner: &PrincipalId,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> FcResult<String> {
        let now = self.clock.now_utc();
        let id = self
            .store
            .put_artifact(
                &self.blob_dir,
                owner,
                content_type,
                &bytes,
                now,
                now + self.retention,
            )
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "storing an artifact failed");
                FcError::internal("Internal Server Error")
            })?;
        Ok(self.signed_url(id, now))
    }

    async fn store_file(
        &self,
        owner: &PrincipalId,
        content_type: &str,
        path: &std::path::Path,
    ) -> FcResult<Option<String>> {
        let now = self.clock.now_utc();
        let id = self
            .store
            .put_artifact_file(
                &self.blob_dir,
                owner,
                content_type,
                path,
                now,
                now + self.retention,
            )
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "storing an artifact failed");
                FcError::internal("Internal Server Error")
            })?;
        Ok(Some(self.signed_url(id, now)))
    }
}

/// Query parameters of a signed artifact URL.
#[derive(Debug, serde::Deserialize)]
pub struct SignedQuery {
    expires: Option<i64>,
    signature: Option<String>,
}

/// Content types served as-is. Anything else is delivered as an opaque download.
fn safe_content_type(stored: &str) -> (&'static str, bool) {
    match stored {
        "image/png" => ("image/png", true),
        "image/jpeg" => ("image/jpeg", true),
        "image/webp" => ("image/webp", true),
        "audio/mpeg" => ("audio/mpeg", true),
        "video/mp4" => ("video/mp4", true),
        "video/webm" => ("video/webm", true),
        "application/pdf" => ("application/pdf", false),
        "application/json" => ("application/json", false),
        _ => ("application/octet-stream", false),
    }
}

/// `GET /v2/files/{id}`.
pub async fn serve(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SignedQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let not_found = || ApiError(FcError::not_found("File"));
    let id: JobId = id.parse().map_err(|_| not_found())?;
    let meta = state
        .store
        .artifact_meta(id, state.clock.now_utc())
        .await
        .map_err(|e| crate::internal("loading artifact metadata", &e))?
        .ok_or_else(not_found)?;
    let signed = match (query.expires, query.signature.as_deref()) {
        (Some(expires), Some(signature)) => state.artifacts.verify(id, expires, signature),
        _ => false,
    };
    let owner = !signed && {
        let bearer = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
        // In open (no-key) mode everything belongs to the local principal.
        state
            .auth
            .authenticate(bearer)
            .is_ok_and(|p| p == meta.principal)
    };
    if !signed && !owner {
        return Err(not_found());
    }
    let file = state
        .store
        .artifact_file(&state.artifacts.blob_dir, id)
        .await
        .map_err(|_| not_found())?;
    let (content_type, inline) = safe_content_type(&meta.content_type);
    // Streamed: media can be hundreds of megabytes.
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut response = axum::body::Body::from_stream(stream).into_response();
    let h = response.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.size));
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(if inline { "inline" } else { "attachment" }),
    );
    Ok(response)
}
