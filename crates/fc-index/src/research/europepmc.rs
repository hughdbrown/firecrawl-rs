//! Europe PMC.

use fc_core::PrincipalId;
use fc_core::index::PaperQuery;
use fc_net::UpstreamError;
use serde_json::Value;

use super::ids::{self, PaperRef};
use super::{Found, Research, parse_list};
use crate::rank::tokens;
use crate::upstream::{day, list, strip_html, text};

impl Research {
    pub(super) async fn europepmc_search(
        &self,
        p: &PrincipalId,
        q: &PaperQuery,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        self.europepmc.as_ref()?;
        let words = tokens(&q.query);
        if words.is_empty() {
            return None;
        }
        // Words only, so caller text can't become query syntax.
        let mut query = words.join(" ");
        for a in &q.authors {
            query.push_str(&format!(" AND AUTH:\"{}\"", tokens(a).join(" ")));
        }
        if q.from.is_some() || q.to.is_some() {
            query.push_str(&format!(
                " AND FIRST_PDATE:[{} TO {}]",
                q.from.as_deref().unwrap_or("1800-01-01"),
                q.to.as_deref().unwrap_or("2999-12-31")
            ));
        }
        Some(self.europepmc_query(p, &query, want).await)
    }

    async fn europepmc_query(
        &self,
        p: &PrincipalId,
        query: &str,
        want: usize,
    ) -> Result<Vec<Found>, UpstreamError> {
        let Some(client) = &self.europepmc else {
            return Ok(Vec::new());
        };
        let mut url = client.url(&["search"])?;
        url.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("format", "json")
            .append_pair("resultType", "core")
            .append_pair("pageSize", &want.clamp(1, 200).to_string());
        let body = client.get(p, url).await?.json()?;
        let items = body
            .get("resultList")
            .map_or(&[][..], |l| list(l, "result"));
        Ok(parse_list(items, parse))
    }

    pub(super) async fn europepmc_get(
        &self,
        p: &PrincipalId,
        id: &PaperRef,
    ) -> Option<Result<Option<Found>, UpstreamError>> {
        self.europepmc.as_ref()?;
        let query = match id {
            PaperRef::Pmid(n) => format!("EXT_ID:{n} AND SRC:MED"),
            PaperRef::Pmcid(n) => format!("PMCID:{n}"),
            PaperRef::Doi(d) => format!("DOI:\"{}\"", d.replace(['"', '\\'], "")),
            PaperRef::Arxiv(_) | PaperRef::OpenAlex(_) => return None,
        };
        Some(
            self.europepmc_query(p, &query, 1)
                .await
                .map(|list| list.into_iter().next()),
        )
    }

    /// Papers that cite (`citations`) or are cited by (`references`) a PubMed paper. Titles
    /// and authors only.
    pub(super) async fn europepmc_links(
        &self,
        p: &PrincipalId,
        pmid: &str,
        what: &'static str,
        want: usize,
    ) -> Option<Result<Vec<Found>, UpstreamError>> {
        let client = self.europepmc.as_ref()?;
        let run = async {
            let mut url = client.url(&["MED", pmid, what])?;
            url.query_pairs_mut()
                .append_pair("format", "json")
                .append_pair("pageSize", &want.clamp(1, 1000).to_string());
            let body = client.get(p, url).await?.json()?;
            let (outer, inner) = if what == "citations" {
                ("citationList", "citation")
            } else {
                ("referenceList", "reference")
            };
            let items = body.get(outer).map_or(&[][..], |l| list(l, inner));
            Ok(parse_list(items, parse_link))
        };
        Some(run.await)
    }

    /// Full text of an open-access article, as Markdown.
    pub(super) async fn europepmc_full_text(
        &self,
        p: &PrincipalId,
        pmcid: &str,
    ) -> Option<Result<String, UpstreamError>> {
        let client = self.europepmc.as_ref()?;
        let run = async {
            let url = client.url(&[pmcid, "fullTextXML"])?;
            let body = client.get(p, url).await?;
            super::fulltext::jats_to_markdown(body.text()?)
        };
        Some(run.await)
    }
}

fn parse(v: &Value) -> Option<Found> {
    let mut f = Found::default();
    f.paper.title = strip_html(&text(v, "title")?)
        .trim_end_matches('.')
        .to_string();
    for (ns, key) in [("pmid", "pmid"), ("pmcid", "pmcid"), ("doi", "doi")] {
        if let Some(id) = text(v, key) {
            ids::add(&mut f.paper, ns, &id);
        }
    }
    f.paper.abstract_text = strip_html(&text(v, "abstractText").unwrap_or_default());
    f.paper.authors = v
        .get("authorList")
        .map_or(&[][..], |l| list(l, "author"))
        .iter()
        .filter_map(|a| text(a, "fullName"))
        .collect();
    f.paper.categories = v
        .get("meshHeadingList")
        .map_or(&[][..], |l| list(l, "meshHeading"))
        .iter()
        .filter_map(|m| text(m, "descriptorName"))
        .collect();
    f.paper.created = text(v, "firstPublicationDate").and_then(|d| day(&d));
    f.paper.updated = text(v, "dateOfRevision").and_then(|d| day(&d));
    ids::assign(&mut f);
    // A record without any usable ID can't be cited or read.
    (!f.paper.primary_id.is_empty()).then_some(f)
}

fn parse_link(v: &Value) -> Option<Found> {
    let mut f = Found::default();
    f.paper.title = strip_html(&text(v, "title")?)
        .trim_end_matches('.')
        .to_string();
    let id = text(v, "id")?;
    match text(v, "source").as_deref() {
        Some("MED") => ids::add(&mut f.paper, "pmid", &id),
        Some("PMC") => ids::add(&mut f.paper, "pmcid", &id),
        _ => return None,
    }
    f.paper.authors = text(v, "authorString")
        .map(|s| {
            s.trim_end_matches('.')
                .split(", ")
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    ids::assign(&mut f);
    Some(f)
}
