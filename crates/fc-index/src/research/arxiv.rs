//! The arXiv Atom API.

use fc_core::PrincipalId;
use fc_core::index::PaperQuery;
use fc_net::UpstreamError;

use super::ids::{self, PaperRef};
use super::{Found, Research};
use crate::rank::tokens;
use crate::upstream::day;
use crate::xml::{self, Node};

impl Research {
    pub(super) async fn arxiv_search(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        let client = self.arxiv.as_ref()?;
        let mut words: Vec<String> = tokens(&q.query);
        words.dedup();
        words.truncate(12);
        if words.is_empty() {
            return None;
        }
        let all: Vec<String> = words.iter().map(|w| format!("all:{w}")).collect();
        let mut query = format!("({})", all.join(" OR "));
        for c in &q.categories {
            let c: String = c
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                .collect();
            query.push_str(&format!(" AND cat:{c}"));
        }
        for a in &q.authors {
            for w in tokens(a) {
                query.push_str(&format!(" AND au:{w}"));
            }
        }
        if q.from.is_some() || q.to.is_some() {
            let compact = |d: &Option<String>, or: &str| {
                d.as_deref().map_or(or.to_string(), |d| d.replace('-', ""))
            };
            query.push_str(&format!(
                " AND submittedDate:[{}0000 TO {}2359]",
                compact(&q.from, "19900101"),
                compact(&q.to, "29991231")
            ));
        }
        let url = client.url(&["api", "query"]).map(|mut u| {
            u.query_pairs_mut()
                .append_pair("search_query", &query)
                .append_pair("sortBy", "relevance")
                .append_pair("max_results", &want.clamp(1, 200).to_string());
            u
        });
        Some(self.arxiv_feed(p, url).await)
    }

    pub(super) async fn arxiv_get(
        &self,
        p: &PrincipalId,
        id: &PaperRef,
    ) -> Option<Result<Option<Found>, UpstreamError>> {
        let client = self.arxiv.as_ref()?;
        let PaperRef::Arxiv(id) = id else { return None };
        let url = client.url(&["api", "query"]).map(|mut u| {
            u.query_pairs_mut()
                .append_pair("id_list", id)
                .append_pair("max_results", "1");
            u
        });
        Some(
            self.arxiv_feed(p, url)
                .await
                .map(|list| list.into_iter().next()),
        )
    }

    async fn arxiv_feed(
        &self,
        p: &PrincipalId,
        url: Result<url::Url, UpstreamError>,
    ) -> Result<Vec<Found>, UpstreamError> {
        let Some(client) = &self.arxiv else {
            return Ok(Vec::new());
        };
        let body = client.get(p, url?).await?;
        let feed = xml::parse(body.text()?)?;
        Ok(feed.elements("entry").filter_map(parse).collect())
    }
}

fn parse(entry: &Node) -> Option<Found> {
    let mut f = Found::default();
    let id = entry.first("id")?.text();
    // An error is delivered as an entry whose ID is an error page.
    ids::add(&mut f.paper, "arxiv", id.rsplit_once("/abs/")?.1);
    f.paper.title = entry.first("title")?.text();
    f.paper.abstract_text = entry.first("summary").map(Node::text).unwrap_or_default();
    f.paper.authors = entry
        .elements("author")
        .filter_map(|a| Some(a.first("name")?.text()))
        .collect();
    f.paper.categories = entry
        .elements("category")
        .filter_map(|c| c.attr("term").map(str::to_string))
        .collect();
    f.paper.created = entry.first("published").and_then(|n| day(&n.text()));
    f.paper.updated = entry.first("updated").and_then(|n| day(&n.text()));
    if let Some(doi) = entry.first("doi") {
        ids::add(&mut f.paper, "doi", &doi.text());
    }
    ids::assign(&mut f);
    Some(f)
}
