//! `ferrocrawl download`: map a site, then scrape its pages into nested directories.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, anyhow};
use fc_mcp::api::ApiRequest;
use futures::StreamExt as _;
use serde_json::{Map, Value, json};
use url::Url;

use super::scrape::{DIRECTORY, PARALLEL, PageArgs, readable, safe_name};
use super::{Ctx, Failure, Outcome, Output, distinct, list, put, write_contained};

#[derive(Debug, clap::Args)]
pub struct DownloadArgs {
    /// Site to download.
    url: String,
    /// Maximum number of pages.
    #[arg(long)]
    limit: Option<usize>,
    /// Download pages that match this text.
    #[arg(long)]
    search: Option<String>,
    /// Comma-separated paths to download, such as /docs,/blog.
    #[arg(long)]
    include_paths: Option<String>,
    /// Comma-separated paths to skip.
    #[arg(long)]
    exclude_paths: Option<String>,
    /// Include subdomains.
    #[arg(long)]
    allow_subdomains: bool,
    /// Don't ask before downloading.
    #[arg(long, short = 'y')]
    yes: bool,
    #[command(flatten)]
    page: PageArgs,
}

pub async fn run(ctx: &Ctx, args: DownloadArgs) -> (Outcome, bool) {
    (run_inner(ctx, &args).await, false)
}

/// Whether `path` is `prefix` or below it.
fn below(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_matches('/');
    path.trim_matches('/')
        .strip_prefix(prefix)
        .is_some_and(|rest| prefix.is_empty() || rest.is_empty() || rest.starts_with('/'))
}

fn wanted(url: &Url, include: &[String], exclude: &[String]) -> bool {
    let matches = |paths: &[String]| paths.iter().any(|p| below(url.path(), p));
    (include.is_empty() || matches(include)) && !matches(exclude)
}

/// Where a page goes. Every part is a safe name, so it is always inside `root`, and none can be
/// the name of a page's file.
fn location(root: &Path, url: &Url, extension: &str) -> PathBuf {
    let mut path = root.join(safe_name(url.host_str().unwrap_or("site")));
    let parts = url.path_segments().into_iter().flatten().chain(url.query());
    for part in parts.filter(|p| !p.is_empty()) {
        let mut name = safe_name(part);
        let file = name.to_ascii_lowercase();
        if file.starts_with("index") && file.ends_with(&format!(".{extension}")) {
            name.push('_');
        }
        path.push(name);
    }
    path.join(format!("index.{extension}"))
}

fn confirm(count: usize) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Err(anyhow!(
            "pass --yes to download {count} pages without asking"
        ));
    }
    eprint!("Download {count} pages? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

async fn pages(ctx: &Ctx, args: &DownloadArgs) -> Result<Vec<Url>, Failure> {
    let mut body = Map::new();
    body.insert("url".into(), json!(args.url));
    body.insert("includeSubdomains".into(), json!(args.allow_subdomains));
    put(&mut body, "search", args.search.clone());
    let found = ctx
        .call(ApiRequest::post("/v2/map", &Value::Object(body)))
        .await?;
    let [include, exclude] = [&args.include_paths, &args.exclude_paths]
        .map(|raw| raw.as_deref().map(list).unwrap_or_default());
    let mut urls: Vec<Url> = Vec::new();
    for link in found
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let raw = link.as_str().or_else(|| link.get("url")?.as_str());
        if let Some(url) = raw.and_then(|raw| Url::parse(raw).ok())
            && wanted(&url, &include, &exclude)
            && !urls.contains(&url)
        {
            urls.push(url);
        }
    }
    urls.truncate(args.limit.unwrap_or(usize::MAX));
    Ok(urls)
}

async fn run_inner(ctx: &Ctx, args: &DownloadArgs) -> Outcome {
    let body = args.page.body()?;
    let names = args.page.names()?;
    let extension = match names.as_slice() {
        [] => "md",
        [one] if matches!(one.as_str(), "markdown" | "summary") => "md",
        [one] if matches!(one.as_str(), "html" | "rawHtml") => "html",
        [one] if matches!(one.as_str(), "links" | "images") => "txt",
        _ => "json",
    };
    let urls = pages(ctx, args).await?;
    let total = urls.len();
    if total == 0 {
        return Err(anyhow!("no pages to download").into());
    }
    if !args.yes && !ctx.blocking(move || confirm(total)).await? {
        return Ok(ExitCode::FAILURE);
    }
    let (root, body) = (Path::new(DIRECTORY), &body);
    let files = distinct(urls.iter().map(|url| location(root, url, extension)));
    let mut results = futures::stream::iter(urls.iter().zip(&files))
        .map(|(url, file)| async move {
            let mut body = body.clone();
            body.insert("url".into(), json!(url.as_str()));
            let sent = ApiRequest::post("/v2/scrape", &Value::Object(body));
            (url, file, ctx.call(sent).await)
        })
        .buffer_unordered(PARALLEL);
    let (mut done, mut failed) = (0, 0);
    while let Some((url, file, result)) = results.next().await {
        done += 1;
        match result {
            Ok(response) => {
                let document = response.get("data").unwrap_or(&response);
                let content = readable(document, &names, &args.page, &Output::default());
                match write_contained(file, content.as_bytes()) {
                    Ok(()) => eprintln!("[{done}/{total}] Saved: {}", file.display()),
                    Err(e) => {
                        failed += 1;
                        eprintln!("[{done}/{total}] Error: {url} - {e:#}");
                    }
                }
            }
            Err(Failure::Api(e)) => {
                failed += 1;
                eprintln!("[{done}/{total}] Error: {url} - {}", e.describe());
            }
            Err(other) => return Err(other),
        }
    }
    eprintln!(
        "Completed: {}/{total} succeeded, {failed} failed",
        total - failed
    );
    Ok(if failed == total {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_filter_by_whole_segments() {
        let url = |p: &str| Url::parse(&format!("https://x.test{p}")).unwrap();
        let own = |s: &[&str]| s.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let docs = own(&["/docs"]);
        assert!(wanted(&url("/docs/a"), &docs, &[]) && wanted(&url("/docs"), &docs, &[]));
        assert!(!wanted(&url("/docsearch"), &docs, &[]));
        assert!(!wanted(&url("/docs/fr/a"), &docs, &own(&["docs/fr/"])));
        assert!(wanted(&url("/anything"), &[], &[]) && wanted(&url("/x"), &own(&["/"]), &[]));
    }

    #[test]
    fn files_stay_inside_the_directory() {
        let at = |raw: &str| location(Path::new("r"), &Url::parse(raw).unwrap(), "md");
        assert_eq!(at("https://x.test/"), Path::new("r/x.test/index.md"));
        assert_eq!(at("https://x.test/a/b"), Path::new("r/x.test/a/b/index.md"));
        assert_ne!(at("https://x.test/a?p=1"), at("https://x.test/a?p=2"));
        for evil in [
            "https://x.test/%2e%2e%2f%2e%2e/etc",
            "https://x.test/..%2f..%2fetc",
            "https://x.test/a?../../../etc",
        ] {
            let path = at(evil);
            assert!(
                path.starts_with("r/x.test")
                    && path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "{path:?}"
            );
        }
    }
}
