//! Related papers from the OpenAlex citation graph, with Europe PMC as a fallback for PubMed
//! seeds.

use std::collections::{HashMap, HashSet};

use fc_core::index::{Paper, PaperSignals, SimilarMode, SimilarPapers, SimilarQuery, Sourced};
use fc_core::{FcResult, PrincipalId};
use fc_net::UpstreamError;
use futures::future::join_all;

use super::ids::{self, PaperRef};
use super::{Found, Research};
use crate::rank;
use crate::upstream::Gather;

/// Candidates looked up per seed and direction.
const PER_SEED: usize = 100;
const BATCH: usize = 50;

/// A candidate and the links that led to it.
struct Candidate {
    found: Found,
    /// Seeds (by position) connected to it.
    seeds: HashSet<usize>,
    /// Direct links (citation, reference or OpenAlex relation).
    links: usize,
}

impl Research {
    pub(super) async fn similar_papers(
        &self,
        p: &PrincipalId,
        q: &SimilarQuery,
    ) -> FcResult<Sourced<SimilarPapers>> {
        let mut gather = Gather::default();
        let mut seeds: Vec<Found> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for raw in &q.seeds {
            let found = match PaperRef::parse(raw) {
                Some(id) => self.resolve(p, &id, &mut gather).await,
                None => None,
            };
            match found {
                Some(f) => seeds.push(f),
                None => unknown.push(raw.clone()),
            }
        }
        if seeds.is_empty() {
            let note = format!("no indexed paper has the ID {}", unknown.join(", "));
            return gather.finish(empty(note));
        }
        let pool = self.candidates(p, q, &seeds, &mut gather).await;
        if pool.is_empty() {
            let note = match q.mode {
                SimilarMode::Similar => "the seed papers have no related papers in the index",
                SimilarMode::Citers => "no indexed paper cites the seed papers",
                SimilarMode::References => "the seed papers list no indexed references",
            };
            return gather.finish(empty(note.into()));
        }
        let pool_size = pool.len();
        let mut results = score(q, &seeds, pool);
        let truncated = results.len() > q.k;
        results.truncate(q.k);
        for paper in &mut results {
            paper.authors.truncate(20);
        }
        let note = (!unknown.is_empty())
            .then(|| format!("these anchors are not indexed: {}", unknown.join(", ")));
        gather.finish(SimilarPapers {
            results,
            pool_size,
            truncated,
            note,
        })
    }

    async fn candidates(
        &self,
        p: &PrincipalId,
        q: &SimilarQuery,
        seeds: &[Found],
        gather: &mut Gather,
    ) -> Vec<Candidate> {
        let mut pool: Vec<Candidate> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        for s in seeds {
            for k in ids::keys(&s.paper) {
                // A seed is never its own neighbor.
                by_key.insert(k, usize::MAX);
            }
        }
        let mut wanted: Vec<(String, usize)> = Vec::new();
        for (i, seed) in seeds.iter().enumerate() {
            let wants_citers = matches!(q.mode, SimilarMode::Citers | SimilarMode::Similar);
            let mut answered = false;
            if wants_citers
                && let Some(w) = &seed.openalex
                && let Some(list) = self
                    .openalex_filter(p, &format!("cites:W{w}"), PER_SEED)
                    .await
                && let Some(list) = gather.take("openalex citations", list)
            {
                answered = true;
                for f in list {
                    add(&mut pool, &mut by_key, f, i, 1);
                }
            }
            let outgoing: &[&Vec<String>] = match q.mode {
                SimilarMode::References => &[&seed.references],
                SimilarMode::Similar => &[&seed.related, &seed.references],
                SimilarMode::Citers => &[],
            };
            for list in outgoing {
                answered |= !list.is_empty();
                wanted.extend(list.iter().take(PER_SEED).map(|w| (w.clone(), i)));
            }
            if !answered
                && q.mode != SimilarMode::Similar
                && let Some(pmid) = seed.paper.ids.get("pmid").and_then(|v| v.first())
            {
                let what = if q.mode == SimilarMode::Citers {
                    "citations"
                } else {
                    "references"
                };
                if let Some(list) = self.europepmc_links(p, pmid, what, PER_SEED).await
                    && let Some(list) = gather.take("europepmc links", list)
                {
                    for f in list {
                        add(&mut pool, &mut by_key, f, i, 1);
                    }
                }
            }
        }
        // Look the referenced works up in batches, once each.
        let mut numbers: Vec<String> = Vec::new();
        let mut from: HashMap<String, Vec<usize>> = HashMap::new();
        for (w, seed) in wanted {
            let seeds = from.entry(w.clone()).or_insert_with(|| {
                numbers.push(w);
                Vec::new()
            });
            seeds.push(seed);
        }
        let batches = numbers.chunks(BATCH).map(|chunk| {
            let list: Vec<String> = chunk.iter().map(|w| format!("W{w}")).collect();
            let filter = format!("ids.openalex:{}", list.join("|"));
            async move { self.openalex_filter(p, &filter, BATCH).await }
        });
        for result in join_all(batches).await {
            let result: Option<Result<Vec<Found>, UpstreamError>> = result;
            let Some(list) = result.and_then(|r| gather.take("openalex", r)) else {
                continue;
            };
            for f in list {
                let seeds = f
                    .openalex
                    .as_ref()
                    .and_then(|w| from.get(w))
                    .cloned()
                    .unwrap_or_default();
                for seed in seeds {
                    add(&mut pool, &mut by_key, f.clone(), seed, 1);
                }
            }
        }
        pool
    }
}

