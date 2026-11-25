//! `ferrocrawl crawl` and `ferrocrawl batch-scrape`.
//!
//! In this process a job runs to completion before the command returns: there is nothing to run
//! it afterwards. Against a server the command returns the job ID unless `--wait` is given.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use fc_mcp::api::{ApiFailure, ApiRequest, TERMINAL, collect_pages, segment};
use serde_json::{Map, Value, json};

use super::scrape::{PageArgs, urls_file};
use super::{Ctx, Failure, Outcome, Output, is_job_id, json_arg, list, put, webhook};

/// How to wait for a job.
#[derive(Debug, Clone, clap::Args)]
pub struct WaitArgs {
    /// Wait until the job ends. Without --api-url, always on.
    #[arg(long)]
    pub wait: bool,
    /// Seconds between status polls.
    #[arg(long, default_value = "2", value_parser = poll_interval)]
    pub poll_interval: Duration,
    /// Stop waiting after this many seconds; the exit code is then 1.
    #[arg(long, value_parser = timeout)]
    pub timeout: Option<Duration>,
    /// Show progress on stderr. Always on without --api-url.
    #[arg(long)]
    pub progress: bool,
}

fn seconds(raw: &str, most: f64) -> Result<Duration, String> {
    match raw.parse() {
        Ok(secs) if secs > 0.0 && secs <= most => Ok(Duration::from_secs_f64(secs)),
        _ => Err(format!("not a number of seconds above 0 and up to {most}")),
    }
}

fn poll_interval(raw: &str) -> Result<Duration, String> {
    seconds(raw, 3600.0)
}

fn timeout(raw: &str) -> Result<Duration, String> {
    seconds(raw, 1e9)
}

