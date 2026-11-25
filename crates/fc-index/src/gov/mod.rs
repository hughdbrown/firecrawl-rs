//! Government search: eCFR, the Federal Register, CourtListener, GovInfo and Congress.gov (with
//! a key) and the local index.

mod citations;
mod congress;
mod courts;

use std::sync::Arc;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::config_indexes::LocalSourceKind;
use fc_core::index::{GovQuery, GovResult, Sourced};
use fc_core::{Clock, FcResult, PrincipalId};
use fc_net::{Method, PoliteClient, UpstreamError, UpstreamRequest};
use serde_json::{Value, json};
use url::Url;

pub use citations::{Citation, find_citations};
pub use courts::{COURT_TYPES, court_type, courts_where};

use crate::local::{LocalIndex, LocalQuery};
use crate::rank;
use crate::upstream::{Gather, client, list, strip_html, text};
use crate::xml::{self, Node};

#[derive(Debug)]
pub struct Gov {
    ecfr: Option<PoliteClient>,
    federal_register: Option<PoliteClient>,
    courtlistener: Option<PoliteClient>,
    govinfo: Option<PoliteClient>,
    congress: Option<PoliteClient>,
    clock: Arc<dyn Clock>,
    courtlistener_token: String,
    api_data_gov_key: String,
    local: Option<LocalIndex>,
}

/// A source's results. `exact_cites` says the source matched the requested citation phrases
/// against full text, so a result may be labelled with them.
struct Batch {
    results: Vec<GovResult>,
    exact_cites: bool,
}

type Outcome = Option<Result<Batch, UpstreamError>>;

impl Gov {
    pub(crate) fn new(config: &Config, local: Option<LocalIndex>, clock: Arc<dyn Clock>) -> Self {
        let b = &config.indexes.base_urls;
        let ms = Duration::from_millis;
        let keyed = !config.indexes.api_data_gov_key.is_empty();
        Self {
            congress: client(config, &b.congress, ms(250), 2).filter(|_| keyed),
            clock,
            ecfr: client(config, &b.ecfr, ms(500), 2),
            federal_register: client(config, &b.federal_register, ms(250), 2),
            courtlistener: client(config, &b.courtlistener, ms(1000), 1),
            govinfo: if config.indexes.api_data_gov_key.is_empty() {
                None
            } else {
                client(config, &b.govinfo, ms(250), 2)
            },
            courtlistener_token: config.indexes.courtlistener_token.clone(),
            api_data_gov_key: config.indexes.api_data_gov_key.clone(),
            local,
        }
    }

    pub(crate) async fn search(
        &self,
        p: &PrincipalId,
        q: &GovQuery,
    ) -> FcResult<Sourced<Vec<GovResult>>> {
        let cites: Vec<Citation> = q
            .cites
            .iter()
            .map(|c| Citation::parse(c))
            .collect::<FcResult<_>>()?;
        let federal = q.jurisdiction.as_deref().is_none_or(|j| j == "us");
        // Regulations and bills come from no court.
        let regulations = federal && q.court.is_none() && q.court_type.is_none();
        let on = |host: &str| q.domain.as_deref().is_none_or(|d| under(host, d));
        let (ecfr, fr, cl, gi, bills) = tokio::join!(
            async {
                if regulations && on("www.ecfr.gov") {
                    self.ecfr(p, q, &cites).await
                } else {
                    None
                }
            },
            async {
                if regulations && on("www.federalregister.gov") {
                    self.federal_register(p, q, &cites).await
                } else {
                    None
                }
            },
            async {
                if on("www.courtlistener.com") {
                    self.courtlistener(p, q, &cites).await
                } else {
                    None
                }
            },
            async {
                if federal && on("www.govinfo.gov") {
                    self.govinfo(p, q, &cites).await
                } else {
                    None
                }
            },
            async {
                if regulations && on("www.congress.gov") {
                    self.bills(p, q).await
                } else {
                    None
                }
            },
        );
        let mut gather = Gather::default();
        let mut lists: Vec<Vec<GovResult>> = Vec::new();
        for (name, outcome) in [
            ("ecfr", ecfr),
            ("federal_register", fr),
            ("courtlistener", cl),
            ("govinfo", gi),
            ("congress", bills),
        ] {
            if let Some(result) = outcome
                && let Some(batch) = gather.take(name, result)
            {
                lists.push(label(batch, &cites));
            }
        }
        if let Some(local) = &self.local {
            lists.push(label(local_batch(local, p, q), &cites));
        }
        let results = fuse(q, lists);
        gather.finish(results)
    }

