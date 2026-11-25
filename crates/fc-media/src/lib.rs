//! Audio and video extraction with yt-dlp and ffmpeg (`PROMPT.md` M17).
//!
//! yt-dlp follows redirects, manifests and CDN hops on its own, so it is never trusted to stay
//! within policy. [`ContainerMedia`] runs it in a container whose only route out is an
//! `fc-egress` gateway that validates every connection and enforces the host allowlist. ffmpeg
//! then converts the downloaded files in a container with no network at all.

mod container;
mod runtime;

use fc_core::{ErrorCode, FcError, FcResult};
use tempfile::TempPath;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

pub use container::{ContainerMedia, MediaSettings};

/// What to extract.
#[derive(Debug, Clone)]
pub struct MediaRequest {
    pub url: Url,
    /// Produce an MP3.
    pub audio: bool,
    /// Produce the best-quality video.
    pub video: bool,
    pub skip_tls_verification: bool,
    /// When the extraction is abandoned and its containers removed.
    pub deadline: Instant,
}

/// One produced file. It is deleted when dropped.
#[derive(Debug)]
pub struct MediaFile {
    pub path: TempPath,
    pub content_type: &'static str,
    pub size: u64,
}

/// What the site says about the media (untrusted text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaInfo {
    pub title: Option<String>,
    pub description: Option<String>,
}

/// The result of an extraction.
#[derive(Debug, Default)]
pub struct MediaOutput {
    pub audio: Option<MediaFile>,
    pub video: Option<MediaFile>,
    pub info: MediaInfo,
    pub warnings: Vec<String>,
}

/// Who the containers, networks and volumes of extractions belong to, so that what a killed
/// process leaves behind is removed, and what a living one uses never is.
#[async_trait::async_trait]
pub trait Ownership: Send + Sync + std::fmt::Debug {
    /// Labels (`name=value`) that mark them as this process's.
    fn labels(&self) -> Vec<String>;
    /// Remove what processes that no longer exist left.
    async fn sweep(&self, runtime: &str);
}

/// Extracts media from a page or media URL.
#[async_trait::async_trait]
pub trait MediaExtractor: Send + Sync + std::fmt::Debug {
    /// Extract what `request` asks for.
    ///
    /// # Errors
    /// `UNSUPPORTED_SITE` (host not allowlisted or no extractor), `URL_BLOCKED` (egress policy),
    /// `PAYLOAD_TOO_LARGE`, `SCRAPE_TIMEOUT`, `CONCURRENCY_LIMIT_REACHED`, `BAD_GATEWAY` or
    /// `BROWSER_EGRESS_UNAVAILABLE` (no isolation).
    async fn extract(
        &self,
        request: &MediaRequest,
        cancel: &CancellationToken,
    ) -> FcResult<MediaOutput>;

    /// Extractions running right now (the `ferrocrawl_media_extractions` gauge).
    fn active(&self) -> usize {
        0
    }

    /// Whether extraction can work here; the error explains what is missing.
    ///
    /// # Errors
    /// The reason, worded for an operator.
    async fn availability(&self) -> Result<String, String>;
}

/// The documented error when there is no isolation boundary for the downloader.
#[must_use]
pub fn media_unavailable(reason: &str) -> FcError {
    FcError::new(
        ErrorCode::BrowserEgressUnavailable,
        format!(
            "audio and video formats are unavailable: {reason}. ferrocrawl only runs the media \
             downloader behind an enforced egress boundary; install and start a container runtime \
             (Docker or Podman), build the images with `just images`, then run `ferrocrawl doctor`"
        ),
    )
}

/// An extractor for processes with no isolation configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableMedia;

#[async_trait::async_trait]
impl MediaExtractor for UnavailableMedia {
    async fn extract(
        &self,
        _request: &MediaRequest,
        _cancel: &CancellationToken,
    ) -> FcResult<MediaOutput> {
        Err(media_unavailable(
            "no media engine is configured for this process",
        ))
    }

    async fn availability(&self) -> Result<String, String> {
        Err("no media engine is configured for this process".into())
    }
}
