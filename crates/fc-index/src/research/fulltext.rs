//! Full text of a paper: Europe PMC XML, the arXiv PDF, or an open-access PDF.

use std::time::Duration;

use fc_core::{FcResult, PrincipalId};
use fc_docparse::{CancelFlag, DocParser, ParseLimits, ParseOptions, SourceHint};
use fc_net::{FetchRequest, RobotsVerdict, UpstreamError};

use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Found, Research};
use crate::upstream::Gather;
use crate::xml::{self, Child, Node};

const MAX_PDF_BYTES: u64 = 25 * 1024 * 1024;

impl Research {
    /// The first full text any source has. Each failed attempt is noted.
    pub(super) async fn full_text(
        &self,
        p: &PrincipalId,
        found: &Found,
        gather: &mut Gather,
    ) -> Option<String> {
        let id = |ns: &str| found.paper.ids.get(ns).and_then(|v| v.first()).cloned();
        if let Some(pmcid) = id("pmcid")
            && let Some(result) = self.europepmc_full_text(p, &pmcid).await
        {
            match result {
                Ok(t) if !t.trim().is_empty() => return Some(t),
                Ok(_) | Err(UpstreamError::NotFound) => {}
                Err(e) => gather.note("europepmc full text", &e.to_string()),
            }
        }
        if let Some(arxiv) = id("arxiv")
            && let Some(client) = &self.arxiv
        {
            let mut segments = vec!["pdf"];
            segments.extend(arxiv.split('/'));
            let result = match client.url(&segments) {
                Ok(url) => client.get(p, url).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(body) => match self.parse_pdf(body.body.to_vec()).await {
                    Some(t) => return Some(t),
                    None => gather.note("arxiv PDF", "could not be read"),
                },
                Err(UpstreamError::NotFound) => {}
                Err(e) => gather.note("arxiv PDF", &e.to_string()),
            }
        }
        if let Some(url) = found.pdf.as_deref().and_then(|u| Url::parse(u).ok()) {
            match self.open_access_pdf(url).await {
                Ok(Some(t)) => return Some(t),
                Ok(None) => gather.note("open-access PDF", "could not be read"),
                Err(e) => {
                    tracing::debug!(code = e.code.as_str(), "open-access PDF");
                    gather.note("open-access PDF", "could not be fetched");
                }
            }
        }
        None
    }

    /// The URL comes from a third party, so it is fetched like any user-controlled target.
    async fn open_access_pdf(&self, url: Url) -> FcResult<Option<String>> {
        self.fetcher.policy().check_url(&url)?;
        if self.check_robots {
            let rules = self.robots.rules(&url, self.fetcher.user_agent()).await;
            if rules.check(url.as_str()) == RobotsVerdict::Disallowed {
                return Ok(None);
            }
        }
        let mut request = FetchRequest::get(url);
        request.deadline = Duration::from_secs(20);
        request.max_bytes = Some(MAX_PDF_BYTES);
        let response = self
            .fetcher
            .fetch(&request, &CancellationToken::new())
            .await?;
        if response.status != 200 {
            return Ok(None);
        }
        Ok(self.parse_pdf(response.body.to_vec()).await)
    }

    async fn parse_pdf(&self, bytes: Vec<u8>) -> Option<String> {
        if !bytes.starts_with(b"%PDF") {
            return None;
        }
        let cancel = CancelFlag::new();
        let _stop = StopOnDrop(cancel.clone());
        let options = ParseOptions {
            limits: ParseLimits {
                max_input_bytes: MAX_PDF_BYTES,
                ..self.limits.clone()
            },
            cancel,
            ..ParseOptions::default()
        };
        let parsed = tokio::task::spawn_blocking(move || {
            DocParser::new().parse_bytes(
                &bytes,
                SourceHint::content_type("application/pdf"),
                &options,
            )
        })
        .await
        .ok()?;
        match parsed {
            Ok(doc) => Some(doc.markdown).filter(|m| !m.trim().is_empty()),
            Err(e) => {
                tracing::debug!(error = %e, "full-text PDF");
                None
            }
        }
    }
}

/// Stops a parse whose request went away.
struct StopOnDrop(CancelFlag);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The body of a JATS article as Markdown: headings, paragraphs, lists and tables.
pub(super) fn jats_to_markdown(input: &str) -> Result<String, UpstreamError> {
    let root = xml::parse(input)?;
    let body = find(&root, "body").ok_or(UpstreamError::NotFound)?;
    let mut out = String::new();
    render(body, 1, &mut out);
    Ok(out.trim().to_string())
}

fn find<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    if node.name == name {
        return Some(node);
    }
    node.children.iter().find_map(|c| match c {
        Child::Node(n) => find(n, name),
        Child::Text(_) => None,
    })
}

fn render(node: &Node, depth: usize, out: &mut String) {
    for child in &node.children {
        let Child::Node(n) = child else { continue };
        match n.name.as_str() {
            "sec" => render(n, depth + 1, out),
            "title" => block(
                out,
                &format!("{} {}", "#".repeat(depth.clamp(1, 6)), n.text()),
            ),
            "p" => block(out, &n.text()),
            "list" => {
                let items: Vec<String> = n
                    .elements("list-item")
                    .map(|i| format!("- {}", i.text()))
                    .collect();
                block(out, &items.join("\n"));
            }
            "table" => block(out, &table(n)),
            "fig" | "table-wrap" | "boxed-text" | "disp-quote" | "caption" | "fig-group" => {
                render(n, depth + 1, out);
            }
            _ => {}
        }
    }
}

fn block(out: &mut String, text: &str) {
    if !text.trim().is_empty() {
        out.push_str(text);
        out.push_str("\n\n");
    }
}

fn table(node: &Node) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    collect_rows(node, &mut rows);
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        let mut cells = row.clone();
        cells.resize(width, String::new());
        out.push_str(&format!("| {} |\n", cells.join(" | ")));
        if i == 0 {
            out.push_str(&format!("|{}\n", " --- |".repeat(width)));
        }
    }
    out.trim_end().to_string()
}

fn collect_rows(node: &Node, rows: &mut Vec<Vec<String>>) {
    for c in &node.children {
        let Child::Node(n) = c else { continue };
        if n.name == "tr" {
            rows.push(
                n.children
                    .iter()
                    .filter_map(|c| match c {
                        Child::Node(n) if matches!(n.name.as_str(), "td" | "th") => {
                            Some(n.text().replace('|', "\\|"))
                        }
                        _ => None,
                    })
                    .collect(),
            );
        } else {
            collect_rows(n, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn articles_become_markdown() {
        let md = jats_to_markdown(
            "<article><front><title>No</title></front><body><sec><title>Methods</title>\
             <p>We used <italic>two</italic> cells.</p><list><list-item><p>a</p></list-item>\
             <list-item><p>b</p></list-item></list><table-wrap><caption><p>T1</p></caption>\
             <table><thead><tr><th>x</th><th>y</th></tr></thead><tbody><tr><td>1</td><td>2|3</td>\
             </tr></tbody></table></table-wrap></sec></body></article>",
        )
        .unwrap();
        assert_eq!(
            md,
            "## Methods\n\nWe used two cells.\n\n- a\n- b\n\nT1\n\n| x | y |\n| --- | --- |\n\
             | 1 | 2\\|3 |"
        );
        assert!(jats_to_markdown("<article><front/></article>").is_err());
    }
}
