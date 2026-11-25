//! Semantic Scholar search (only with an operator key).

use fc_core::PrincipalId;
use fc_core::index::PaperQuery;
use fc_net::{UpstreamError, UpstreamRequest};
use serde_json::Value;

use super::ids;
use super::{Found, Research, parse_list};
use crate::upstream::{day, list, text};

impl Research {
    pub(super) async fn s2_search(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        let client = self.semantic_scholar.as_ref()?;
        let run = async {
            let mut url = client.url(&["graph", "v1", "paper", "search"])?;
            url.query_pairs_mut()
                .append_pair("query", &q.query)
                .append_pair("limit", &want.clamp(1, 100).to_string())
                .append_pair(
                    "fields",
                    "title,abstract,authors,externalIds,publicationDate,fieldsOfStudy",
                );
            if q.from.is_some() || q.to.is_some() {
                url.query_pairs_mut().append_pair(
                    "publicationDateOrYear",
                    &format!(
                        "{}:{}",
                        q.from.as_deref().unwrap_or_default(),
                        q.to.as_deref().unwrap_or_default()
                    ),
                );
            }
            let request =
                UpstreamRequest::get(url).header("x-api-key", self.semantic_scholar_key.clone());
            let body = client.send(p, request).await?.json()?;
            Ok(parse_list(list(&body, "data"), parse))
        };
        Some(run.await)
    }
}

fn parse(v: &Value) -> Option<Found> {
    let mut f = Found::default();
    f.paper.title = text(v, "title")?;
    f.paper.abstract_text = text(v, "abstract").unwrap_or_default();
    let ext = v.get("externalIds")?;
    for (ns, key) in [("arxiv", "ArXiv"), ("pmid", "PubMed"), ("doi", "DOI")] {
        if let Some(id) = text(ext, key) {
            ids::add(&mut f.paper, ns, &id);
        }
    }
    if let Some(id) = text(ext, "PubMedCentral") {
        ids::add(&mut f.paper, "pmcid", &format!("PMC{id}"));
    }
    f.paper.authors = list(v, "authors")
        .iter()
        .filter_map(|a| text(a, "name"))
        .collect();
    f.paper.categories = list(v, "fieldsOfStudy")
        .iter()
        .filter_map(|c| c.as_str().map(str::to_string))
        .collect();
    f.paper.created = text(v, "publicationDate").and_then(|d| day(&d));
    ids::assign(&mut f);
    (!f.paper.primary_id.is_empty()).then_some(f)
}
