//! Developer search: GitHub issues, merged pull requests and READMEs, plus the local index of
//! opted-in documentation crawls.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::config_indexes::LocalSourceKind;
use fc_core::index::{
    DevKind, DevPassage, DevResult, DeveloperPage, DeveloperQuery, RepoStatus, Sourced,
};
use fc_core::{FcError, FcResult, PrincipalId};
use futures::future::join_all;

use crate::github::{self, GitHub, Repo};
use crate::local::{LocalHit, LocalIndex, LocalQuery};
use crate::rank;
use crate::upstream::{Gather, client};

/// Repositories whose README or metadata is fetched for one request.
const READMES: usize = 5;
const READMES_WITH_TOKEN: usize = 15;
/// GitHub refuses longer searches.
const MAX_QUERY_CHARS: usize = 200;
const SCOPED_REPOS: usize = 8;

#[derive(Debug)]
pub(crate) struct Developer {
    github: Option<GitHub>,
    local: Option<LocalIndex>,
}

/// A result before ranking.
struct Hit {
    result: DevResult,
    slug: Option<String>,
    text: String,
    /// Where passages link to.
    anchored: bool,
}

impl Developer {
    pub(crate) fn new(config: &Config, local: Option<LocalIndex>) -> Self {
        let base = &config.indexes.base_urls.github;
        let token = config.indexes.github_token.clone();
        // Anonymous callers get 10 searches a minute and 60 other requests an hour.
        let pace = Duration::from_millis(if token.is_empty() { 500 } else { 100 });
        let github = match (client(config, base, pace, 4), client(config, base, pace, 2)) {
            (Some(core), Some(search)) => Some(GitHub {
                core,
                search,
                token,
            }),
            _ => None,
        };
        Self { github, local }
    }

    pub(crate) async fn search(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
    ) -> FcResult<Sourced<DeveloperPage>> {
        check(q)?;
        let types: Vec<DevKind> = if q.types.is_empty() {
            DevKind::ALL.to_vec()
        } else {
            q.types.clone()
        };
        let repo_types: Vec<DevKind> = types
            .iter()
            .copied()
            .filter(|t| *t != DevKind::Doc)
            .collect();
        // Repository filters describe no documentation page, so they exclude pages unless the
        // caller also scoped the documentation half. `repos` and `sources` each scope only
        // their own half.
        let docs = types.contains(&DevKind::Doc) && (q.sources.is_some() || !q.has_repo_filters());

        let mut gather = Gather::default();
        let (statuses, known) = self.repo_statuses(p, q, &mut gather).await;
        let mut lists: Vec<Vec<Hit>> = Vec::new();
        if docs {
            lists.extend(self.docs(p, q));
        }
        if !repo_types.is_empty() {
            match &self.github {
                Some(gh) => {
                    lists.extend(
                        self.repositories_half(p, q, gh, &repo_types, known, &mut gather)
                            .await,
                    );
                }
                None => gather.note("github", "is turned off"),
            }
        }
        let results = rank_hits(q, lists);
        let results = self.with_licenses(p, results).await;
        let sources = q.sources.as_ref().map(|ids| {
            ids.iter()
                .map(|id| {
                    let indexed = self
                        .local
                        .as_ref()
                        .is_some_and(|l| l.has_source(id, LocalSourceKind::Developer));
                    (id.clone(), indexed)
                })
                .collect()
        });
        let partial = !gather.issues.is_empty();
        gather.finish(DeveloperPage {
            partial,
            results,
            repos: statuses,
            sources,
        })
    }

