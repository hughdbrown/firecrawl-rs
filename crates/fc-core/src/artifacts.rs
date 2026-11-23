//! Artifact seam: where screenshots, PDFs and media produced by a scrape are put.
//!
//! Orchestrators hand bytes to an [`ArtifactSink`] and get back the URL reported in the
//! response. The server stores them in the artifact storage class and returns a signed
//! `/v2/files/{id}` URL; the CLI has no store and inlines them.

use base64::Engine as _;

use crate::{FcResult, PrincipalId};

/// Stores one artifact and returns the URL to report for it.
#[async_trait::async_trait]
pub trait ArtifactSink: Send + Sync + std::fmt::Debug {
    /// Store `bytes` (of `content_type`) for `owner`.
    async fn store(
        &self,
        owner: &PrincipalId,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> FcResult<String>;
}

/// Returns each artifact as a `data:` URL. Nothing is persisted.
#[derive(Debug, Clone, Copy, Default)]
pub struct InlineArtifacts;

#[async_trait::async_trait]
impl ArtifactSink for InlineArtifacts {
    async fn store(
        &self,
        _owner: &PrincipalId,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> FcResult<String> {
        Ok(format!(
            "data:{content_type};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inline_artifacts_are_data_urls() {
        let url = InlineArtifacts
            .store(&PrincipalId::local(), "image/png", b"abc".to_vec())
            .await
            .unwrap();
        assert_eq!(url, "data:image/png;base64,YWJj");
    }
}
