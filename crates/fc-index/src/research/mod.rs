//! Research papers: OpenAlex, arXiv and Europe PMC (Semantic Scholar with a key).

mod arxiv;
mod europepmc;
mod fulltext;
mod ids;
mod openalex;
mod semantic_scholar;
mod similar;

use std::collections::HashMap;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::index::{
    Paper, PaperQuery, PaperSort, PaperView, Passage, SimilarPapers, SimilarQuery, Sourced,
};
use fc_core::{FcResult, PrincipalId};
use fc_docparse::DocumentPool;
use fc_net::{PoliteClient, RobotsCache, TargetFetcher, UpstreamError};
use serde_json::Value;

use crate::rank;
use crate::upstream::{Gather, client};
pub use ids::PaperRef;

/// What one source says about a paper.
#[derive(Debug, Clone, Default)]
pub(crate) struct Found {
    pub(crate) paper: Paper,
    /// OpenAlex work number.
    pub(crate) openalex: Option<String>,
    pub(crate) references: Vec<String>,
    pub(crate) related: Vec<String>,
    /// Open-access PDF, as named by a third party.
    pub(crate) pdf: Option<String>,
}

/// Research search over public sources.
#[derive(Debug)]
pub struct Research {
    openalex: Option<PoliteClient>,
    arxiv: Option<PoliteClient>,
    europepmc: Option<PoliteClient>,
    semantic_scholar: Option<PoliteClient>,
    openalex_key: String,
    semantic_scholar_key: String,
    fetcher: TargetFetcher,
    robots: RobotsCache,
    check_robots: bool,
    documents: DocumentPool,
}

impl Research {
    pub(crate) fn new(
        config: &Config,
        fetcher: TargetFetcher,
        robots: RobotsCache,
        documents: DocumentPool,
    ) -> Self {
        let b = &config.indexes.base_urls;
        let ms = Duration::from_millis;
        Self {
            openalex: client(config, &b.openalex, ms(120), 4),
            // arXiv asks for one connection and three seconds between requests.
            arxiv: client(config, &b.arxiv, ms(3000), 1),
            europepmc: client(config, &b.europepmc, ms(120), 4),
            // Without a key this API shares one pool with everyone and mostly answers 429.
            semantic_scholar: if config.indexes.semantic_scholar_key.is_empty() {
                None
            } else {
                client(config, &b.semantic_scholar, ms(1000), 1)
            },
            openalex_key: config.indexes.openalex_key.clone(),
            semantic_scholar_key: config.indexes.semantic_scholar_key.clone(),
            fetcher,
            robots,
            check_robots: config.fetch.respect_robots_default,
            documents,
        }
    }

    pub(crate) async fn search(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
    ) -> FcResult<Sourced<Vec<Paper>>> {
        // Filters are applied locally as well, so more candidates than `k` are fetched.
        let want = if q.authors.is_empty() && q.categories.is_empty() {
            q.k
        } else {
            (q.k * 3).clamp(50, 200)
        };
        let (oa, ax, ep, s2) = tokio::join!(
            self.openalex_search(p, q, want),
            self.arxiv_search(p, q, want),
            self.europepmc_search(p, q, want),
            self.s2_search(p, q, want),
        );
        let mut gather = Gather::default();
        let mut lists = Vec::new();
        for (name, list) in [
            ("openalex", oa),
            ("arxiv", ax),
            ("europepmc", ep),
            ("semantic_scholar", s2),
        ] {
            if let Some(list) = list
                && let Some(found) = gather.take(name, list)
            {
                lists.push(found);
            }
        }
        let mut papers = fuse(&q.query, lists);
        papers.retain(|f| matches_filters(&f.paper, q));
        let mut papers: Vec<Paper> = papers.into_iter().map(|f| f.paper).collect();
        papers.truncate(q.k);
        if q.sort == PaperSort::DateDesc {
            // Newest first; `None` sorts last because it is the smallest.
            papers.sort_by(|a, b| b.created.cmp(&a.created));
        }
        for paper in &mut papers {
            paper.authors.truncate(20);
        }
        gather.finish(papers)
    }

