//! `ferrocrawl search`.

use std::process::ExitCode;

use fc_mcp::api::ApiRequest;
use serde_json::{Map, Value, json};

use super::{Ctx, Outcome, Output, list, put};

#[derive(Debug, clap::Args)]
pub struct SearchArgs {
    /// Search query; `alexandria QUERY` searches provider tools instead.
    query: String,
    /// Query for `search alexandria`.
    tool_query: Option<String>,
    /// Maximum number of results.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=100))]
    limit: u32,
    /// Comma-separated sources: web, images, news, alexandria.
    #[arg(long)]
    sources: Option<String>,
    /// Comma-separated categories: research, pdf, developer, gov.
    #[arg(long)]
    categories: Option<String>,
    /// Time filter: qdr:h, qdr:d, qdr:w, qdr:m, qdr:y.
    #[arg(long)]
    tbs: Option<String>,
    #[arg(long)]
    location: Option<String>,
    /// ISO country code.
    #[arg(long)]
    country: Option<String>,
    /// Time limit in milliseconds.
    #[arg(long)]
    timeout: Option<u64>,
    /// Leave out URLs that other endpoints would refuse.
    #[arg(long)]
    ignore_invalid_urls: bool,
    /// Return query-relevant excerpts (the default).
    #[arg(long, overrides_with = "no_highlights")]
    highlights: bool,
    /// Keep the original snippets.
    #[arg(long, overrides_with = "highlights")]
    no_highlights: bool,
    /// Also scrape the result pages.
    #[arg(long)]
    scrape: bool,
    /// Comma-separated scrape formats for --scrape.
    #[arg(long)]
    scrape_formats: Option<String>,
    #[arg(long)]
    only_main_content: bool,
    #[arg(long)]
    full_page: bool,
    #[arg(long, value_parser = ["compact", "summary", "full"])]
    tool_detail: Option<String>,
    #[arg(long, overrides_with = "no_domain_tools")]
    domain_tools: bool,
    #[arg(long, overrides_with = "domain_tools")]
    no_domain_tools: bool,
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

fn body(args: &SearchArgs) -> anyhow::Result<Value> {
    let (query, sources) = match (&args.tool_query, args.query.as_str()) {
        (Some(query), "alexandria") => (query.clone(), Some("alexandria".to_string())),
        (Some(extra), _) => anyhow::bail!("unexpected argument `{extra}`; quote the query"),
        (None, query) => (query.to_string(), args.sources.clone()),
    };
    let typed =
        |names: &str| -> Vec<Value> { list(names).iter().map(|n| json!({ "type": n })).collect() };
    let mut body = Map::new();
    body.insert("query".into(), json!(query));
    body.insert("limit".into(), json!(args.limit));
    put(
        &mut body,
        "sources",
        sources.as_deref().map(|s| Value::Array(typed(s))),
    );
    put(
        &mut body,
        "categories",
        args.categories.as_deref().map(|c| Value::Array(typed(c))),
    );
    put(&mut body, "tbs", args.tbs.clone());
    put(&mut body, "location", args.location.clone());
    put(&mut body, "country", args.country.clone());
    put(&mut body, "timeout", args.timeout);
    if args.ignore_invalid_urls {
        body.insert("ignoreInvalidURLs".into(), json!(true));
    }
    for (key, on, off) in [
        ("highlights", args.highlights, args.no_highlights),
        ("domainTools", args.domain_tools, args.no_domain_tools),
    ] {
        if on || off {
            body.insert(key.into(), json!(on));
        }
    }
    put(&mut body, "toolDetail", args.tool_detail.clone());
    if args.scrape || args.scrape_formats.is_some() {
        let names = super::formats(&[args
            .scrape_formats
            .clone()
            .unwrap_or_else(|| "markdown".into())])?;
        let formats: Vec<Value> = names.iter().map(|n| json!({ "type": n })).collect();
        let mut options = Map::new();
        options.insert("formats".into(), Value::Array(formats));
        put(
            &mut options,
            "onlyMainContent",
            super::main_content(args.only_main_content, args.full_page)?,
        );
        body.insert("scrapeOptions".into(), Value::Object(options));
    }
    Ok(Value::Object(body))
}

pub async fn run(ctx: &Ctx, args: SearchArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: SearchArgs) -> Outcome {
    let response = ctx
        .call(ApiRequest::post("/v2/search", &body(&args)?))
        .await?;
    if let Some(warning) = response.get("warning").and_then(Value::as_str) {
        eprintln!("warning: {warning}");
    }
    if args.json || args.out.pretty || args.out.wants_json() {
        args.out.json(&response)?;
    } else {
        args.out
            .write(&readable(response.get("data").unwrap_or(&Value::Null)))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn readable(data: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let groups = [
        ("web", "Web Results"),
        ("developer", "Developer Results"),
        ("images", "Image Results"),
        ("news", "News Results"),
        ("tools", "Provider Tools"),
    ];
    let present: Vec<_> = groups
        .iter()
        .filter_map(|(key, title)| {
            let items = data.get(*key)?.as_array()?;
            (!items.is_empty()).then_some((*key, *title, items))
        })
        .collect();
    for (key, title, items) in &present {
        if present.len() > 1 {
            lines.push(format!("=== {title} ==="));
            lines.push(String::new());
        }
        for item in *items {
            let text = |name: &str| item.get(name).and_then(Value::as_str);
            if *key == "tools" {
                let address = format!(
                    "{}/{}",
                    text("provider").unwrap_or("?"),
                    text("capability").unwrap_or("?")
                );
                lines.push(address);
            } else {
                lines.push(text("title").unwrap_or("Untitled").into());
            }
            for (label, name) in [
                ("Image URL: ", "imageUrl"),
                ("URL: ", "url"),
                ("Date: ", "date"),
                ("Category: ", "category"),
                ("", "description"),
                ("", "snippet"),
            ] {
                if let Some(value) = text(name) {
                    lines.push(format!("  {label}{value}"));
                }
            }
            if let Some(markdown) = text("markdown") {
                lines.push("  --- Content ---".into());
                lines.extend(markdown.lines().map(|l| format!("  {l}")));
                lines.push("  --- End Content ---".into());
            }
            lines.push(String::new());
        }
    }
    if lines.is_empty() {
        return "No results found.".into();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Search {
        #[command(flatten)]
        args: SearchArgs,
    }

    fn parse(args: &[&str]) -> SearchArgs {
        Search::try_parse_from(std::iter::once("x").chain(args.iter().copied()))
            .unwrap()
            .args
    }

    #[test]
    fn flags_become_the_rest_body() {
        let args = parse(&[
            "q",
            "--limit",
            "3",
            "--sources",
            "web,news",
            "--categories",
            "pdf",
            "--tbs",
            "qdr:d",
            "--no-highlights",
            "--scrape-formats",
            "markdown,links",
            "--full-page",
        ]);
        assert_eq!(
            body(&args).unwrap(),
            json!({"query": "q", "limit": 3, "sources": [{"type": "web"}, {"type": "news"}],
                "categories": [{"type": "pdf"}], "tbs": "qdr:d", "highlights": false,
                "scrapeOptions": {"formats": [{"type": "markdown"}, {"type": "links"}], "onlyMainContent": false}})
        );
        assert_eq!(
            body(&parse(&["alexandria", "find companies"])).unwrap(),
            json!({"query": "find companies", "limit": 5, "sources": [{"type": "alexandria"}]})
        );
        assert!(body(&parse(&["two", "words"])).is_err());
    }

    #[test]
    fn results_are_readable() {
        let text = readable(
            &json!({"web": [{"title": "T", "url": "u", "description": "d", "markdown": "# x"}],
            "news": [{"title": "N", "url": "n", "date": "today"}], "images": []}),
        );
        assert!(text.contains("=== Web Results ===") && text.contains("  URL: u\n  d"));
        assert!(text.contains("  # x") && text.contains("  Date: today"));
        assert_eq!(readable(&json!({"web": []})), "No results found.");
    }
}