fn add(
    pool: &mut Vec<Candidate>,
    by_key: &mut HashMap<String, usize>,
    found: Found,
    seed: usize,
    links: usize,
) {
    let keys = ids::keys(&found.paper);
    match keys.iter().find_map(|k| by_key.get(k).copied()) {
        Some(usize::MAX) => {}
        Some(i) => {
            pool[i].seeds.insert(seed);
            pool[i].links += links;
        }
        None => {
            for k in keys {
                by_key.insert(k, pool.len());
            }
            pool.push(Candidate {
                found,
                seeds: HashSet::from([seed]),
                links,
            });
        }
    }
}

/// Structural and intent ranks, fused.
fn score(q: &SimilarQuery, seeds: &[Found], pool: Vec<Candidate>) -> Vec<Paper> {
    let seed_refs: Vec<HashSet<&String>> = seeds
        .iter()
        .map(|s| s.references.iter().collect())
        .collect();
    let mean_out = {
        let n: usize = pool.iter().map(|c| c.found.references.len()).sum();
        n as f64 / pool.len().max(1) as f64
    };
    let structural: Vec<f64> = pool
        .iter()
        .map(|c| {
            // Direct links, plus references shared with each seed (bibliographic coupling).
            let shared: usize = seed_refs
                .iter()
                .map(|s| c.found.references.iter().filter(|r| s.contains(r)).count())
                .sum();
            (c.links + shared) as f64
        })
        .collect();
    let texts: Vec<String> = pool
        .iter()
        .map(|c| format!("{} {}", c.found.paper.title, c.found.paper.abstract_text))
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let raw = rank::bm25(&q.intent, &refs);
    let top = raw.iter().copied().fold(0.0, f64::max);
    let semantic: Vec<f64> = raw
        .iter()
        .map(|s| if top > 0.0 { s / top } else { 0.0 })
        .collect();
    let mut total = vec![0.0; pool.len()];
    for list in [&structural, &semantic] {
        for (r, i) in rank::order(list).into_iter().enumerate() {
            if list[i] > 0.0 {
                total[i] += rank::rrf(r);
            }
        }
    }
    if q.rerank {
        // A second pass on titles alone: the intent in a title outranks one in an abstract.
        let titles: Vec<&str> = pool.iter().map(|c| c.found.paper.title.as_str()).collect();
        let scores = rank::bm25(&q.intent, &titles);
        for (r, i) in rank::order(&scores).into_iter().enumerate() {
            if scores[i] > 0.0 {
                total[i] += rank::rrf(r);
            }
        }
    }
    let mut out: Vec<Paper> = pool
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let out_degree = c.found.references.len() as f64;
            let mut paper = c.found.paper;
            paper.score = total[i];
            paper.signals = Some(PaperSignals {
                structural: structural[i],
                semantic: semantic[i],
                article_rank: 0.85 * c.links as f64 / (out_degree + mean_out).max(1.0),
                seed_overlap: u32::try_from(c.seeds.len()).unwrap_or(u32::MAX),
            });
            paper
        })
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

fn empty(note: String) -> SimilarPapers {
    SimilarPapers {
        results: Vec::new(),
        pool_size: 0,
        truncated: false,
        note: Some(note),
    }
}