    async fn ecfr(&self, p: &PrincipalId, q: &GovQuery, cites: &[Citation]) -> Outcome {
        let client = self.ecfr.as_ref()?;
        let run = async {
            let mut url = client.url(&["api", "search", "v1", "results"])?;
            url.query_pairs_mut()
                .append_pair("query", &plain_query(q, cites))
                .append_pair("per_page", &q.k.clamp(1, 100).to_string())
                .append_pair("date", "current")
                .append_pair("order", "relevance");
            let body = client.get(p, url).await?.json()?;
            Ok(Batch {
                results: list(&body, "results")
                    .iter()
                    .filter_map(ecfr_result)
                    .collect(),
                exact_cites: false,
            })
        };
        Some(run.await)
    }

    async fn federal_register(&self, p: &PrincipalId, q: &GovQuery, cites: &[Citation]) -> Outcome {
        let client = self.federal_register.as_ref()?;
        let run = async {
            let mut url = client.url(&["api", "v1", "documents.json"])?;
            url.query_pairs_mut()
                .append_pair("conditions[term]", &plain_query(q, cites))
                .append_pair("per_page", &q.k.clamp(1, 100).to_string())
                .append_pair("order", "relevance");
            let body = client.get(p, url).await?.json()?;
            let results = list(&body, "results")
                .iter()
                .filter_map(|v| {
                    let title = strip_html(&text(v, "title")?);
                    let kind = text(v, "type").unwrap_or_default();
                    let number = text(v, "document_number").unwrap_or_default();
                    let cited_as = text(v, "citation").map(|c| ids_in(&c)).unwrap_or_default();
                    Some(GovResult {
                        url: text(v, "html_url")?,
                        title: if kind.is_empty() || number.is_empty() {
                            title
                        } else {
                            format!("{title} ({kind} {number})")
                        },
                        description: strip_html(
                            &text(v, "excerpts")
                                .or_else(|| text(v, "abstract"))
                                .unwrap_or_default(),
                        ),
                        jurisdiction: Some("us".into()),
                        cited_as,
                        lang: Some("en".into()),
                        ..GovResult::default()
                    })
                })
                .collect();
            Ok(Batch {
                results,
                exact_cites: false,
            })
        };
        Some(run.await)
    }

