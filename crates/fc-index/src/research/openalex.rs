//! OpenAlex works.

use std::collections::BTreeMap;

use fc_core::PrincipalId;
use fc_core::index::PaperQuery;
use fc_net::UpstreamError;
use serde_json::Value;
use url::Url;

use super::ids::{self, PaperRef};
use super::{Found, Research, parse_list};
use crate::upstream::{day, list, text};

const FIELDS: &str = "id,doi,ids,title,publication_date,authorships,abstract_inverted_index,\
                      primary_topic,topics,best_oa_location,referenced_works,related_works,\
                      updated_date,cited_by_count";

impl Research {
    fn openalex_url(&self, segments: &[&str]) -> Option<Result<Url, UpstreamError>> {
        let client = self.openalex.as_ref()?;
        Some(client.url(segments).map(|mut url| {
            if !self.openalex_key.is_empty() {
                url.query_pairs_mut()
                    .append_pair("api_key", &self.openalex_key);
            }
            url
        }))
    }

    pub(super) async fn openalex_search(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        let mut filters = Vec::new();
        if let Some(from) = &q.from {
            filters.push(format!("from_publication_date:{from}"));
        }
        if let Some(to) = &q.to {
            filters.push(format!("to_publication_date:{to}"));
        }
        let client = self.openalex.as_ref()?;
        let url = match self.openalex_url(&["works"])? {
            Ok(u) => u,
            Err(e) => return Some(Err(e)),
        };
        let mut out = Vec::new();
        let per_page = want.clamp(1, 200);
        for page in 1..=want.div_ceil(per_page) {
            let mut url = url.clone();
            {
                let mut qp = url.query_pairs_mut();
                qp.append_pair("search", &search_text(&q.query))
                    .append_pair("per-page", &per_page.to_string())
                    .append_pair("page", &page.to_string())
                    .append_pair("select", FIELDS);
                if !filters.is_empty() {
                    qp.append_pair("filter", &filters.join(","));
                }
            }
            match client.get(p, url).await.and_then(|r| r.json()) {
                Ok(body) => {
                    let items = list(&body, "results");
                    out.extend(parse_list(items, parse));
                    if items.len() < per_page {
                        break;
                    }
                }
                // Later pages are optional: the first ones already answer the query.
                Err(e) if out.is_empty() => return Some(Err(e)),
                Err(_) => break,
            }
        }
        Some(Ok(out))
    }

    pub(super) async fn openalex_get(
        &self,
        p: &PrincipalId,
        id: &PaperRef,
    ) -> Option<Result<Option<Found>, UpstreamError>> {
        let key = match id {
            PaperRef::OpenAlex(n) => format!("W{n}"),
            PaperRef::Arxiv(a) => format!("doi:10.48550/arxiv.{}", a.to_lowercase()),
            PaperRef::Pmid(n) => format!("pmid:{n}"),
            PaperRef::Pmcid(n) => format!("pmcid:{n}"),
            PaperRef::Doi(d) => format!("doi:{d}"),
        };
        let client = self.openalex.as_ref()?;
        let url = match self.openalex_url(&["works", &key])? {
            Ok(mut u) => {
                u.query_pairs_mut().append_pair("select", FIELDS);
                u
            }
            Err(e) => return Some(Err(e)),
        };
        Some(
            client
                .get(p, url)
                .await
                .and_then(|r| r.json())
                .map(|v| parse(&v)),
        )
    }

    /// Works matching one filter, such as `cites:W1`, most cited first.
    pub(super) async fn openalex_filter(
        &self,
        p: &PrincipalId,
        filter: &str,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        let client = self.openalex.as_ref()?;
        let mut url = match self.openalex_url(&["works"])? {
            Ok(u) => u,
            Err(e) => return Some(Err(e)),
        };
        url.query_pairs_mut()
            .append_pair("filter", filter)
            .append_pair("per-page", &want.clamp(1, 200).to_string())
            .append_pair("sort", "cited_by_count:desc")
            .append_pair("select", FIELDS);
        Some(
            client
                .get(p, url)
                .await
                .and_then(|r| r.json())
                .map(|body| parse_list(list(&body, "results"), parse)),
        )
    }
}

