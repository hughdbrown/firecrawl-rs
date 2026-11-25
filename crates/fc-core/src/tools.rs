//! Domain types and seams of the Alexandria-compatible tool registry (`fc-tools`).

use async_trait::async_trait;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::{FcResult, PrincipalId};

/// One provider call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub provider: String,
    pub capability: String,
    pub options: Map<String, Value>,
}

/// How much of a contract discovery returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolDetail {
    #[default]
    Compact,
    Summary,
    Full,
}

impl ToolDetail {
    /// Parse the wire value.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "compact" => Some(Self::Compact),
            "summary" => Some(Self::Summary),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Tool discovery a search asked for (`alexandria` source, `domainTools`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolsWanted {
    /// Tools that match the query by meaning.
    pub semantic: bool,
    /// Tools whose provider covers a result's website.
    pub domain: bool,
    /// Skill cards that match the query (the `skills` source of the pinned SDKs).
    pub skills: bool,
    pub detail: ToolDetail,
}

/// A saved team skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub slug: String,
    pub version: u64,
    pub name: String,
    pub description: String,
    pub body: String,
    pub enabled: bool,
    pub discoverable: bool,
    pub updated_at: OffsetDateTime,
}

/// Outcome of a skill write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillWrite {
    Saved(Skill),
    /// The slug is taken, or the skill changed since `base_version`.
    Conflict,
    /// Unknown, or owned by someone else.
    NotFound,
    /// The per-principal limit is reached.
    Full,
}

/// Changes to a skill; `None` keeps the current value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillChange {
    pub name: Option<String>,
    pub description: Option<String>,
    pub body: Option<String>,
    pub enabled: Option<bool>,
    pub discoverable: Option<bool>,
}

/// Principal-scoped skill storage.
#[async_trait]
pub trait SkillStore: Send + Sync + std::fmt::Debug {
    async fn list_skills(&self, p: &PrincipalId) -> FcResult<Vec<Skill>>;
    /// Create `skill` (its version is 1) unless the slug is taken or `max` skills exist.
    async fn create_skill(
        &self,
        p: &PrincipalId,
        skill: &Skill,
        max: usize,
    ) -> FcResult<SkillWrite>;
    async fn update_skill(
        &self,
        p: &PrincipalId,
        slug: &str,
        base_version: u64,
        change: &SkillChange,
        now: OffsetDateTime,
    ) -> FcResult<SkillWrite>;
}