    /// Resolve one paper from every source that can know its ID.
    async fn resolve(&self, p: &PrincipalId, id: &PaperRef, gather: &mut Gather) -> Option<Found> {
        let (oa, ax, ep) = tokio::join!(
            self.openalex_get(p, id),
            self.arxiv_get(p, id),
            self.europepmc_get(p, id),
        );
        let mut found: Option<Found> = None;
        for (name, hit) in [("openalex", oa), ("arxiv", ax), ("europepmc", ep)] {
            let Some(hit) = hit else { continue };
            // "Not found" is an answer, not a failure.
            let hit = match hit {
                Err(UpstreamError::NotFound) => Ok(None),
                other => other,
            };
            if let Some(Some(next)) = gather.take(name, hit) {
                found = Some(match found {
                    Some(have) => merge(have, next),
                    None => next,
                });
            }
        }
        found
    }

    pub(crate) async fn paper(
        &self,
        p: &PrincipalId,
        id: &str,
        read: Option<(&str, usize)>,
    ) -> FcResult<Sourced<Option<PaperView>>> {
        let Some(id) = PaperRef::parse(id) else {
            return Ok(Sourced::complete(None));
        };
        let mut gather = Gather::default();
        let Some(found) = self.resolve(p, &id, &mut gather).await else {
            // Unknown only if a source said so; a paper no source could look up is an error.
            return gather.finish(None);
        };
        let passages = match read {
            None => None,
            Some((question, k)) => {
                let text = self.full_text(p, &found, &mut gather).await;
                Some(text.map_or_else(Vec::new, |t| passages(&t, question, k)))
            }
        };
        gather.finish(Some(PaperView {
            paper: found.paper,
            passages,
        }))
    }

    pub(crate) async fn similar(
        &self,
        p: &PrincipalId,
        q: &SimilarQuery,
    ) -> FcResult<Sourced<SimilarPapers>> {
        self.similar_papers(p, q).await
    }
}

/// The passages of `text` that match `question`, best first.
fn passages(text: &str, question: &str, k: usize) -> Vec<Passage> {
    let chunks = rank::chunk_markdown(text);
    let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
    let scores = rank::bm25(question, &texts);
    rank::order(&scores)
        .into_iter()
        .filter(|i| scores[*i] > 0.0)
        .take(k)
        .map(|i| Passage {
            text: rank::prefix(texts[i], 4 * rank::MAX_CHUNK_BYTES).to_string(),
            score: scores[i],
        })
        .collect()
}

/// Merge what two sources say about one paper; `a` wins where both know.
fn merge(mut a: Found, b: Found) -> Found {
    for (ns, values) in b.paper.ids {
        let have = a.paper.ids.entry(ns).or_default();
        for v in values {
            if !have.contains(&v) {
                have.push(v);
            }
        }
    }
    if a.paper.title.is_empty() {
        a.paper.title = b.paper.title;
    }
    if a.paper.abstract_text.len() < b.paper.abstract_text.len() {
        a.paper.abstract_text = b.paper.abstract_text;
    }
    if a.paper.authors.is_empty() {
        a.paper.authors = b.paper.authors;
    }
    for c in b.paper.categories {
        if !a.paper.categories.contains(&c) {
            a.paper.categories.push(c);
        }
    }
    // The earliest known creation and the latest known update.
    a.paper.created = [a.paper.created, b.paper.created]
        .into_iter()
        .flatten()
        .min();
    a.paper.updated = [a.paper.updated, b.paper.updated]
        .into_iter()
        .flatten()
        .max();
    a.openalex = a.openalex.or(b.openalex);
    if a.references.is_empty() {
        a.references = b.references;
    }
    if a.related.is_empty() {
        a.related = b.related;
    }
    a.pdf = a.pdf.or(b.pdf);
    ids::assign(&mut a);
    a
}

