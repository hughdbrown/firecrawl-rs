//! `ferrocrawl map`.

use std::process::ExitCode;

use fc_mcp::api::ApiRequest;
use serde_json::{Map, Value, json};

use super::{Ctx, Outcome, Output, put};

#[derive(Debug, clap::Args)]
pub struct MapArgs {
    /// Site to map.
    #[arg(required_unless_present = "url_flag")]
    url: Option<String>,
    /// Site to map (alternative to the positional argument).
    #[arg(long = "url", short = 'u', conflicts_with = "url")]
    url_flag: Option<String>,
    /// Rank and filter URLs by this text.
    #[arg(long)]
    search: Option<String>,
    #[arg(long, default_value = "include", value_parser = ["include", "skip", "only"])]
    sitemap: String,
    /// Maximum URLs to return.
    #[arg(long, default_value_t = 5000)]
    limit: usize,
    /// Time limit. Below 1000 the number means seconds, from 1000 on milliseconds.
    #[arg(long)]
    timeout: Option<u64>,
    /// Do not use the cached sitemap.
    #[arg(long)]
    ignore_cache: bool,
    /// Include subdomains (the default); `--include-subdomains=false` leaves them out.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    include_subdomains: Option<bool>,
    /// Ignore query parameters (the default); `--ignore-query-parameters=false` keeps them.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    ignore_query_parameters: Option<bool>,
    /// Accepted for compatibility: map always waits.
    #[arg(long, hide = true)]
    wait: bool,
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

/// The official CLI counts seconds; ferrocrawl's first releases counted milliseconds. No one
/// means a quarter of an hour or less than a second, so the size tells which.
fn milliseconds(timeout: u64) -> u64 {
    if timeout < 1000 {
        timeout * 1000
    } else {
        timeout
    }
}

pub async fn run(ctx: &Ctx, args: MapArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: MapArgs) -> Outcome {
    let mut body = Map::new();
    put(&mut body, "url", args.url.or(args.url_flag));
    put(&mut body, "search", args.search);
    body.insert("sitemap".into(), json!(args.sitemap));
    body.insert("limit".into(), json!(args.limit));
    if args.ignore_cache {
        body.insert("ignoreCache".into(), json!(true));
    }
    body.insert(
        "includeSubdomains".into(),
        json!(args.include_subdomains.unwrap_or(true)),
    );
    body.insert(
        "ignoreQueryParameters".into(),
        json!(args.ignore_query_parameters.unwrap_or(true)),
    );
    put(&mut body, "timeout", args.timeout.map(milliseconds));
    let response = ctx
        .call(ApiRequest::post("/v2/map", &Value::Object(body)))
        .await?;
    if args.json {
        let text = serde_json::to_string_pretty(&response)?;
        args.out.write(&text)?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.out.wants_json() {
        args.out.json(&response)?;
        return Ok(ExitCode::SUCCESS);
    }
    let urls: Vec<&str> = response
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|link| link.as_str().or_else(|| link.get("url")?.as_str()))
        .collect();
    args.out.write(&urls.join("\n"))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    #[test]
    fn timeouts_are_seconds_or_milliseconds() {
        assert_eq!(super::milliseconds(30), 30_000);
        assert_eq!(super::milliseconds(999), 999_000);
        assert_eq!(super::milliseconds(30_000), 30_000);
    }
}
