//! The GitHub REST API: repository metadata, issue and pull-request search, READMEs and skills.

use fc_core::PrincipalId;
use fc_core::index::DevKind;
use fc_net::{PoliteClient, UpstreamError, UpstreamRequest};
use serde_json::Value;

use crate::upstream::{list, text};

/// Repository metadata that filters need.
#[derive(Debug, Clone, Default)]
pub(crate) struct Repo {
    pub(crate) slug: String,
    pub(crate) description: String,
    pub(crate) language: Option<String>,
    pub(crate) topics: Vec<String>,
    /// SPDX id, verbatim.
    pub(crate) license: Option<String>,
    pub(crate) stars: u64,
    pub(crate) archived: bool,
    pub(crate) fork: bool,
    pub(crate) has_issues: bool,
}

/// An issue or pull request.
#[derive(Debug, Clone)]
pub(crate) struct Thread {
    pub(crate) kind: DevKind,
    pub(crate) slug: String,
    pub(crate) number: u64,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) body: String,
}

#[derive(Debug, Clone)]
pub(crate) struct GitHub {
    /// Core and search quotas are separate, so each has its own pacing and pause.
    pub(crate) core: PoliteClient,
    pub(crate) search: PoliteClient,
    pub(crate) token: String,
}

impl GitHub {
    fn request(&self, url: url::Url, accept: &str) -> UpstreamRequest {
        let mut r = UpstreamRequest::get(url)
            .header("accept", accept)
            .header("x-github-api-version", "2022-11-28");
        if !self.token.is_empty() {
            r = r.header("authorization", format!("Bearer {}", self.token));
        }
        r
    }

    pub(crate) fn has_token(&self) -> bool {
        !self.token.is_empty()
    }

    async fn find(
        &self,
        p: &PrincipalId,
        what: &str,
        q: &str,
        want: usize,
    ) -> Result<Vec<Value>, UpstreamError> {
        let mut url = self.search.url(&["search", what])?;
        url.query_pairs_mut()
            .append_pair("q", q)
            .append_pair("per_page", &want.clamp(1, 100).to_string());
        let request = self.request(url, "application/vnd.github+json");
        match self.search.send(p, request).await {
            Ok(body) => Ok(list(&body.json()?, "items").to_vec()),
            // 422: a scoped repository does not exist or is private.
            Err(UpstreamError::Status(422)) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn threads(
        &self,
        p: &PrincipalId,
        q: &str,
        want: usize,
    ) -> Result<Vec<Thread>, UpstreamError> {
        let items = self.find(p, "issues", q, want).await?;
        Ok(items.iter().filter_map(thread).collect())
    }

    pub(crate) async fn repositories(
        &self,
        p: &PrincipalId,
        q: &str,
        want: usize,
    ) -> Result<Vec<Repo>, UpstreamError> {
        let items = self.find(p, "repositories", q, want).await?;
        Ok(items.iter().filter_map(repo).collect())
    }

    /// `(slug, path, html URL)` of matching agent-skill files. Needs a token.
    pub(crate) async fn skill_files(
        &self,
        p: &PrincipalId,
        q: &str,
        want: usize,
    ) -> Result<Vec<(String, String, String)>, UpstreamError> {
        let items = self.find(p, "code", q, want).await?;
        Ok(items
            .iter()
            .filter_map(|v| {
                Some((
                    text(v.get("repository")?, "full_name")?,
                    text(v, "path")?,
                    text(v, "html_url")?,
                ))
            })
            .collect())
    }

    /// `None` = no such repository.
    pub(crate) async fn repo(
        &self,
        p: &PrincipalId,
        slug: &str,
    ) -> Result<Option<Repo>, UpstreamError> {
        let Some((owner, name)) = split(slug) else {
            return Ok(None);
        };
        let url = self.core.url(&["repos", owner, name])?;
        let request = self.request(url, "application/vnd.github+json");
        match self.core.send(p, request).await {
            Ok(body) => Ok(repo(&body.json()?)),
            Err(UpstreamError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `None` = the repository has no README.
    pub(crate) async fn readme(
        &self,
        p: &PrincipalId,
        slug: &str,
    ) -> Result<Option<String>, UpstreamError> {
        let Some((owner, name)) = split(slug) else {
            return Ok(None);
        };
        let url = self.core.url(&["repos", owner, name, "readme"])?;
        self.raw(p, url).await
    }

    pub(crate) async fn file(
        &self,
        p: &PrincipalId,
        slug: &str,
        path: &str,
    ) -> Result<Option<String>, UpstreamError> {
        let Some((owner, name)) = split(slug) else {
            return Ok(None);
        };
        let mut segments = vec!["repos", owner, name, "contents"];
        segments.extend(path.split('/'));
        let url = self.core.url(&segments)?;
        self.raw(p, url).await
    }

    async fn raw(&self, p: &PrincipalId, url: url::Url) -> Result<Option<String>, UpstreamError> {
        let request = self.request(url, "application/vnd.github.raw+json");
        match self.core.send(p, request).await {
            Ok(body) => Ok(Some(body.text()?.to_string())),
            Err(UpstreamError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// `owner/name` with characters GitHub allows.
pub(crate) fn split(slug: &str) -> Option<(&str, &str)> {
    let (owner, name) = slug.split_once('/')?;
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !matches!(s, "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (ok(owner) && ok(name)).then_some((owner, name))
}

fn repo(v: &Value) -> Option<Repo> {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    Some(Repo {
        slug: text(v, "full_name")?,
        description: text(v, "description").unwrap_or_default(),
        language: text(v, "language"),
        topics: list(v, "topics")
            .iter()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect(),
        license: v.get("license").and_then(|l| text(l, "spdx_id")),
        stars: v
            .get("stargazers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        archived: flag("archived"),
        fork: flag("fork"),
        has_issues: flag("has_issues"),
    })
}

fn thread(v: &Value) -> Option<Thread> {
    let slug = text(v, "repository_url")?
        .rsplit_once("/repos/")?
        .1
        .to_string();
    Some(Thread {
        kind: if v.get("pull_request").is_some() {
            DevKind::PullRequest
        } else {
            DevKind::Issue
        },
        slug,
        number: v.get("number")?.as_u64()?,
        url: text(v, "html_url")?,
        title: text(v, "title").unwrap_or_default(),
        body: text(v, "body").unwrap_or_default(),
    })
}