    /// Echo the requested repositories, and keep their metadata for filtering.
    async fn repo_statuses(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
        gather: &mut Gather,
    ) -> (Option<Vec<RepoStatus>>, Vec<Repo>) {
        let Some(slugs) = &q.repos else {
            return (None, Vec::new());
        };
        let Some(gh) = &self.github else {
            return (Some(Vec::new()), Vec::new());
        };
        let looked_up = join_all(slugs.iter().map(|s| async move {
            let repo = gh.repo(p, s).await;
            let readme = match &repo {
                Ok(Some(r)) => gh.readme(p, &r.slug).await.map(|t| t.is_some()),
                _ => Ok(false),
            };
            (repo, readme)
        }))
        .await;
        let mut known = Vec::new();
        let statuses = slugs
            .iter()
            .zip(looked_up)
            .map(|(slug, (repo, readme))| {
                let repo = gather.take("github repository", repo).flatten();
                let readme = gather.take("github readme", readme).unwrap_or(false);
                let status = RepoStatus {
                    repo: slug.clone(),
                    canonical: repo
                        .as_ref()
                        .map(|r| r.slug.clone())
                        .filter(|s| !s.eq_ignore_ascii_case(slug)),
                    indexed: repo.is_some(),
                    issue: repo.as_ref().is_some_and(|r| r.has_issues),
                    pull_request: repo.is_some(),
                    readme,
                };
                known.extend(repo);
                status
            })
            .collect();
        (Some(statuses), known)
    }

    fn docs(&self, p: &PrincipalId, q: &DeveloperQuery) -> Vec<Vec<Hit>> {
        let Some(local) = &self.local else {
            return Vec::new();
        };
        let hits = local.search(
            p,
            &LocalQuery {
                text: &q.query,
                kind: LocalSourceKind::Developer,
                sources: q.sources.as_deref(),
                host: None,
                jurisdiction: None,
                skills_only: q.skills_only,
                limit: q.k,
            },
        );
        vec![hits.into_iter().map(doc_hit).collect()]
    }

    async fn repositories_half(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
        gh: &GitHub,
        types: &[DevKind],
        known: Vec<Repo>,
        gather: &mut Gather,
    ) -> Vec<Vec<Hit>> {
        let words = search_words(&q.query);
        // Which repositories the search is limited to; `None` = any.
        let scope: Option<Vec<Repo>> = if q.repos.is_some() {
            Some(known.into_iter().filter(|r| passes(r, q)).collect())
        } else if q.topics.is_empty()
            && q.license.is_none()
            && q.min_stars.is_none()
            && q.max_stars.is_none()
            && q.fork.is_none()
        {
            None
        } else {
            // Issue search has no such filters: find matching repositories first.
            let mut found = Vec::new();
            for text in [words.as_str(), ""] {
                let query = format!("{text} {}", repo_qualifiers(q));
                let repos = gh.repositories(p, query.trim(), 30).await;
                if let Some(r) = gather.take("github repositories", repos) {
                    found = r.into_iter().filter(|r| passes(r, q)).collect();
                }
                if !found.is_empty() {
                    break;
                }
            }
            Some(found)
        };
        if scope.as_ref().is_some_and(Vec::is_empty) {
            return Vec::new();
        }
        if q.skills_only {
            return self.skills(p, q, gh, scope.as_deref(), gather).await;
        }
        let scope_text: String = scope
            .iter()
            .flatten()
            .take(SCOPED_REPOS)
            .fold(String::new(), |s, r| format!("{s} repo:{}", r.slug));
        let mut out = Vec::new();
        let threads = [
            (DevKind::Issue, "is:issue"),
            (DevKind::PullRequest, "is:pr is:merged"),
        ];
        let searches = threads
            .into_iter()
            .filter(|(kind, _)| types.contains(kind))
            .map(|(_, qualifier)| {
                let mut query = format!("{words} {qualifier}{scope_text}");
                if scope.is_none() {
                    if let Some(l) = &q.language {
                        query.push_str(&format!(" language:{}", quoted(l)));
                    }
                    if let Some(a) = q.archived {
                        query.push_str(&format!(" archived:{a}"));
                    }
                }
                async move { gh.threads(p, &query, q.k).await }
            });
        for result in join_all(searches).await {
            if let Some(list) = gather.take("github search", result) {
                out.push(list.into_iter().map(thread_hit).collect());
            }
        }
        if types.contains(&DevKind::Readme) {
            out.push(
                self.readmes(p, q, gh, &words, scope.as_deref(), gather)
                    .await,
            );
        }
        out
    }