    /// The v4 API with a token; the public Atom feed (20 results) without one.
    async fn courtlistener(&self, p: &PrincipalId, q: &GovQuery, cites: &[Citation]) -> Outcome {
        let client = self.courtlistener.as_ref()?;
        let courts: Vec<&'static str> =
            courts::courts_where(q.jurisdiction.as_deref(), q.court_type);
        let filtered = q.jurisdiction.is_some() || q.court_type.is_some();
        let court_param = match &q.court {
            Some(c) => {
                // A known court outside the requested jurisdiction or type matches nothing.
                if filtered && courts::known(c) && !courts.contains(&c.as_str()) {
                    return Some(Ok(Batch {
                        results: Vec::new(),
                        exact_cites: true,
                    }));
                }
                c.clone()
            }
            None if filtered => {
                if courts.is_empty() {
                    return Some(Ok(Batch {
                        results: Vec::new(),
                        exact_cites: true,
                    }));
                }
                courts.join(" ")
            }
            None => String::new(),
        };
        let mut query = words(&q.query);
        if !cites.is_empty() {
            let phrases: Vec<String> = cites.iter().map(|c| format!("\"{}\"", c.printed)).collect();
            query = format!("{query} AND ({})", phrases.join(" OR "));
        }
        let run = async {
            let with_token = !self.courtlistener_token.is_empty();
            let segments: &[&str] = if with_token {
                &["api", "rest", "v4", "search"]
            } else {
                &["feed", "search"]
            };
            let mut url = client.url(segments)?;
            // Both paths end in a slash.
            let path = format!("{}/", url.path());
            url.set_path(&path);
            {
                let mut qp = url.query_pairs_mut();
                qp.append_pair("q", &query)
                    .append_pair("type", "o")
                    .append_pair("order_by", "score desc");
                if !court_param.is_empty() {
                    qp.append_pair("court", &court_param);
                }
            }
            let results = if with_token {
                let request = UpstreamRequest::get(url).header(
                    "authorization",
                    format!("Token {}", self.courtlistener_token),
                );
                let body = client.send(p, request).await?.json()?;
                list(&body, "results").iter().filter_map(opinion).collect()
            } else {
                let body = client.get(p, url).await?;
                let feed = xml::parse(body.text()?)?;
                feed.elements("entry")
                    .filter_map(|e| feed_entry(e, q.court.as_deref()))
                    .collect()
            };
            Ok(Batch {
                results,
                exact_cites: true,
            })
        };
        Some(run.await)
    }

    async fn govinfo(&self, p: &PrincipalId, q: &GovQuery, cites: &[Citation]) -> Outcome {
        let client = self.govinfo.as_ref()?;
        // Court opinions come from CourtListener, which can filter them by court.
        if q.court.is_some() || q.court_type.is_some() {
            return None;
        }
        let run = async {
            let mut url = client.url(&["search"])?;
            url.query_pairs_mut()
                .append_pair("api_key", &self.api_data_gov_key);
            let query = format!(
                "{} collection:(USCODE OR PLAW OR BILLS OR STATUTE OR CRPT OR CFR)",
                plain_query(q, cites)
            );
            let body = json!({
                "query": query,
                "pageSize": q.k.clamp(1, 100).to_string(),
                "offsetMark": "*",
                "sorts": [{"field": "relevancy", "sortOrder": "DESC"}],
            });
            let request = UpstreamRequest {
                method: Method::POST,
                url,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Some(body.to_string().into_bytes().into()),
            };
            let body = client.send(p, request).await?.json()?;
            Ok(Batch {
                results: list(&body, "results")
                    .iter()
                    .filter_map(govinfo_result)
                    .collect(),
                exact_cites: false,
            })
        };
        Some(run.await)
    }
}

/// The query with citations as phrases, for sources that match words.
fn plain_query(q: &GovQuery, cites: &[Citation]) -> String {
    let mut out = words(&q.query);
    for c in cites.iter().take(1) {
        out.push_str(&format!(" \"{}\"", c.printed));
    }
    out
}