/// Join the sources' ranked lists: one entry per paper, scored by reciprocal rank plus a small
/// title-and-abstract match that orders papers only one source returned.
fn fuse(query: &str, lists: Vec<Vec<Found>>) -> Vec<Found> {
    let mut all: Vec<Found> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for list in lists {
        for (rank, mut found) in list.into_iter().enumerate() {
            found.paper.score = rank::rrf(rank);
            let keys = ids::keys(&found.paper);
            match keys.iter().find_map(|k| by_key.get(k).copied()) {
                Some(i) => {
                    let score = all[i].paper.score + found.paper.score;
                    let old = std::mem::take(&mut all[i]);
                    all[i] = merge(old, found);
                    all[i].paper.score = score;
                    for k in ids::keys(&all[i].paper) {
                        by_key.insert(k, i);
                    }
                }
                None => {
                    for k in keys {
                        by_key.insert(k, all.len());
                    }
                    all.push(found);
                }
            }
        }
    }
    let texts: Vec<String> = all
        .iter()
        .map(|f| {
            format!(
                "{} {} {}",
                f.paper.title, f.paper.title, f.paper.abstract_text
            )
        })
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let lexical = rank::bm25(query, &refs);
    for (r, i) in rank::order(&lexical).into_iter().enumerate() {
        if lexical[i] > 0.0 {
            all[i].paper.score += rank::rrf(r);
        }
    }
    all.sort_by(|a, b| b.paper.score.total_cmp(&a.paper.score));
    all
}

fn matches_filters(paper: &Paper, q: &PaperQuery) -> bool {
    let has = |list: &[String], want: &String| {
        let want = want.to_lowercase();
        list.iter().any(|x| x.to_lowercase().contains(&want))
    };
    let in_category = |want: &String| {
        paper
            .categories
            .iter()
            .any(|c| c.eq_ignore_ascii_case(want.trim()))
    };
    let dates: Vec<&String> = paper.created.iter().chain(&paper.updated).collect();
    let bounded = q.from.is_some() || q.to.is_some();
    let in_range = !bounded
        || dates.iter().any(|d| {
            q.from.as_ref().is_none_or(|f| *d >= f) && q.to.as_ref().is_none_or(|t| *d <= t)
        });
    in_range
        && q.authors.iter().all(|a| has(&paper.authors, a))
        && q.categories.iter().all(in_category)
}

/// A page of results parsed from JSON, skipping items without a title.
fn parse_list(items: &[Value], parse: impl Fn(&Value) -> Option<Found>) -> Vec<Found> {
    items.iter().filter_map(parse).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper(title: &str, ids: &[(&str, &str)]) -> Found {
        let mut f = Found::default();
        f.paper.title = title.into();
        for (ns, v) in ids {
            f.paper
                .ids
                .entry((*ns).into())
                .or_default()
                .push((*v).into());
        }
        ids::assign(&mut f);
        f
    }

    #[test]
    fn the_same_paper_from_several_sources_is_one_result() {
        let a = vec![
            paper("Other", &[("doi", "10.1/z")]),
            paper("X", &[("doi", "10.48550/arXiv.2105.05233")]),
        ];
        let b = vec![paper("X", &[("arxiv", "2105.05233")])];
        let out = fuse("x", vec![a, b]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].paper.title, "X", "two votes beat one");
        assert_eq!(out[0].paper.primary_id, "arxiv:2105.05233");
    }

    #[test]
    fn filters_must_all_match() {
        let mut f = paper("X", &[("doi", "10.1/z")]);
        f.paper.authors = vec!["Prafulla Dhariwal".into(), "Alex Nichol".into()];
        f.paper.categories = vec!["cs.LG".into()];
        f.paper.created = Some("2021-05-11".into());
        f.paper.updated = Some("2021-06-01".into());
        let mut q = PaperQuery {
            query: "x".into(),
            k: 5,
            authors: vec!["nichol".into(), "DHARIWAL".into()],
            categories: vec!["CS.lg".into()],
            from: Some("2021-06-01".into()),
            to: Some("2021-06-01".into()),
            sort: PaperSort::Relevance,
        };
        assert!(matches_filters(&f.paper, &q));
        q.authors.push("nobody".into());
        assert!(!matches_filters(&f.paper, &q));
        q.authors.clear();
        q.from = Some("2021-06-02".into());
        q.to = None;
        assert!(!matches_filters(&f.paper, &q));
    }

    #[test]
    fn passages_are_ranked_and_limited() {
        let text = "Intro text.\n\n# Data\n\nWe train on ImageNet.\n\n# Results\n\nFID of 2.97.";
        let p = passages(text, "what FID", 1);
        assert_eq!(p.len(), 1);
        assert!(p[0].text.contains("2.97"));
        assert!(passages(text, "unrelated zebra", 3).is_empty());
    }
}
