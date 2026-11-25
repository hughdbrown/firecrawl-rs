//! Domain types and seams of the specialized indexes (`fc-index`): research, proteins,
//! developer and gov search.

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::{FcResult, PrincipalId};

/// A source that did not contribute, with a caller-safe reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIssue {
    pub source: String,
    pub reason: String,
}

/// A result plus the sources that failed while producing it.
#[derive(Debug, Clone, PartialEq)]
pub struct Sourced<T> {
    pub value: T,
    pub issues: Vec<SourceIssue>,
}

impl<T> Sourced<T> {
    /// A result every source contributed to.
    pub fn complete(value: T) -> Self {
        Self {
            value,
            issues: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaperSort {
    #[default]
    Relevance,
    DateDesc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PaperQuery {
    pub query: String,
    pub k: usize,
    pub authors: Vec<String>,
    pub categories: Vec<String>,
    /// Inclusive `YYYY-MM-DD` bounds on the created or updated date.
    pub from: Option<String>,
    pub to: Option<String>,
    pub sort: PaperSort,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaperSignals {
    pub structural: f64,
    pub semantic: f64,
    pub article_rank: f64,
    pub seed_overlap: u32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Paper {
    pub paper_id: String,
    pub primary_id: String,
    pub ids: BTreeMap<String, Vec<String>>,
    pub title: String,
    pub abstract_text: String,
    pub authors: Vec<String>,
    pub categories: Vec<String>,
    /// `YYYY-MM-DD`.
    pub created: Option<String>,
    pub updated: Option<String>,
    pub score: f64,
    pub signals: Option<PaperSignals>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Passage {
    pub text: String,
    pub score: f64,
}

/// One paper, with passages in read mode.
#[derive(Debug, Clone, PartialEq)]
pub struct PaperView {
    pub paper: Paper,
    pub passages: Option<Vec<Passage>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SimilarMode {
    #[default]
    Similar,
    Citers,
    References,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimilarQuery {
    /// The primary seed first, then anchors.
    pub seeds: Vec<String>,
    pub intent: String,
    pub mode: SimilarMode,
    pub k: usize,
    pub rerank: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimilarPapers {
    pub results: Vec<Paper>,
    pub pool_size: usize,
    pub truncated: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Organism {
    pub taxon_id: u64,
    pub scientific_name: String,
    pub common_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProteinMatch {
    Accession,
    SecondaryAccession,
    EntryName,
    Gene,
    Synonym,
    Name,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProteinEvidence {
    pub kind: &'static str,
    pub eco: Option<String>,
    pub paper_id: Option<String>,
    pub from_protein: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProteinStatement {
    pub text: String,
    pub note: bool,
    pub molecule: Option<String>,
    pub topology: Option<String>,
    pub orientation: Option<String>,
    pub disease_name: Option<String>,
    pub disease_acronym: Option<String>,
    pub mim_id: Option<String>,
    pub evidence: Vec<ProteinEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoTerm {
    pub id: String,
    pub term: String,
    pub code: String,
    pub assigned_by: String,
    pub paper_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProteinInteraction {
    pub partner: String,
    pub partner_molecule: Option<String>,
    pub partner_gene: Option<String>,
    pub molecule: Option<String>,
    pub organism_differs: bool,
    pub experiments: u64,
    pub intact_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProteinFeature {
    pub kind: &'static str,
    pub start: Option<u64>,
    pub end: Option<u64>,
    pub molecule: Option<String>,
    pub description: Option<String>,
    pub id: Option<String>,
    pub ligand: Option<String>,
    pub ligand_id: Option<String>,
    pub evidence: Vec<ProteinEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProteinCandidate {
    pub accession: String,
    pub entry_name: String,
    pub gene: Option<String>,
    pub name: String,
    pub organism: Organism,
    pub matched_by: ProteinMatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProteinEntry {
    pub head: ProteinCandidate,
    pub synonyms: Vec<String>,
    pub url: String,
    pub subcellular_location: Vec<ProteinStatement>,
    pub function: Vec<ProteinStatement>,
    pub go_cellular_component: Vec<GoTerm>,
    pub length: Option<u64>,
    pub mass: Option<u64>,
    pub disease: Vec<ProteinStatement>,
    pub ptm: Vec<ProteinStatement>,
    pub subunit: Vec<ProteinStatement>,
    pub tissue_specificity: Vec<ProteinStatement>,
    pub domain: Vec<ProteinStatement>,
    pub interactions: Vec<ProteinInteraction>,
    pub interaction_count: usize,
    pub features: Vec<ProteinFeature>,
    pub feature_count: usize,
    pub variant_count: usize,
    pub pdb_count: usize,
    pub paper_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProteinOutcome {
    Found(Box<ProteinEntry>),
    Ambiguous {
        candidates: Vec<ProteinCandidate>,
        count: usize,
    },
    NotFound,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProteinLookup {
    /// UniProt release, such as `2026_04`.
    pub release: String,
    pub outcome: ProteinOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DevKind {
    Doc,
    Issue,
    PullRequest,
    Readme,
}

impl DevKind {
    pub const ALL: [Self; 4] = [Self::Doc, Self::Issue, Self::PullRequest, Self::Readme];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Doc => "doc",
            Self::Issue => "issue",
            Self::PullRequest => "pull_request",
            Self::Readme => "readme",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeveloperQuery {
    pub query: String,
    pub k: usize,
    /// Empty = all.
    pub types: Vec<DevKind>,
    /// `None` = not sent; the response then has no `repos`.
    pub repos: Option<Vec<String>>,
    pub sources: Option<Vec<String>>,
    pub skills_only: bool,
    pub passages: usize,
    pub language: Option<String>,
    pub topics: Vec<String>,
    pub license: Option<String>,
    pub min_stars: Option<u64>,
    pub max_stars: Option<u64>,
    pub archived: Option<bool>,
    pub fork: Option<bool>,
}

impl DeveloperQuery {
    /// Defaults for a plain query.
    #[must_use]
    pub fn new(query: impl Into<String>, k: usize) -> Self {
        Self {
            query: query.into(),
            k,
            passages: 1,
            ..Self::default()
        }
    }

    /// Filters that only repositories have.
    #[must_use]
    pub fn has_repo_filters(&self) -> bool {
        self.language.is_some()
            || !self.topics.is_empty()
            || self.license.is_some()
            || self.min_stars.is_some()
            || self.max_stars.is_some()
            || self.archived.is_some()
            || self.fork.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevPassage {
    pub text: String,
    pub citation_url: Option<String>,
    /// Byte length of the full passage when `text` is cut to a prefix.
    pub full_len: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevResult {
    pub id: String,
    pub url: String,
    pub title: Option<String>,
    pub passages: Vec<DevPassage>,
    pub license: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    pub repo: String,
    pub canonical: Option<String>,
    pub indexed: bool,
    pub issue: bool,
    pub pull_request: bool,
    pub readme: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeveloperPage {
    pub partial: bool,
    pub results: Vec<DevResult>,
    pub repos: Option<Vec<RepoStatus>>,
    /// `(id, indexed)`.
    pub sources: Option<Vec<(String, bool)>>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GovQuery {
    pub query: String,
    pub k: usize,
    /// `us` or `us-xx`.
    pub jurisdiction: Option<String>,
    pub court: Option<String>,
    pub court_type: Option<&'static str>,
    pub cites: Vec<String>,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GovResult {
    pub url: String,
    pub title: String,
    pub description: String,
    pub jurisdiction: Option<String>,
    pub court: Option<String>,
    pub court_type: Option<&'static str>,
    pub cites: Vec<String>,
    pub cited_as: Vec<String>,
    pub lang: Option<String>,
    /// Unix milliseconds, for pages crawled into the local index.
    pub updated_at: Option<i64>,
}

/// The research index.
#[async_trait]
pub trait ResearchIndex: Send + Sync + std::fmt::Debug {
    async fn search_papers(&self, p: &PrincipalId, q: &PaperQuery)
    -> FcResult<Sourced<Vec<Paper>>>;
    /// `None` = unknown paper. With `read`, `(question, k)`, passages are included.
    async fn paper(
        &self,
        p: &PrincipalId,
        id: &str,
        read: Option<(&str, usize)>,
    ) -> FcResult<Sourced<Option<PaperView>>>;
    async fn similar(&self, p: &PrincipalId, q: &SimilarQuery) -> FcResult<Sourced<SimilarPapers>>;
    async fn protein(
        &self,
        p: &PrincipalId,
        protein: &str,
        organism: &str,
    ) -> FcResult<ProteinLookup>;
}

/// The developer index.
#[async_trait]
pub trait DeveloperIndex: Send + Sync + std::fmt::Debug {
    async fn search_developer(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
    ) -> FcResult<Sourced<DeveloperPage>>;
}

/// The government index.
#[async_trait]
pub trait GovIndex: Send + Sync + std::fmt::Debug {
    async fn search_gov(&self, p: &PrincipalId, q: &GovQuery) -> FcResult<Sourced<Vec<GovResult>>>;
}

/// A crawled page offered to the local index.
#[derive(Debug, Clone, Copy)]
pub struct IndexedPage<'a> {
    pub url: &'a str,
    pub title: Option<&'a str>,
    pub markdown: &'a str,
}

/// Where crawled pages are offered. Implementations keep only opted-in hosts. Callers must not
/// offer zero-data-retention, credentialed or cache-opted-out pages.
pub trait PageSink: Send + Sync + std::fmt::Debug {
    /// Whether any source wants this URL (so callers can skip building Markdown).
    fn wants(&self, url: &str) -> bool;
    fn offer(&self, p: &PrincipalId, page: IndexedPage<'_>);
}