/// The query without characters that are search syntax upstream.
fn words(q: &str) -> String {
    let clean: String = q
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '.' | '\'' | '§' | '$' | '%' | ',') {
                c
            } else {
                ' '
            }
        })
        .collect();
    clean
        .split_whitespace()
        .map(|w| match w {
            "AND" | "OR" | "NOT" | "NEAR" => w.to_lowercase(),
            _ => w.trim_start_matches('-').to_string(),
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `host` is `domain` or below it.
fn under(host: &str, domain: &str) -> bool {
    let (host, domain) = (host.to_lowercase(), domain.to_lowercase());
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn ids_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for c in find_citations(text) {
        if !out.contains(&c.id) {
            out.push(c.id);
        }
    }
    out
}

/// Add citation labels, and apply the `cites` filter.
fn label(batch: Batch, wanted: &[Citation]) -> Vec<GovResult> {
    batch
        .results
        .into_iter()
        .filter_map(|mut r| {
            for id in ids_in(&format!("{} {}", r.title, r.description)) {
                if !r.cited_as.contains(&id) && !r.cites.contains(&id) {
                    r.cites.push(id);
                }
            }
            if wanted.is_empty() {
                return Some(r);
            }
            if wanted.iter().any(|w| r.cites.contains(&w.id)) {
                return Some(r);
            }
            match wanted {
                // The source matched the one phrase we sent.
                [only] if batch.exact_cites => {
                    r.cites.push(only.id.clone());
                    Some(r)
                }
                // It matched one of several; which one is not known.
                _ if batch.exact_cites => Some(r),
                _ => None,
            }
        })
        .collect()
}

fn fuse(q: &GovQuery, lists: Vec<Vec<GovResult>>) -> Vec<GovResult> {
    let mut all: Vec<(f64, GovResult)> = Vec::new();
    for list in lists {
        for (i, r) in list.into_iter().enumerate() {
            let host = Url::parse(&r.url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string));
            let Some(host) = host else { continue };
            if q.domain.as_deref().is_some_and(|d| !under(&host, d)) {
                continue;
            }
            match all.iter_mut().find(|(_, x)| x.url == r.url) {
                Some((s, _)) => *s += rank::rrf(i),
                None => all.push((rank::rrf(i), r)),
            }
        }
    }
    let texts: Vec<String> = all
        .iter()
        .map(|(_, r)| format!("{} {} {}", r.title, r.title, r.description))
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
    all.into_iter().map(|(_, r)| r).collect()
}

fn local_batch(local: &LocalIndex, p: &PrincipalId, q: &GovQuery) -> Batch {
    if q.court.is_some() || q.court_type.is_some() {
        return Batch {
            results: Vec::new(),
            exact_cites: false,
        };
    }
    let hits = local.search(
        p,
        &LocalQuery {
            text: &q.query,
            kind: LocalSourceKind::Gov,
            sources: None,
            // Subdomains of a requested domain are kept by the later filter.
            host: None,
            jurisdiction: q.jurisdiction.as_deref(),
            skills_only: false,
            limit: if q.domain.is_some() { 100 } else { q.k },
        },
    );
    let results = hits
        .into_iter()
        .map(|h| {
            let chunks = rank::chunk_markdown(&h.body);
            let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
            let best = rank::order(&rank::bm25(&q.query, &texts)).first().copied();
            let snippet = best.map(|i| texts[i]).unwrap_or_default();
            GovResult {
                title: h.title.unwrap_or_else(|| h.url.clone()),
                description: rank::prefix(snippet, 500).to_string(),
                url: h.url,
                jurisdiction: h.jurisdiction,
                cites: ids_in(&h.body).into_iter().take(64).collect(),
                updated_at: Some(h.crawled_ms),
                ..GovResult::default()
            }
        })
        .collect();
    Batch {
        results,
        exact_cites: false,
    }
}

fn ecfr_result(v: &Value) -> Option<GovResult> {
    if v.get("removed").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let h = v.get("hierarchy")?;
    let title = text(h, "title")?;
    let part = text(h, "part")?;
    let names = v.get("headings").cloned().unwrap_or_default();
    let mut path = format!("https://www.ecfr.gov/current/title-{title}");
    for (key, label) in [
        ("subtitle", "subtitle"),
        ("chapter", "chapter"),
        ("subchapter", "subchapter"),
        ("part", "part"),
        ("subpart", "subpart"),
        ("section", "section"),
    ] {
        if let Some(x) = text(h, key) {
            path.push_str(&format!("/{label}-{x}"));
        }
    }
    let url = Url::parse(&path).ok()?.to_string();
    let section = text(h, "section");
    let name = text(&names, "section")
        .or_else(|| text(&names, "appendix"))
        .or_else(|| text(&names, "part"))
        .unwrap_or_default();
    let mut cited_as = vec![format!("us:cfr:{title}:{part}")];
    if let Some(s) = &section {
        cited_as.insert(0, format!("us:cfr:{title}:{s}"));
    }
    Some(GovResult {
        url,
        title: format!(
            "{title} CFR {} -- {}",
            section.unwrap_or_else(|| format!("Part {part}")),
            strip_html(&name)
        ),
        description: strip_html(&text(v, "full_text_excerpt").unwrap_or_default()),
        jurisdiction: Some("us".into()),
        cited_as,
        lang: Some("en".into()),
        ..GovResult::default()
    })
}

/// Result links point at the public site, whatever mirror answered.
fn opinion(v: &Value) -> Option<GovResult> {
    let path = text(v, "absolute_url")?;
    let court = text(v, "court_id");
    let snippet = list(v, "opinions")
        .iter()
        .find_map(|o| text(o, "snippet"))
        .unwrap_or_default();
    let cited_as = list(v, "citation")
        .iter()
        .filter_map(Value::as_str)
        .flat_map(ids_in)
        .collect();
    Some(court_result(
        format!("https://www.courtlistener.com{path}"),
        strip_html(&text(v, "caseName")?),
        strip_html(&snippet),
        court,
        cited_as,
    ))
}

fn feed_entry(e: &Node, court: Option<&str>) -> Option<GovResult> {
    let link = e.elements("link").find_map(|l| l.attr("href"))?;
    let path = Url::parse(link).ok()?.path().to_string();
    let summary = strip_html(&e.first("summary").map(Node::text).unwrap_or_default());
    let summary = summary
        .trim_end_matches("Original document")
        .trim()
        .to_string();
    let court = court
        .map(str::to_string)
        .or_else(|| courts::by_name(&e.first("author")?.first("name")?.text()).map(Into::into));
    Some(court_result(
        format!("https://www.courtlistener.com{path}"),
        e.first("title")?.text(),
        summary,
        court,
        Vec::new(),
    ))
}

fn court_result(
    url: String,
    title: String,
    description: String,
    court: Option<String>,
    cited_as: Vec<String>,
) -> GovResult {
    let known = court.as_deref().and_then(courts::find);
    GovResult {
        url,
        title,
        description,
        jurisdiction: known.map(|c| c.jurisdiction.to_string()),
        court_type: known.map(|c| c.kind),
        court,
        cited_as,
        lang: Some("en".into()),
        ..GovResult::default()
    }
}

fn govinfo_result(v: &Value) -> Option<GovResult> {
    let package = text(v, "packageId")?;
    let mut url = format!("https://www.govinfo.gov/app/details/{package}");
    if let Some(g) = text(v, "granuleId") {
        url.push_str(&format!("/{g}"));
    }
    let title = strip_html(&text(v, "title")?);
    let date = text(v, "dateIssued").unwrap_or_default();
    let author: Vec<&str> = list(v, "governmentAuthor")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let description = [
        text(v, "collectionCode").unwrap_or_default(),
        date,
        author.join(", "),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    Some(GovResult {
        url: Url::parse(&url).ok()?.to_string(),
        cited_as: ids_in(&title),
        title,
        description,
        jurisdiction: Some("us".into()),
        lang: Some("en".into()),
        ..GovResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_text_is_never_search_syntax() {
        assert_eq!(
            words("title:(x) AND \"y\" -z OR 42 U.S.C. § 1983"),
            "title x and y z or 42 U.S.C. § 1983"
        );
    }

    #[test]
    fn domains_match_on_label_boundaries() {
        assert!(under("www.ecfr.gov", "ecfr.gov"));
        assert!(under("ecfr.gov", "ECFR.gov"));
        assert!(!under("notecfr.gov", "ecfr.gov"));
    }

    #[test]
    fn the_cites_filter_keeps_only_results_that_cite() {
        let r = |d: &str| GovResult {
            url: "https://x.gov/".into(),
            title: "t".into(),
            description: d.into(),
            ..GovResult::default()
        };
        let want = vec![Citation::parse("42 U.S.C. § 1983").unwrap()];
        let kept = label(
            Batch {
                results: vec![r("under 42 USC 1983 a claim"), r("nothing")],
                exact_cites: false,
            },
            &want,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].cites, ["us:usc:42:1983"]);
        let kept = label(
            Batch {
                results: vec![r("nothing")],
                exact_cites: true,
            },
            &want,
        );
        assert_eq!(kept[0].cites, ["us:usc:42:1983"]);
    }
}