    async fn readmes(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
        gh: &GitHub,
        words: &str,
        scope: Option<&[Repo]>,
        gather: &mut Gather,
    ) -> Vec<Hit> {
        let repos = match scope {
            Some(list) => list.to_vec(),
            None => {
                let query = format!("{words} in:readme,name,description {}", repo_qualifiers(q));
                let found = gh.repositories(p, query.trim(), q.k).await;
                gather
                    .take("github repositories", found)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| passes(r, q))
                    .collect()
            }
        };
        let budget = if gh.has_token() {
            READMES_WITH_TOKEN
        } else {
            READMES
        };
        let budget = budget.min(q.k);
        let texts = join_all(repos.iter().take(budget).map(|r| gh.readme(p, &r.slug))).await;
        let mut hits = Vec::new();
        for (repo, readme) in repos.iter().zip(texts) {
            let Some(body) = gather.take("github readme", readme).flatten() else {
                continue;
            };
            hits.push(readme_hit(repo, body));
        }
        // The rest are still matches; their description stands in for the README.
        for repo in repos.iter().skip(budget) {
            if !repo.description.is_empty() {
                hits.push(readme_hit(repo, repo.description.clone()));
            }
        }
        hits
    }

    async fn skills(
        &self,
        p: &PrincipalId,
        q: &DeveloperQuery,
        gh: &GitHub,
        scope: Option<&[Repo]>,
        gather: &mut Gather,
    ) -> Vec<Vec<Hit>> {
        if !gh.has_token() {
            gather.note(
                "github skills",
                "need indexes.github_token: GitHub code search refuses anonymous callers",
            );
            return Vec::new();
        }
        let mut query = format!("{} filename:SKILL.md", search_words(&q.query));
        for r in scope.into_iter().flatten().take(SCOPED_REPOS) {
            query.push_str(&format!(" repo:{}", r.slug));
        }
        let files = gh.skill_files(p, &query, q.k).await;
        let files = gather.take("github skills", files).unwrap_or_default();
        let bodies = join_all(
            files
                .iter()
                .take(READMES_WITH_TOKEN)
                .map(|(slug, path, _)| gh.file(p, slug, path)),
        )
        .await;
        let mut hits = Vec::new();
        for ((slug, path, url), body) in files.into_iter().zip(bodies) {
            let Some(body) = gather.take("github skills", body).flatten() else {
                continue;
            };
            hits.push(Hit {
                result: DevResult {
                    id: format!("skill:{slug}/{path}"),
                    url,
                    title: Some(path.trim_end_matches("/SKILL.md").to_string()),
                    passages: Vec::new(),
                    license: None,
                },
                slug: Some(slug),
                text: body,
                anchored: true,
            });
        }
        vec![hits]
    }

    /// Licenses of the repositories in the results, within a small request budget.
    async fn with_licenses(&self, p: &PrincipalId, hits: Vec<Hit>) -> Vec<DevResult> {
        let Some(gh) = &self.github else {
            return hits.into_iter().map(|h| h.result).collect();
        };
        let mut wanted: Vec<String> = Vec::new();
        for h in &hits {
            if let Some(s) = &h.slug
                && h.result.license.is_none()
                && !wanted.contains(s)
            {
                wanted.push(s.clone());
            }
        }
        wanted.truncate(if gh.has_token() { 30 } else { 3 });
        let repos = join_all(wanted.iter().map(|s| gh.repo(p, s))).await;
        let licenses: HashMap<String, String> = wanted
            .into_iter()
            .zip(repos)
            .filter_map(|(s, r)| Some((s, r.ok()??.license?)))
            .collect();
        hits.into_iter()
            .map(|mut h| {
                if h.result.license.is_none() {
                    h.result.license = h.slug.and_then(|s| licenses.get(&s).cloned());
                }
                h.result
            })
            .collect()
    }
}

/// Combinations that cannot match anything.
fn check(q: &DeveloperQuery) -> FcResult<()> {
    if q.types.is_empty() {
        return Ok(());
    }
    let only_docs = q.types.iter().all(|t| *t == DevKind::Doc);
    if q.repos.is_some() && only_docs {
        return Err(FcError::bad_request(
            "repos cannot match any requested type; add repository types or drop repos",
        ));
    }
    if q.sources.is_some() && !q.types.contains(&DevKind::Doc) {
        return Err(FcError::bad_request(
            "sources cannot match any requested type; add doc or drop sources",
        ));
    }
    Ok(())
}

