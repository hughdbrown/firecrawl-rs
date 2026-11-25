//! The `audio` and `video` formats (`PROMPT.md` M17).

use fc_core::scrape::{Document, Format, Metadata, ScrapeOptions, ScrapeRequest};
use fc_core::{FcError, FcResult, JobId, PrincipalId};
use fc_media::{MediaFile, MediaRequest};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Scraper;

/// Reported as `metadata.provider.id` when nothing but media was requested.
const PROVIDER: &str = "ferrocrawl-media";

pub(crate) fn wants_media(options: &ScrapeOptions) -> bool {
    options.wants("audio") || options.wants("video")
}

/// Whether media is all that was requested, so the page itself need not be fetched.
pub(crate) fn only_media(options: &ScrapeOptions) -> bool {
    wants_media(options)
        && options
            .formats
            .iter()
            .all(|f| matches!(f, Format::Audio | Format::Video))
}

/// Media files are stored artifacts (storage class 4), which ZDR does not allow.
pub(crate) fn preflight(options: &ScrapeOptions) -> FcResult<()> {
    if options.zero_data_retention && wants_media(options) {
        return Err(FcError::bad_request(
            "audio and video are stored artifacts and are not available with zeroDataRetention",
        ));
    }
    Ok(())
}

impl Scraper {
    /// A document for a request that only asks for media.
    pub(crate) async fn media_document(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        let mut doc = Document {
            metadata: Metadata {
                source_url: req.url.to_string(),
                url: req.url.to_string(),
                // The downloader reached the media, or this document is never returned.
                status_code: 200,
                provider: Some(PROVIDER.to_owned()),
                cache_state: Some("miss"),
                scrape_id: Some(JobId::new().to_string()),
                ..Metadata::default()
            },
            ..Document::default()
        };
        self.apply_media(req, principal, &mut doc, deadline, cancel)
            .await?;
        Ok(doc)
    }

    /// Extract the requested media and put their signed URLs into `doc`.
    pub(crate) async fn apply_media(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        doc: &mut Document,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> FcResult<()> {
        let options = &req.options;
        if !wants_media(options) {
            return Ok(());
        }
        let output = self
            .media
            .extract(
                &MediaRequest {
                    url: req.url.clone(),
                    audio: options.wants("audio"),
                    video: options.wants("video"),
                    skip_tls_verification: options.skip_tls_verification,
                    deadline,
                },
                cancel,
            )
            .await?;
        if let Some(file) = &output.audio {
            doc.audio = Some(self.store_media(principal, file).await?);
        }
        if let Some(file) = &output.video {
            doc.video = Some(self.store_media(principal, file).await?);
        }
        if doc.metadata.title.is_none() {
            doc.metadata.title = output.info.title;
        }
        if doc.metadata.description.is_none() {
            doc.metadata.description = output.info.description;
        }
        doc.warnings.extend(output.warnings);
        if !options.headers.is_empty() {
            doc.warn("`headers` are not sent by the media downloader.");
        }
        Ok(())
    }

    async fn store_media(&self, principal: &PrincipalId, file: &MediaFile) -> FcResult<String> {
        if let Some(url) = self
            .artifacts
            .store_file(principal, file.content_type, &file.path)
            .await?
        {
            return Ok(url);
        }
        let bytes = tokio::fs::read(&file.path).await.map_err(|e| {
            tracing::error!(error = %e, "reading extracted media");
            FcError::internal("Internal Server Error")
        })?;
        self.artifacts
            .store(principal, file.content_type, bytes)
            .await
    }
}