#[derive(Debug, clap::Args)]
pub struct CrawlArgs {
    /// URL to crawl, or a job ID to read.
    #[arg(required_unless_present = "url")]
    target: Option<String>,
    /// URL to crawl (alternative to the positional argument).
    #[arg(long, short = 'u', conflicts_with = "target")]
    url: Option<String>,
    /// Read the status and pages of an existing job.
    #[arg(long)]
    status: bool,
    /// Cancel the job with this ID.
    #[arg(long, conflicts_with = "status")]
    cancel: bool,
    #[command(flatten)]
    wait: WaitArgs,
    /// Maximum number of pages.
    #[arg(long)]
    limit: Option<u64>,
    /// Maximum discovery depth.
    #[arg(long)]
    max_depth: Option<u64>,
    /// Comma-separated path patterns to exclude.
    #[arg(long)]
    exclude_paths: Option<String>,
    /// Comma-separated path patterns to include.
    #[arg(long)]
    include_paths: Option<String>,
    #[arg(long, value_parser = ["skip", "include", "only"])]
    sitemap: Option<String>,
    #[arg(long)]
    ignore_query_parameters: bool,
    #[arg(long)]
    crawl_entire_domain: bool,
    #[arg(long)]
    allow_external_links: bool,
    #[arg(long)]
    allow_subdomains: bool,
    /// Delay between requests in milliseconds (1-60000).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=60_000))]
    delay: Option<u32>,
    #[arg(long)]
    max_concurrency: Option<u64>,
    /// Scrape options for each page, as JSON.
    #[arg(long)]
    scrape_options: Option<String>,
    /// File with the scrape options.
    #[arg(long)]
    scrape_options_file: Option<PathBuf>,
    /// Webhook URL, or a webhook object as JSON.
    #[arg(long)]
    webhook: Option<String>,
    /// Accepted for compatibility: the output is always the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

#[derive(Debug, clap::Args)]
pub struct BatchArgs {
    /// URLs to scrape, or a job ID to read.
    targets: Vec<String>,
    /// File with one URL per line (blank lines and # comments are ignored).
    #[arg(long)]
    urls_file: Option<PathBuf>,
    #[arg(long)]
    status: bool,
    #[arg(long, conflicts_with = "status")]
    cancel: bool,
    #[command(flatten)]
    wait: WaitArgs,
    /// Output formats (repeatable, or comma-separated).
    #[arg(long = "format", short = 'f', visible_alias = "formats")]
    formats: Vec<String>,
    #[arg(long)]
    only_main_content: bool,
    #[arg(long)]
    full_page: bool,
    #[arg(long)]
    wait_for: Option<u64>,
    #[arg(long)]
    max_age: Option<u64>,
    /// JSON schema for the json format.
    #[arg(long)]
    schema: Option<String>,
    #[arg(long)]
    schema_file: Option<PathBuf>,
    /// Extraction prompt for the json format.
    #[arg(long)]
    prompt: Option<String>,
    /// Scrape options for every URL, as JSON; explicit flags win.
    #[arg(long)]
    scrape_options: Option<String>,
    #[arg(long)]
    scrape_options_file: Option<PathBuf>,
    /// Webhook URL, or a webhook object as JSON.
    #[arg(long)]
    webhook: Option<String>,
    #[arg(long)]
    max_concurrency: Option<u64>,
    /// Skip invalid URLs instead of refusing the job.
    #[arg(long)]
    ignore_invalid_urls: bool,
    /// Accepted for compatibility: the output is always the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

/// A kind of job.
#[derive(Debug, Clone, Copy)]
pub struct Kind {
    pub base: &'static str,
    pub command: &'static str,
    pub noun: &'static str,
}

const CRAWL: Kind = Kind {
    base: "/v2/crawl",
    command: "crawl",
    noun: "Crawl",
};
const BATCH: Kind = Kind {
    base: "/v2/batch/scrape",
    command: "batch-scrape",
    noun: "Batch scrape",
};

fn crawl_body(args: &CrawlArgs, url: &str) -> anyhow::Result<Value> {
    let mut body = Map::new();
    body.insert("url".into(), json!(url));
    put(&mut body, "limit", args.limit);
    put(&mut body, "maxDiscoveryDepth", args.max_depth);
    put(
        &mut body,
        "excludePaths",
        args.exclude_paths.as_deref().map(|p| json!(list(p))),
    );
    put(
        &mut body,
        "includePaths",
        args.include_paths.as_deref().map(|p| json!(list(p))),
    );
    put(&mut body, "sitemap", args.sitemap.clone());
    for (key, on) in [
        ("ignoreQueryParameters", args.ignore_query_parameters),
        ("crawlEntireDomain", args.crawl_entire_domain),
        ("allowExternalLinks", args.allow_external_links),
        ("allowSubdomains", args.allow_subdomains),
    ] {
        if on {
            body.insert(key.into(), json!(true));
        }
    }
    // The API counts seconds.
    put(
        &mut body,
        "delay",
        args.delay.map(|ms| f64::from(ms) / 1000.0),
    );
    put(&mut body, "maxConcurrency", args.max_concurrency);
    put(
        &mut body,
        "scrapeOptions",
        json_arg(
            args.scrape_options.as_deref(),
            args.scrape_options_file.as_deref(),
            "scrape-options",
        )?,
    );
    put(&mut body, "webhook", webhook(args.webhook.as_deref())?);
    Ok(Value::Object(body))
}

fn batch_body(args: &BatchArgs, urls: &[String]) -> anyhow::Result<Value> {
    let options = json_arg(
        args.scrape_options.as_deref(),
        args.scrape_options_file.as_deref(),
        "scrape-options",
    )?;
    let mut body = match options {
        Some(Value::Object(options)) => options,
        Some(_) => anyhow::bail!("--scrape-options must be a JSON object"),
        None => Map::new(),
    };
    let page = PageArgs {
        formats: args.formats.clone(),
        only_main_content: args.only_main_content,
        full_page: args.full_page,
        wait_for: args.wait_for,
        max_age: args.max_age,
        schema: args.schema.clone(),
        schema_file: args.schema_file.clone(),
        engine: "auto".into(),
        ..PageArgs::default()
    };
    body.extend(page.body()?);
    if let Some(prompt) = &args.prompt {
        let formats = body
            .entry("formats")
            .or_insert_with(|| json!([]))
            .as_array_mut();
        if let Some(formats) = formats {
            let is_json = |f: &Value| *f == json!("json") || f["type"] == "json";
            match formats.iter_mut().find(|f| is_json(f)) {
                Some(Value::Object(format)) => {
                    format.insert("prompt".into(), json!(prompt));
                }
                Some(format) => *format = json!({ "type": "json", "prompt": prompt }),
                None => formats.push(json!({ "type": "json", "prompt": prompt })),
            }
        }
    }
    let wants_bare_json = body
        .get("formats")
        .and_then(Value::as_array)
        .is_some_and(|f| f.contains(&json!("json")));
    if wants_bare_json {
        anyhow::bail!("the json format needs --schema, --schema-file or --prompt");
    }
    body.insert("urls".into(), json!(urls));
    put(&mut body, "webhook", webhook(args.webhook.as_deref())?);
    put(&mut body, "maxConcurrency", args.max_concurrency);
    if args.ignore_invalid_urls {
        body.insert("ignoreInvalidURLs".into(), json!(true));
    }
    Ok(Value::Object(body))
}

pub async fn crawl(ctx: &Ctx, args: CrawlArgs) -> (Outcome, bool) {
    let as_json = args.json;
    let target = args.target.clone().or(args.url.clone()).unwrap_or_default();
    let outcome = async {
        if args.cancel {
            return cancel(ctx, CRAWL, &target, &args.out).await;
        }
        if args.status || is_job_id(&target) {
            return existing(ctx, CRAWL, &target, &args.wait, &args.out).await;
        }
        let body = crawl_body(&args, &target)?;
        start(ctx, CRAWL, &body, &args.wait, &args.out).await
    }
    .await;
    (outcome, as_json)
}

pub async fn batch(ctx: &Ctx, args: BatchArgs) -> (Outcome, bool) {
    let as_json = args.json;
    let outcome = async {
        let job = match args.targets.as_slice() {
            [one] if is_job_id(one) => Some(one.clone()),
            _ => None,
        };
        match (&job, args.cancel, args.status) {
            (Some(id), true, _) => return cancel(ctx, BATCH, id, &args.out).await,
            (Some(id), false, _) => return existing(ctx, BATCH, id, &args.wait, &args.out).await,
            (None, true, _) | (None, _, true) => {
                return Err(anyhow!("--status and --cancel need a job ID").into());
            }
            (None, false, false) => {}
        }
        let mut urls = args.targets.clone();
        if let Some(file) = &args.urls_file {
            urls.extend(urls_file(file)?);
        }
        let mut seen = std::collections::HashSet::new();
        urls.retain(|u| seen.insert(u.clone()));
        if urls.is_empty() {
            return Err(anyhow!("give at least one URL, or --urls-file").into());
        }
        let body = batch_body(&args, &urls)?;
        start(ctx, BATCH, &body, &args.wait, &args.out).await
    }
    .await;
    (outcome, as_json)
}

fn path(kind: Kind, id: &str) -> anyhow::Result<String> {
    Ok(format!(
        "{}/{}",
        kind.base,
        segment(id).map_err(anyhow::Error::msg)?
    ))
}

async fn cancel(ctx: &Ctx, kind: Kind, id: &str, out: &Output) -> Outcome {
    let response = ctx.call(ApiRequest::delete(path(kind, id)?)).await?;
    out.json(&response)?;
    Ok(ExitCode::SUCCESS)
}

async fn existing(ctx: &Ctx, kind: Kind, id: &str, wait: &WaitArgs, out: &Output) -> Outcome {
    let path = path(kind, id)?;
    let first = if wait.wait {
        follow(ctx, kind, id, &path, wait, false).await?
    } else {
        ctx.call(ApiRequest::get(path.as_str())).await?
    };
    finish(ctx, kind, id, &path, first, wait.wait, out).await
}

async fn start(ctx: &Ctx, kind: Kind, body: &Value, wait: &WaitArgs, out: &Output) -> Outcome {
    let started = ctx.call(ApiRequest::post(kind.base, body)).await?;
    let Some(id) = started
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        out.json(&started)?;
        return Ok(ExitCode::SUCCESS);
    };
    if !wait.wait && !ctx.in_process() {
        out.json(&json!({ "success": true, "data": {
            "jobId": id, "url": started.get("url"), "status": "processing" } }))?;
        eprintln!("Check status: ferrocrawl {} {id}", kind.command);
        return Ok(ExitCode::SUCCESS);
    }
    eprintln!("Job ID: {id}");
    let path = path(kind, &id)?;
    match follow(ctx, kind, &id, &path, wait, ctx.in_process()).await {
        Ok(last) => finish(ctx, kind, &id, &path, last, true, out).await,
        Err(failure) => {
            // Without a server, a job left behind would come back to life in some later command.
            if ctx.in_process()
                && let Err(e) = ctx.api.json(ApiRequest::delete(path.as_str())).await
            {
                eprintln!("note: cancelling the job failed: {e}");
            }
            Err(failure)
        }
    }
}

/// Poll a job until it ends. `cancels`: whether the caller cancels it when this fails.
pub async fn follow(
    ctx: &Ctx,
    kind: Kind,
    id: &str,
    path: &str,
    wait: &WaitArgs,
    cancels: bool,
) -> Result<Value, Failure> {
    let show = wait.progress || ctx.in_process();
    let deadline = wait.timeout.map(|limit| Instant::now() + limit);
    let mut shown = String::new();
    loop {
        let mut pause = wait.poll_interval;
        match ctx.call(ApiRequest::get(path)).await {
            Ok(status) => {
                let text = |key: &str| status.get(key).map(ToString::to_string).unwrap_or_default();
                let state = status
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let line = if status.get("total").is_some() {
                    format!("{}/{} pages ({state})", text("completed"), text("total"))
                } else {
                    state.to_string()
                };
                if show && line != shown {
                    eprintln!("Progress: {line}");
                    shown = line;
                }
                if TERMINAL.contains(&state) {
                    return Ok(status);
                }
            }
            Err(Failure::Api(e)) if e.status == Some(429) => {
                let asked = e.retry_after.unwrap_or(Duration::from_secs(10));
                pause = pause.max(asked).min(Duration::from_secs(60));
            }
            Err(e) => return Err(e),
        }
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let more = if cancels {
                    "The job was cancelled.".to_string()
                } else {
                    format!(
                        "Go on waiting with: ferrocrawl {} {id} --wait",
                        kind.command
                    )
                };
                return Err(Failure::Api(Box::new(ApiFailure {
                    status: None,
                    code: Some("CLI_TIMEOUT".into()),
                    message: format!("{} did not finish in time. {more}", kind.noun),
                    retry_after: None,
                    body: None,
                })));
            }
            pause = pause.min(left);
        }
        tokio::select! {
            () = ctx.stop.cancelled() => return Err(Failure::Interrupted),
            () = tokio::time::sleep(pause) => {}
        }
    }
}

