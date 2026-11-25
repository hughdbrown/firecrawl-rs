//! `ferrocrawl parse`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::anyhow;
use fc_mcp::api::ApiRequest;
use serde_json::Value;

use super::scrape::{PageArgs, readable};
use super::{Ctx, Outcome, Output};

#[derive(Debug, clap::Args)]
pub struct ParseArgs {
    /// Local file to parse (HTML, PDF, Word, RTF, OpenDocument, spreadsheet; at most 50 MB).
    file: PathBuf,
    /// Output formats (repeatable, or comma-separated).
    #[arg(long = "format", short = 'f', visible_alias = "formats")]
    formats: Vec<String>,
    /// Shortcut for --format html.
    #[arg(long, short = 'H')]
    html: bool,
    /// Shortcut for --format summary.
    #[arg(long, short = 'S')]
    summary: bool,
    #[arg(long)]
    only_main_content: bool,
    #[arg(long)]
    full_page: bool,
    #[arg(long)]
    include_tags: Vec<String>,
    #[arg(long)]
    exclude_tags: Vec<String>,
    /// Time limit in milliseconds.
    #[arg(long)]
    timeout: Option<u64>,
    /// Maximum PDF pages to parse.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    max_pages: Option<u32>,
    /// Ask a question about the document and print the answer.
    #[arg(long, short = 'Q')]
    query: Option<String>,
    /// Show request timing on stderr.
    #[arg(long)]
    timing: bool,
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

pub async fn run(ctx: &Ctx, args: ParseArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: ParseArgs) -> Outcome {
    let page = PageArgs {
        formats: args.formats,
        html: args.html,
        summary: args.summary,
        only_main_content: args.only_main_content,
        full_page: args.full_page,
        include_tags: args.include_tags,
        exclude_tags: args.exclude_tags,
        timeout: args.timeout,
        max_pages: args.max_pages,
        query: args.query,
        engine: "auto".into(),
        ..PageArgs::default()
    };
    let options = Value::Object(page.body()?);
    let extension = args
        .file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let file = fc_mcp::read_document(&args.file)
        .await
        .map_err(|e| anyhow!(e))?;
    let name = args
        .file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document");
    let request = ApiRequest::upload(
        "/v2/parse",
        name,
        fc_mcp::content_type(&extension),
        &file,
        &options,
    );
    let started = Instant::now();
    let result = ctx.call(request).await;
    if args.timing {
        eprintln!("Timing: {}ms", started.elapsed().as_millis());
    }
    let response = result?;
    let document = response.get("data").unwrap_or(&response);
    if args.json || args.out.wants_json() {
        args.out.json(&response)?;
    } else {
        args.out
            .write(&readable(document, &page.names()?, &page, &args.out))?;
    }
    Ok(ExitCode::SUCCESS)
}