fn passes(r: &Repo, q: &DeveloperQuery) -> bool {
    let same =
        |a: &Option<String>, b: &String| a.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(b));
    q.language.as_ref().is_none_or(|l| same(&r.language, l))
        && q.license.as_ref().is_none_or(|l| same(&r.license, l))
        && q.topics
            .iter()
            .all(|t| r.topics.iter().any(|x| x.eq_ignore_ascii_case(t)))
        && q.min_stars.is_none_or(|n| r.stars >= n)
        && q.max_stars.is_none_or(|n| r.stars <= n)
        && q.archived.is_none_or(|a| r.archived == a)
        && q.fork.is_none_or(|f| r.fork == f)
}

/// A value as one search token, without characters that would start another qualifier.
fn quoted(s: &str) -> String {
    let clean: String = s
        .chars()
        .filter(|c| !matches!(c, '"' | '\\' | ':') && !c.is_control())
        .collect();
    if clean.contains(' ') {
        format!("\"{clean}\"")
    } else {
        clean
    }
}

fn repo_qualifiers(q: &DeveloperQuery) -> String {
    let mut out = String::new();
    let mut push = |s: String| {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&s);
    };
    if let Some(l) = &q.language {
        push(format!("language:{}", quoted(l)));
    }
    for t in &q.topics {
        push(format!("topic:{}", quoted(t)));
    }
    if let Some(l) = &q.license {
        push(format!("license:{}", quoted(l)));
    }
    match (q.min_stars, q.max_stars) {
        (Some(a), Some(b)) => push(format!("stars:{a}..{b}")),
        (Some(a), None) => push(format!("stars:>={a}")),
        (None, Some(b)) => push(format!("stars:<={b}")),
        (None, None) => {}
    }
    if let Some(a) = q.archived {
        push(format!("archived:{a}"));
    }
    // GitHub leaves forks out unless asked.
    if q.fork == Some(true) {
        push("fork:only".into());
    }
    out
}