async fn finish(
    ctx: &Ctx,
    kind: Kind,
    id: &str,
    path: &str,
    first: Value,
    waited: bool,
    out: &Output,
) -> Outcome {
    let all = tokio::select! {
        () = ctx.stop.cancelled() => return Err(Failure::Interrupted),
        all = collect_pages(ctx.api.as_ref(), None, path, id, first) => all?,
    };
    out.json(&all)?;
    let state = all
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if waited && matches!(state, "failed" | "cancelled") {
        eprintln!("error: {} {state}", kind.noun);
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Crawl {
        #[command(flatten)]
        args: CrawlArgs,
    }

    #[derive(clap::Parser)]
    struct Batch {
        #[command(flatten)]
        args: BatchArgs,
    }

    #[test]
    fn crawl_flags_become_the_rest_body() {
        let parsed = Crawl::try_parse_from([
            "x",
            "https://x.test",
            "--limit",
            "5",
            "--max-depth",
            "2",
            "--include-paths",
            "/a,/b",
            "--exclude-paths",
            "/c",
            "--sitemap",
            "skip",
            "--crawl-entire-domain",
            "--delay",
            "1500",
            "--max-concurrency",
            "3",
            "--scrape-options",
            "{\"formats\":[\"links\"]}",
            "--webhook",
            "https://h.test",
        ])
        .unwrap();
        assert_eq!(
            crawl_body(&parsed.args, "https://x.test").unwrap(),
            json!({"url": "https://x.test", "limit": 5, "maxDiscoveryDepth": 2, "excludePaths": ["/c"],
                "includePaths": ["/a", "/b"], "sitemap": "skip", "crawlEntireDomain": true, "delay": 1.5,
                "maxConcurrency": 3, "scrapeOptions": {"formats": ["links"]}, "webhook": "https://h.test"})
        );
        assert!(Crawl::try_parse_from(["x"]).is_err());
        assert!(Crawl::try_parse_from(["x", "u", "--delay", "0"]).is_err());
    }

    #[test]
    fn batch_flags_become_the_rest_body_and_win_over_scrape_options() {
        let parsed = Batch::try_parse_from([
            "x",
            "a",
            "--format",
            "markdown,json",
            "--prompt",
            "p",
            "--scrape-options",
            "{\"formats\":[\"html\"],\"mobile\":true}",
            "--ignore-invalid-urls",
        ])
        .unwrap();
        assert_eq!(
            batch_body(&parsed.args, &["a".into()]).unwrap(),
            json!({"formats": ["markdown", {"type": "json", "prompt": "p"}], "mobile": true,
                "urls": ["a"], "ignoreInvalidURLs": true})
        );
        let parsed = Batch::try_parse_from(["x", "a", "-f", "json"]).unwrap();
        assert!(batch_body(&parsed.args, &["a".into()]).is_err());
    }
}
