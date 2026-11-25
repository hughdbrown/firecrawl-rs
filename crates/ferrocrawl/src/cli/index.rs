//! `ferrocrawl developer`, `gov` and `research`: the specialized indexes.

use std::process::ExitCode;

use anyhow::anyhow;
use fc_mcp::api::{ApiRequest, Query, segment};
use serde_json::{Value, json};

use super::{Ctx, Outcome, Output, list};

#[derive(Debug, clap::Args)]
pub struct Shown {
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

#[derive(Debug, clap::Args)]
pub struct DeveloperArgs {
    query: String,
    /// Number of results.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=100))]
    limit: u32,
    #[command(flatten)]
    shown: Shown,
}

#[derive(Debug, clap::Args)]
pub struct GovArgs {
    query: String,
    /// Number of results.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=100))]
    limit: u32,
    /// `us`, or `us-` and a state or territory code.
    #[arg(long)]
    jurisdiction: Option<String>,
    /// CourtListener court ID, such as scotus or ca9.
    #[arg(long)]
    court: Option<String>,
    #[arg(long)]
    court_type: Option<String>,
    /// Keep pages that cite this law or case.
    #[arg(long)]
    cites: Option<String>,
    /// Keep pages of this site.
    #[arg(long)]
    domain: Option<String>,
    #[command(flatten)]
    shown: Shown,
}

#[derive(Debug, clap::Subcommand)]
pub enum ResearchCommand {
    /// Search paper abstracts.
    SearchPapers {
        query: String,
        #[arg(long, default_value_t = 40)]
        limit: u32,
        /// Comma-separated author names; all must match.
        #[arg(long)]
        authors: Option<String>,
        /// Comma-separated arXiv categories.
        #[arg(long)]
        categories: Option<String>,
        /// Earliest date, YYYY-MM-DD.
        #[arg(long)]
        from: Option<String>,
        /// Latest date, YYYY-MM-DD.
        #[arg(long)]
        to: Option<String>,
        #[arg(long, value_parser = ["relevance", "date_desc"])]
        sort: Option<String>,
        #[command(flatten)]
        shown: Shown,
    },
    /// Show one paper's metadata.
    InspectPaper {
        paper_id: String,
        #[command(flatten)]
        shown: Shown,
    },
    /// Papers related to seed papers, ranked by intent.
    RelatedPapers {
        #[arg(required = true)]
        seed_ids: Vec<String>,
        /// What the papers are wanted for.
        #[arg(long)]
        intent: String,
        #[arg(long, value_parser = ["similar", "citers", "references"])]
        mode: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[command(flatten)]
        shown: Shown,
    },
    /// Passages of a paper's text that answer a question.
    ReadPaper {
        paper_id: String,
        #[arg(long)]
        question: String,
        /// Number of passages.
        #[arg(long)]
        limit: Option<u32>,
        #[command(flatten)]
        shown: Shown,
    },
    /// Curated facts about one protein.
    LookupProtein {
        protein: String,
        #[arg(long)]
        organism: Option<String>,
        #[command(flatten)]
        shown: Shown,
    },
}

fn opt(value: Option<&str>) -> Option<Value> {
    value.map(|v| json!(v))
}

fn many(value: Option<&str>) -> Option<Value> {
    value.map(|v| json!(list(v)))
}

fn paper(id: &str) -> anyhow::Result<String> {
    let id = segment(id).map_err(|e| anyhow!(e))?;
    Ok(format!("/v2/search/research/papers/{id}"))
}

fn research_path(command: &ResearchCommand) -> anyhow::Result<String> {
    Ok(match command {
        ResearchCommand::SearchPapers {
            query,
            limit,
            authors,
            categories,
            from,
            to,
            sort,
            ..
        } => Query::default()
            .add("query", Some(&json!(query)))
            .add("k", Some(&json!(limit)))
            .add("authors", many(authors.as_deref()).as_ref())
            .add("categories", many(categories.as_deref()).as_ref())
            .add("from", opt(from.as_deref()).as_ref())
            .add("to", opt(to.as_deref()).as_ref())
            .add("sort", opt(sort.as_deref()).as_ref())
            .on("/v2/search/research/papers"),
        ResearchCommand::InspectPaper { paper_id, .. } => paper(paper_id)?,
        ResearchCommand::RelatedPapers {
            seed_ids,
            intent,
            mode,
            limit,
            ..
        } => {
            let (first, anchors) = seed_ids
                .split_first()
                .ok_or_else(|| anyhow!("give at least one paper ID"))?;
            Query::default()
                .add("intent", Some(&json!(intent)))
                .add("mode", opt(mode.as_deref()).as_ref())
                .add("k", limit.map(|n| json!(n)).as_ref())
                .add("anchor", Some(&json!(anchors)))
                .on(&format!("{}/similar", paper(first)?))
        }
        ResearchCommand::ReadPaper {
            paper_id,
            question,
            limit,
            ..
        } => Query::default()
            .add("query", Some(&json!(question)))
            .add("k", limit.map(|n| json!(n)).as_ref())
            .on(&paper(paper_id)?),
        ResearchCommand::LookupProtein {
            protein, organism, ..
        } => Query::default()
            .add("protein", Some(&json!(protein)))
            .add("organism", opt(organism.as_deref()).as_ref())
            .on("/v2/search/research/proteins"),
    })
}

impl ResearchCommand {
    fn shown(&self) -> &Shown {
        match self {
            Self::SearchPapers { shown, .. }
            | Self::InspectPaper { shown, .. }
            | Self::RelatedPapers { shown, .. }
            | Self::ReadPaper { shown, .. }
            | Self::LookupProtein { shown, .. } => shown,
        }
    }
}

pub async fn developer(ctx: &Ctx, args: DeveloperArgs) -> (Outcome, bool) {
    let path = Query::default()
        .add("query", Some(&json!(args.query)))
        .add("k", Some(&json!(args.limit)))
        .on("/v2/search/developer");
    (show(ctx, path, &args.shown).await, args.shown.json)
}

pub async fn gov(ctx: &Ctx, args: GovArgs) -> (Outcome, bool) {
    (
        show(ctx, gov_path(&args), &args.shown).await,
        args.shown.json,
    )
}

fn gov_path(args: &GovArgs) -> String {
    Query::default()
        .add("query", Some(&json!(args.query)))
        .add("k", Some(&json!(args.limit)))
        .add("jurisdiction", opt(args.jurisdiction.as_deref()).as_ref())
        .add("court", opt(args.court.as_deref()).as_ref())
        .add("courtType", opt(args.court_type.as_deref()).as_ref())
        .add("cites", opt(args.cites.as_deref()).as_ref())
        .add("domain", opt(args.domain.as_deref()).as_ref())
        .on("/v2/search/gov")
}

pub async fn research(ctx: &Ctx, command: ResearchCommand) -> (Outcome, bool) {
    let as_json = command.shown().json;
    let outcome = match research_path(&command) {
        Ok(path) => show(ctx, path, command.shown()).await,
        Err(e) => Err(e.into()),
    };
    (outcome, as_json)
}

async fn show(ctx: &Ctx, path: String, shown: &Shown) -> Outcome {
    let response = ctx.call(ApiRequest::get(path)).await?;
    match readable(&response) {
        Some(text) if !(shown.json || shown.out.pretty || shown.out.wants_json()) => {
            shown.out.write(&text)?;
        }
        _ => shown.out.json(&response)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// Result lists as text. Anything else (one paper, one protein) is printed as JSON.
fn readable(response: &Value) -> Option<String> {
    let data = response.get("data").unwrap_or(response);
    let items = ["results", "papers", "developer", "gov", "web", "passages"]
        .iter()
        .find_map(|key| data.get(*key)?.as_array())
        .or_else(|| data.as_array())?;
    if items.is_empty() {
        return Some("No results found.".into());
    }
    let mut lines = Vec::new();
    for item in items {
        let text = |name: &str| item.get(name).and_then(Value::as_str);
        lines.push(text("title").unwrap_or("Untitled").to_string());
        for (label, names) in [
            ("ID: ", &["paperId"][..]),
            ("URL: ", &["url"][..]),
            ("", &["abstract", "snippet", "description", "text"][..]),
        ] {
            if let Some(value) = names.iter().find_map(|n| text(n)) {
                lines.push(format!("  {label}{value}"));
            }
        }
        lines.push(String::new());
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Research {
        #[command(subcommand)]
        command: ResearchCommand,
    }

    #[derive(clap::Parser)]
    struct Gov {
        #[command(flatten)]
        args: GovArgs,
    }

    fn path(args: &[&str]) -> anyhow::Result<String> {
        let parsed = Research::try_parse_from(std::iter::once("x").chain(args.iter().copied()))?;
        research_path(&parsed.command)
    }

    #[test]
    fn research_commands_use_the_pinned_paths() {
        for (args, want) in [
            (
                &[
                    "search-papers",
                    "a b",
                    "--authors",
                    "X,Y",
                    "--sort",
                    "date_desc",
                ][..],
                "/v2/search/research/papers?query=a+b&k=40&authors=X&authors=Y&sort=date_desc",
            ),
            (
                &["inspect-paper", "doi:10.1/x"][..],
                "/v2/search/research/papers/doi%3A10.1%2Fx",
            ),
            (
                &["related-papers", "pmid:1", "pmid:2", "--intent", "i"][..],
                "/v2/search/research/papers/pmid%3A1/similar?intent=i&anchor=pmid%3A2",
            ),
            (
                &["read-paper", "pmid:1", "--question", "q"][..],
                "/v2/search/research/papers/pmid%3A1?query=q",
            ),
            (
                &["lookup-protein", "Prkcb", "--organism", "Mus musculus"][..],
                "/v2/search/research/proteins?protein=Prkcb&organism=Mus+musculus",
            ),
        ] {
            assert_eq!(path(args).unwrap(), want);
        }
        assert!(
            path(&["related-papers", "pmid:1"]).is_err(),
            "intent is required"
        );
        assert!(path(&["inspect-paper", ".."]).is_err());
    }

    #[test]
    fn gov_filters_become_query_parameters() {
        let gov =
            Gov::try_parse_from(["x", "q", "--court-type", "military", "--cites", "42 U.S.C."]);
        assert_eq!(
            gov_path(&gov.unwrap().args),
            "/v2/search/gov?query=q&k=10&courtType=military&cites=42+U.S.C."
        );
        assert!(Gov::try_parse_from(["x", "q", "--limit", "101"]).is_err());
    }

    #[test]
    fn lists_are_text_and_single_records_are_not() {
        let list =
            json!({"success": true, "results": [{"title": "T", "url": "u", "snippet": "s"}]});
        assert_eq!(readable(&list).unwrap(), "T\n  URL: u\n  s\n");
        assert_eq!(
            readable(&json!({"results": []})).unwrap(),
            "No results found."
        );
        assert!(readable(&json!({"paper": {"title": "T"}})).is_none());
    }
}