/// OpenAlex treats some characters as search syntax.
fn search_text(q: &str) -> String {
    q.chars()
        .map(|c| {
            if matches!(c, '"' | '|' | '!' | '~' | '*' | '?' | '\\') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

pub(super) fn work_number(url: &str) -> Option<String> {
    let n = url.rsplit('/').next()?.strip_prefix('W')?;
    ids::all_digits(n).then(|| n.to_string())
}

fn parse(v: &Value) -> Option<Found> {
    let mut f = Found {
        openalex: text(v, "id").and_then(|s| work_number(&s)),
        ..Found::default()
    };
    f.paper.title = crate::upstream::strip_html(&text(v, "title")?);
    if let Some(doi) = text(v, "doi") {
        ids::add(&mut f.paper, "doi", &doi);
    }
    if let Some(map) = v.get("ids") {
        if let Some(s) = text(map, "pmid") {
            ids::add(
                &mut f.paper,
                "pmid",
                s.rsplit('/').next().unwrap_or_default(),
            );
        }
        if let Some(s) = text(map, "pmcid") {
            let n = s.rsplit('/').next().unwrap_or_default().to_string();
            let n = if ids::all_digits(&n) {
                format!("PMC{n}")
            } else {
                n
            };
            ids::add(&mut f.paper, "pmcid", &n);
        }
        if let Some(s) = text(map, "arxiv") {
            ids::add(&mut f.paper, "arxiv", &s);
        }
    }
    f.paper.abstract_text = v
        .get("abstract_inverted_index")
        .map(abstract_text)
        .unwrap_or_default();
    f.paper.authors = list(v, "authorships")
        .iter()
        .filter_map(|a| text(a.get("author")?, "display_name"))
        .collect();
    let topics = v
        .get("primary_topic")
        .into_iter()
        .chain(list(v, "topics"))
        .flat_map(|t| {
            [
                text(t, "display_name"),
                t.get("field").and_then(|f| text(f, "display_name")),
            ]
        })
        .flatten();
    for t in topics {
        if !f.paper.categories.contains(&t) {
            f.paper.categories.push(t);
        }
    }
    f.paper.created = text(v, "publication_date").and_then(|d| day(&d));
    f.references = numbers(v, "referenced_works");
    f.related = numbers(v, "related_works");
    f.pdf = v.get("best_oa_location").and_then(|l| text(l, "pdf_url"));
    ids::assign(&mut f);
    Some(f)
}

fn numbers(v: &Value, key: &str) -> Vec<String> {
    list(v, key)
        .iter()
        .filter_map(|s| work_number(s.as_str()?))
        .collect()
}

/// OpenAlex stores abstracts as word → positions.
fn abstract_text(index: &Value) -> String {
    const MAX_WORDS: u64 = 20_000;
    let mut words: BTreeMap<u64, &str> = BTreeMap::new();
    for (word, positions) in index.as_object().into_iter().flatten() {
        for at in positions.as_array().into_iter().flatten() {
            if let Some(at) = at.as_u64().filter(|n| *n < MAX_WORDS) {
                words.insert(at, word);
            }
        }
    }
    words.into_values().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inverted_abstracts_are_rebuilt_in_order() {
        let v = json!({"show": [1], "We": [0, 3], "that": [2], "x": ["bad"], "far": [99999999]});
        assert_eq!(abstract_text(&v), "We show that We");
    }

    #[test]
    fn a_work_without_a_title_is_skipped() {
        assert!(parse(&json!({"id": "https://openalex.org/W1"})).is_none());
        let f = parse(&json!({"id": "https://openalex.org/W1", "title": "<i>T</i>"})).unwrap();
        assert_eq!(f.paper.paper_id, "1");
        assert_eq!(f.paper.primary_id, "openalex:W1");
        assert_eq!(f.paper.title, "T");
    }
}
