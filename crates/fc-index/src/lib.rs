//! Specialized indexes over free public sources: research papers, proteins, developer and gov
//! search, plus a local full-text index filled from crawls the operator opts into.
//!
//! - [`Indexes`] implements the `fc_core::index` traits.
//! - Every upstream is a [`fc_net::PoliteClient`]: paced, cached per principal, size- and
//!   time-bounded. Base URLs come only from configuration.
//! - Sources are queried concurrently. One that fails is reported as a
//!   [`fc_core::index::SourceIssue`]; a request fails only when every source failed.
//! - Open-access PDFs (URLs from third parties) go through [`fc_net::TargetFetcher`], and every PDF
//!   is read by the [`DocumentPool`].

mod developer;
mod github;
pub mod gov;
mod local;
pub mod proteins;
mod rank;
pub mod research;
mod specialized;
mod upstream;
mod xml;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fc_core::config::Config;
use fc_core::index::{
    DeveloperIndex, DeveloperPage, DeveloperQuery, GovIndex, GovQuery, GovResult, IndexedPage,
    PageSink, Paper, PaperQuery, PaperView, ProteinLookup, ResearchIndex, SimilarPapers,
    SimilarQuery, SourceIssue, Sourced,
};
use fc_core::{Clock, ErrorCode, FcError, FcResult, PrincipalId};
use fc_docparse::DocumentPool;
use fc_net::{RobotsCache, TargetFetcher};

pub use local::LocalIndex;
pub use rank::{Chunk, bm25, chunk_markdown};

/// All specialized indexes. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Indexes {
    research: Arc<research::Research>,
    proteins: Arc<proteins::Proteins>,
    developer: Arc<developer::Developer>,
    gov: Arc<gov::Gov>,
    local: Option<LocalIndex>,
    local_failed: bool,
    deadline: Duration,
}

impl Indexes {
    /// Build from configuration. A local index that can't be opened (its directory is
    /// unusable) is logged and then reported as a missing source
    /// with every answer it would have been part of.
    #[must_use]
    pub fn new(
        config: &Config,
        fetcher: TargetFetcher,
        robots: RobotsCache,
        documents: DocumentPool,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let (local, local_failed) = match LocalIndex::open(&config.indexes.local, clock.clone()) {
            Ok(local) => (local, false),
            Err(e) => {
                tracing::error!(error = %e, "the local index is unavailable");
                (None, true)
            }
        };
        Self {
            research: Arc::new(research::Research::new(config, fetcher, robots, documents)),
            proteins: Arc::new(proteins::Proteins::new(config)),
            developer: Arc::new(developer::Developer::new(config, local.clone())),
            gov: Arc::new(gov::Gov::new(config, local.clone(), clock)),
            local,
            local_failed,
            deadline: Duration::from_secs(config.indexes.deadline_secs.max(1)),
        }
    }

    fn missing_local(&self) -> Option<SourceIssue> {
        self.local_failed.then(|| SourceIssue {
            source: "local index".into(),
            reason: "could not be opened".into(),
        })
    }

    /// The local index, when configured.
    #[must_use]
    pub fn local(&self) -> Option<&LocalIndex> {
        self.local.as_ref()
    }

    async fn bounded<T>(&self, work: impl Future<Output = FcResult<T>>) -> FcResult<T> {
        tokio::time::timeout(self.deadline, work)
            .await
            .unwrap_or_else(|_| {
                Err(FcError::new(
                    ErrorCode::GatewayTimeout,
                    "The index did not answer in time",
                ))
            })
    }
}

#[async_trait]
impl ResearchIndex for Indexes {
    async fn search_papers(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
    ) -> FcResult<Sourced<Vec<Paper>>> {
        self.bounded(self.research.search(p, q)).await
    }

    async fn paper(
        &self,
        p: &PrincipalId,
        id: &str,
        read: Option<(&str, usize)>,
    ) -> FcResult<Sourced<Option<PaperView>>> {
        self.bounded(self.research.paper(p, id, read)).await
    }

    async fn similar(&self, p: &PrincipalId, q: &SimilarQuery) -> FcResult<Sourced<SimilarPapers>> {
        self.bounded(self.research.similar(p, q)).await
    }

    async fn protein(
        &self,
        p: &PrincipalId,
        protein: &str,
        organism: &str,
    ) -> FcResult<ProteinLookup> {
        self.bounded(self.proteins.lookup(p, protein, organism))
            .await
    }
}

#[async_trait]
impl DeveloperIndex for Indexes {
    async fn search_developer(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
    ) -> FcResult<Sourced<DeveloperPage>> {
        let mut out = self.bounded(self.developer.search(p, q)).await?;
        if let Some(issue) = self.missing_local() {
            out.value.partial = true;
            out.issues.push(issue);
        }
        Ok(out)
    }
}

#[async_trait]
impl GovIndex for Indexes {
    async fn search_gov(&self, p: &PrincipalId, q: &GovQuery) -> FcResult<Sourced<Vec<GovResult>>> {
        let mut out = self.bounded(self.gov.search(p, q)).await?;
        out.issues.extend(self.missing_local());
        Ok(out)
    }
}

impl PageSink for Indexes {
    fn wants(&self, url: &str) -> bool {
        self.local.as_ref().is_some_and(|l| l.wants(url))
    }

    fn offer(&self, p: &PrincipalId, page: IndexedPage<'_>) {
        if let Some(local) = &self.local {
            local.offer(p, page);
        }
    }
}