/// The query as plain words: no caller text can become a qualifier or an operator.
fn search_words(query: &str) -> String {
    let mut out = String::new();
    for w in
        query.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '#' | '+')))
    {
        let w = w.trim_matches(|c: char| matches!(c, '-' | '.' | '+'));
        if w.is_empty() || matches!(w, "AND" | "OR" | "NOT") {
            continue;
        }
        if out.chars().count() + w.chars().count() + 1 > MAX_QUERY_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

fn thread_hit(t: github::Thread) -> Hit {
    Hit {
        result: DevResult {
            id: format!("{}:{}#{}", t.kind.as_str(), t.slug, t.number),
            url: t.url,
            title: Some(t.title.clone()).filter(|s| !s.is_empty()),
            passages: Vec::new(),
            license: None,
        },
        slug: Some(t.slug),
        text: if t.body.trim().is_empty() {
            t.title
        } else {
            t.body
        },
        anchored: false,
    }
}

fn readme_hit(r: &Repo, body: String) -> Hit {
    Hit {
        result: DevResult {
            id: format!("readme:{}", r.slug),
            url: format!("https://github.com/{}", r.slug),
            title: Some(r.slug.clone()),
            passages: Vec::new(),
            license: r.license.clone(),
        },
        slug: Some(r.slug.clone()),
        text: body,
        anchored: true,
    }
}

fn doc_hit(h: LocalHit) -> Hit {
    Hit {
        result: DevResult {
            id: format!("doc:{}", h.url),
            url: h.url,
            title: h.title,
            passages: Vec::new(),
            license: None,
        },
        slug: None,
        text: h.body,
        anchored: true,
    }
}

/// Fuse the lists, pick each result's passages, and keep the best `k`.
fn rank_hits(q: &DeveloperQuery, lists: Vec<Vec<Hit>>) -> Vec<Hit> {
    let mut all: Vec<(f64, Hit)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for list in lists {
        for (rank, hit) in list.into_iter().enumerate() {
            if seen.insert(hit.result.id.clone()) {
                all.push((rank::rrf(rank), hit));
            }
        }
    }
    let texts: Vec<String> = all
        .iter()
        .map(|(_, h)| {
            let title = h.result.title.as_deref().unwrap_or_default();
            format!("{title} {title} {}", rank::prefix(&h.text, 20_000))
        })
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let lexical = rank::bm25(&q.query, &refs);
    for (r, i) in rank::order(&lexical).into_iter().enumerate() {
        if lexical[i] > 0.0 {
            all[i].0 += rank::rrf(r);
        }
    }
    all.sort_by(|a, b| b.0.total_cmp(&a.0));
    all.truncate(q.k);
    all.into_iter()
        .map(|(_, mut h)| {
            h.result.passages = passages(q, &h);
            h
        })
        .collect()
}

fn passages(q: &DeveloperQuery, hit: &Hit) -> Vec<DevPassage> {
    let chunks = rank::chunk_markdown(&hit.text);
    let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
    let scores = rank::bm25(&q.query, &texts);
    let mut best: Vec<usize> = rank::order(&scores)
        .into_iter()
        .filter(|i| scores[*i] > 0.0)
        .take(q.passages)
        .collect();
    if best.is_empty() && !chunks.is_empty() {
        // The source matched on something else (its title): show its beginning.
        best.push(0);
    }
    best.into_iter()
        .map(|i| {
            let full = &chunks[i].text;
            let text = rank::prefix(full, rank::MAX_CHUNK_BYTES);
            DevPassage {
                text: text.to_string(),
                citation_url: chunks[i]
                    .anchor
                    .as_ref()
                    .filter(|_| hit.anchored)
                    .map(|a| format!("{}#{a}", hit.result.url)),
                full_len: (text.len() < full.len()).then_some(full.len()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_text_cannot_add_qualifiers() {
        assert_eq!(
            search_words("how to retry 429? repo:evil/x is:open \"quoted\" NOT foo OR bar"),
            "how to retry 429 repo evil x is open quoted foo bar"
        );
        assert!(search_words(&"word ".repeat(500)).len() <= MAX_QUERY_CHARS);
        assert_eq!(quoted("C++ \"x\" repo:a"), "\"C++ x repoa\"");
    }

    #[test]
    fn filters_become_repository_qualifiers() {
        let mut q = DeveloperQuery::new("x", 5);
        q.language = Some("Rust".into());
        q.topics = vec!["async".into()];
        q.license = Some("MIT".into());
        q.min_stars = Some(5);
        q.max_stars = Some(50);
        q.archived = Some(false);
        q.fork = Some(true);
        assert_eq!(
            repo_qualifiers(&q),
            "language:Rust topic:async license:MIT stars:5..50 archived:false fork:only"
        );
    }

    #[test]
    fn impossible_filters_are_refused() {
        let mut q = DeveloperQuery::new("x", 5);
        q.types = vec![DevKind::Doc];
        q.repos = Some(vec!["a/b".into()]);
        assert!(
            check(&q)
                .unwrap_err()
                .message
                .contains("repos cannot match any requested type")
        );
        q.repos = None;
        q.types = vec![DevKind::Issue];
        q.sources = Some(vec!["docs".into()]);
        assert_eq!(
            check(&q).unwrap_err().message,
            "sources cannot match any requested type; add doc or drop sources"
        );
        q.types.clear();
        assert!(check(&q).is_ok());
    }

    #[test]
    fn long_passages_are_cut_and_say_so() {
        let hit = Hit {
            result: DevResult {
                id: "doc:x".into(),
                url: "https://x/".into(),
                title: None,
                passages: vec![],
                license: None,
            },
            slug: None,
            text: format!("# Set up\n\n```\n{}\n```", "retry ".repeat(600)),
            anchored: true,
        };
        let p = passages(&DeveloperQuery::new("retry", 1), &hit);
        assert_eq!(p[0].citation_url.as_deref(), Some("https://x/#set-up"));
        assert!(p[0].full_len.unwrap() > p[0].text.len());
    }
}
