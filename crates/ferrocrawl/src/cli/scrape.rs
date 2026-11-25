//! `ferrocrawl scrape`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail};
use fc_mcp::api::ApiRequest;
use futures::StreamExt as _;
use serde_json::{Map, Value, json};

use super::{
    Ctx, Failure, Outcome, Output, distinct, interact, library, lists, put, write_contained,
    write_file,
};

/// Scrapes of one command that run at once.
pub const PARALLEL: usize = 5;
/// Directory for results of several URLs (the official CLI's name for it).
pub const DIRECTORY: &str = ".firecrawl";

#[derive(Debug, clap::Args)]
pub struct ScrapeArgs {
    /// URLs to scrape, optionally followed by a format name; or provider/capability addresses.
    /// Several URLs are saved to files in .firecrawl/ (or the `-o` directory).
    targets: Vec<String>,
    /// URL to scrape (alternative to the positional argument).
    #[arg(long, short = 'u')]
    url: Option<String>,
    #[command(flatten)]
    page: PageArgs,
    /// Print the REST response as JSON instead of the primary format.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
    /// Show request timing on stderr.
    #[arg(long)]
    timing: bool,
    /// Run a provider capability (repeatable): provider/capability, or a JSON call object.
    #[arg(long = "alexandria")]
    alexandria: Vec<String>,
    /// Input object for each provider call, in the same order.
    #[arg(long)]
    options: Vec<String>,
    /// Idempotency key of the provider calls.
    #[arg(long)]
    request_id: Option<String>,
    /// Also find provider tools for the page's domain.
    #[arg(long)]
    domain_tools: bool,
    /// Detail of found tools.
    #[arg(long, value_parser = ["compact", "summary", "full"])]
    tool_detail: Option<String>,
}

/// Options that shape how one page is scraped.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PageArgs {
    /// Output formats (repeatable, or comma-separated): markdown, html, rawHtml, links, images,
    /// screenshot, summary, changeTracking, json, attributes, branding.
    #[arg(long = "format", short = 'f', visible_alias = "formats")]
    pub formats: Vec<String>,
    /// Shortcut for --format html.
    #[arg(long, short = 'H')]
    pub html: bool,
    /// Shortcut for --format summary.
    #[arg(long, short = 'S')]
    pub summary: bool,
    /// Maximum PDF pages to parse (1-10000).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub max_pages: Option<u32>,
    /// Keep only the main content (the default).
    #[arg(long)]
    pub only_main_content: bool,
    /// Keep the whole page instead of only the main content.
    #[arg(long)]
    pub full_page: bool,
    /// Only keep elements matching these CSS selectors (repeatable, or comma-separated).
    #[arg(long = "include-tags", visible_alias = "include-tag")]
    pub include_tags: Vec<String>,
    /// Remove elements matching these CSS selectors (repeatable, or comma-separated).
    #[arg(long = "exclude-tags", visible_alias = "exclude-tag")]
    pub exclude_tags: Vec<String>,
    /// Wait this many milliseconds after load before reading the page (uses the browser).
    #[arg(long)]
    pub wait_for: Option<u64>,
    /// Take a screenshot of the visible page.
    #[arg(long)]
    pub screenshot: bool,
    /// Take a screenshot of the whole page.
    #[arg(long)]
    pub full_page_screenshot: bool,
    /// Engine: auto, http or browser.
    #[arg(long, default_value = "auto")]
    pub engine: String,
    /// Request timeout in milliseconds.
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Emulate a mobile client.
    #[arg(long)]
    pub mobile: bool,
    /// Redact PII from Markdown with the pattern-based (fast) mode.
    #[arg(long)]
    pub redact_pii: bool,
    /// Use cached content up to this age in milliseconds (0 = always fetch).
    #[arg(long)]
    pub max_age: Option<u64>,
    /// ISO country code for the request's location.
    #[arg(long)]
    pub country: Option<String>,
    /// Comma-separated language codes.
    #[arg(long)]
    pub languages: Option<String>,
    /// Ask a question about the page and print the answer.
    #[arg(long, short = 'Q')]
    pub query: Option<String>,
    /// Persistent browser profile.
    #[arg(long)]
    pub profile: Option<String>,
    /// Load the profile without saving changes to it.
    #[arg(long)]
    pub no_save_changes: bool,
    /// Only answer from the cache; never fetch.
    #[arg(long)]
    pub lockdown: bool,
    /// JSON schema for the json format.
    #[arg(long)]
    pub schema: Option<String>,
    /// File with the JSON schema for the json format.
    #[arg(long)]
    pub schema_file: Option<PathBuf>,
    /// JSON array of browser actions.
    #[arg(long)]
    pub actions: Option<String>,
    /// File with the JSON array of browser actions.
    #[arg(long)]
    pub actions_file: Option<PathBuf>,
    /// Proxy mode: auto, basic, enhanced, stealth.
    #[arg(long)]
    pub proxy: Option<String>,
}

impl PageArgs {
    /// The requested format names, in order.
    pub fn names(&self) -> anyhow::Result<Vec<String>> {
        let mut names = super::formats(&self.formats)?;
        for (on, name) in [(self.html, "html"), (self.summary, "summary")] {
            if on && !names.iter().any(|n| n == name) {
                names.push(name.into());
            }
        }
        Ok(names)
    }

    /// The REST scrape options.
    pub fn body(&self) -> anyhow::Result<Map<String, Value>> {
        let schema = super::json_arg(
            self.schema.as_deref(),
            self.schema_file.as_deref(),
            "schema",
        )?;
        let mut formats: Vec<Value> = self.names()?.into_iter().map(Value::String).collect();
        if let Some(schema) = schema {
            let object = json!({ "type": "json", "schema": schema });
            match formats.iter_mut().find(|f| **f == json!("json")) {
                Some(format) => *format = object,
                None => formats.push(object),
            }
        }
        if self.full_page_screenshot {
            formats.retain(|f| *f != json!("screenshot"));
            formats.push(json!({ "type": "screenshot", "fullPage": true }));
        } else if self.screenshot && !formats.contains(&json!("screenshot")) {
            formats.push(json!("screenshot"));
        }
        if let Some(question) = &self.query {
            formats.push(json!({ "type": "query", "prompt": question }));
        }
        let mut body = Map::new();
        if !formats.is_empty() {
            body.insert("formats".into(), Value::Array(formats));
        }
        put(
            &mut body,
            "onlyMainContent",
            super::main_content(self.only_main_content, self.full_page)?,
        );
        for (key, tags) in [
            ("includeTags", &self.include_tags),
            ("excludeTags", &self.exclude_tags),
        ] {
            let tags = lists(tags);
            if !tags.is_empty() {
                body.insert(key.into(), json!(tags));
            }
        }
        put(&mut body, "waitFor", self.wait_for);
        put(&mut body, "timeout", self.timeout);
        put(&mut body, "maxAge", self.max_age);
        if let Some(pages) = self.max_pages {
            body.insert(
                "parsers".into(),
                json!([{ "type": "pdf", "maxPages": pages }]),
            );
        }
        if self.country.is_some() || self.languages.is_some() {
            let mut location = Map::new();
            put(&mut location, "country", self.country.clone());
            put(
                &mut location,
                "languages",
                self.languages.as_deref().map(|l| json!(super::list(l))),
            );
            body.insert("location".into(), Value::Object(location));
        }
        if let Some(name) = &self.profile {
            body.insert(
                "profile".into(),
                json!({ "name": name, "saveChanges": !self.no_save_changes }),
            );
        }
        put(
            &mut body,
            "actions",
            super::json_arg(
                self.actions.as_deref(),
                self.actions_file.as_deref(),
                "actions",
            )?,
        );
        put(&mut body, "proxy", self.proxy.clone());
        if self.mobile {
            body.insert("mobile".into(), json!(true));
        }
        if self.lockdown {
            body.insert("lockdown".into(), json!(true));
        }
        if self.redact_pii {
            body.insert("redactPII".into(), json!({ "mode": "fast" }));
        }
        // A ferrocrawl extension, sent only when asked for: other servers don't know it.
        if self.engine != "auto" {
            body.insert("x-engine".into(), json!(self.engine));
        }
        Ok(body)
    }
}

/// What the positional arguments name.
#[derive(Debug, PartialEq)]
enum Target {
    Url(String),
    Capability(String),
    Format(String),
}

fn classify(raw: &str) -> anyhow::Result<Target> {
    if let Ok(names) = super::formats(&[raw.to_string()])
        && let [name] = names.as_slice()
    {
        return Ok(Target::Format(name.clone()));
    }
    if raw.contains("://") {
        return Ok(Target::Url(raw.into()));
    }
    let first = raw.split(['/', '?', ':']).next().unwrap_or_default();
    let is_host = first.contains('.') || first == "localhost" || raw.starts_with('[');
    if is_host {
        return Ok(Target::Url(format!("https://{raw}")));
    }
    let parts: Vec<&str> = raw.split('/').collect();
    let word = |p: &&str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_~.-".contains(c))
    };
    if parts.len() >= 2 && parts.iter().all(word) {
        return Ok(Target::Capability(raw.into()));
    }
    // Let the API say what is wrong with a URL that has no host.
    if parts.len() == 1 && raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("`{raw}` needs a URL or provider/capability; for a website use its full address");
    }
    Ok(Target::Url(raw.into()))
}

pub async fn run(ctx: &Ctx, mut args: ScrapeArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, &mut args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: &mut ScrapeArgs) -> Outcome {
    let (mut urls, mut capabilities) = (Vec::new(), args.alexandria.clone());
    for raw in args.targets.iter().chain(args.url.iter()) {
        match classify(raw)? {
            Target::Url(url) => {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
            Target::Capability(address) => capabilities.push(address),
            Target::Format(name) => args.page.formats.push(name),
        }
    }
    if !capabilities.is_empty() {
        if !urls.is_empty() {
            return Err(anyhow!("provider calls and URLs can't be combined").into());
        }
        let calls = library::calls(&capabilities, &args.options)?;
        let answer = library::send(ctx, calls, args.request_id.as_deref()).await?;
        args.out.json(&answer)?;
        return Ok(ExitCode::SUCCESS);
    }
    if !args.options.is_empty() || args.request_id.is_some() {
        return Err(anyhow!("--options and --request-id need a provider/capability").into());
    }
    let mut body = args.page.body()?;
    if args.domain_tools {
        body.insert("domainTools".into(), json!(true));
    }
    put(&mut body, "toolDetail", args.tool_detail.clone());
    match urls.as_slice() {
        [] => Err(anyhow!("provide a URL, such as `ferrocrawl scrape https://example.com`").into()),
        [url] => one(ctx, args, url, body).await,
        many => several(ctx, args, many, &body).await,
    }
}

async fn fetch(ctx: &Ctx, url: &str, body: &Map<String, Value>) -> Result<Value, Failure> {
    let mut body = body.clone();
    body.insert("url".into(), json!(url));
    ctx.call(ApiRequest::post("/v2/scrape", &Value::Object(body)))
        .await
}

async fn one(ctx: &Ctx, args: &ScrapeArgs, url: &str, body: Map<String, Value>) -> Outcome {
    let started = Instant::now();
    let at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let result = fetch(ctx, url, &body).await;
    if args.timing {
        let timing = json!({
            "url": url, "requestTime": at,
            "duration": format!("{}ms", started.elapsed().as_millis()),
            "status": if result.is_ok() { "success" } else { "error" },
        });
        eprintln!("Timing: {timing:#}");
    }
    let response = result?;
    let document = response.get("data").unwrap_or(&response);
    if let Some(warning) = document.get("warning").and_then(Value::as_str) {
        eprintln!("warning: {warning}");
    }
    if let Some(id) = document
        .pointer("/metadata/scrapeId")
        .and_then(Value::as_str)
    {
        eprintln!("Scrape ID: {id}");
        interact::remember(id, url);
    }
    if args.json {
        // Both spellings of "I want JSON" print the REST response; --json has always been pretty.
        let text = serde_json::to_string_pretty(&response)?;
        args.out.write(&text)?;
    } else if args.out.wants_json() {
        args.out.json(&response)?;
    } else {
        args.out.write(&readable(
            document,
            &args.page.names()?,
            &args.page,
            &args.out,
        ))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// One text format prints as it is; anything else prints as JSON.
pub fn readable(document: &Value, names: &[String], page: &PageArgs, out: &Output) -> String {
    if page.query.is_some()
        && let Some(answer) = document.get("answer").and_then(Value::as_str)
    {
        return answer.to_string();
    }
    let mut names = names.to_vec();
    if (page.screenshot || page.full_page_screenshot) && !names.iter().any(|n| n == "screenshot") {
        names.push("screenshot".into());
    }
    if page.schema.is_some() || page.schema_file.is_some() {
        names.retain(|n| n != "json");
        names.push("json".into());
    }
    if names.is_empty() {
        names.push("markdown".into());
    }
    if let [name] = names.as_slice() {
        match document.get(name) {
            Some(Value::String(text)) => return text.clone(),
            Some(Value::Array(items)) if matches!(name.as_str(), "links" | "images") => {
                return items
                    .iter()
                    .map(|i| i.as_str().map_or_else(|| i.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            Some(other) => return out.render(other),
            None => return String::new(),
        }
    }
    let mut picked = Map::new();
    for name in &names {
        if let Some(value) = document.get(name) {
            picked.insert(name.clone(), value.clone());
        }
    }
    if let Some(metadata) = document.get("metadata") {
        picked.insert("metadata".into(), metadata.clone());
    }
    out.render(&Value::Object(picked))
}

async fn several(
    ctx: &Ctx,
    args: &ScrapeArgs,
    urls: &[String],
    body: &Map<String, Value>,
) -> Outcome {
    let own = args.out.output.clone();
    let write = match own {
        Some(_) => write_file,
        None => write_contained,
    };
    let dir = own.unwrap_or_else(|| DIRECTORY.into());
    let files = distinct(urls.iter().map(|url| dir.join(file_name(url))));
    let total = urls.len();
    eprintln!("Scraping {total} URLs...");
    let mut results = futures::stream::iter(urls.iter().zip(&files))
        .map(|(url, file)| async move { (url, file, fetch(ctx, url, body).await) })
        .buffer_unordered(PARALLEL);
    let (mut done, mut failed) = (0, 0);
    while let Some((url, file, result)) = results.next().await {
        done += 1;
        match result {
            Ok(response) => {
                let document = response.get("data").unwrap_or(&response);
                let content = match document.get("markdown").and_then(Value::as_str) {
                    Some(markdown) => markdown.to_string(),
                    None => document.to_string(),
                };
                match write(file, content.as_bytes()) {
                    Ok(()) => eprintln!("[{done}/{total}] Saved: {}", file.display()),
                    Err(e) => {
                        failed += 1;
                        eprintln!("[{done}/{total}] Error: {url} - {e:#}");
                    }
                }
            }
            Err(Failure::Interrupted) => return Err(Failure::Interrupted),
            Err(Failure::Api(e)) => {
                failed += 1;
                eprintln!("[{done}/{total}] Error: {url} - {}", e.describe());
            }
            Err(Failure::Other(e)) => return Err(Failure::Other(e)),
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

/// A file name for a URL, always directly inside the target directory. URLs that differ only in
/// their query get different names.
fn file_name(url: &str) -> String {
    let parsed = url::Url::parse(url).ok();
    let name = match &parsed {
        Some(u) => {
            let host = u.host_str().unwrap_or("page").trim_start_matches("www.");
            let path = u.path().trim_matches('/').replace('/', "-");
            let query = u.query().map(|q| format!("-{q}")).unwrap_or_default();
            if path.is_empty() {
                format!("{host}{query}")
            } else {
                format!("{host}-{path}{query}")
            }
        }
        None => url.to_string(),
    };
    format!("{}.md", safe_name(&name))
}

/// Keep only characters that are safe in a file name on every platform.
pub fn safe_name(raw: &str) -> String {
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(180)
        .collect();
    let name = name.trim_start_matches('.');
    if name.is_empty() {
        "page".into()
    } else {
        name.to_string()
    }
}

/// Read a file of URLs, one per line; blank lines and `#` comments are ignored.
pub fn urls_file(path: &Path) -> anyhow::Result<Vec<String>> {
    Ok(std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_told_apart() {
        for (raw, want) in [
            ("https://x.test/a", Target::Url("https://x.test/a".into())),
            (
                "example.com/news",
                Target::Url("https://example.com/news".into()),
            ),
            (
                "localhost:3000",
                Target::Url("https://localhost:3000".into()),
            ),
            ("npm/package", Target::Capability("npm/package".into())),
            ("a/b/c", Target::Capability("a/b/c".into())),
            ("Markdown", Target::Format("markdown".into())),
        ] {
            assert_eq!(classify(raw).unwrap(), want, "{raw}");
        }
        assert!(classify("amazon").is_err());
    }

    #[test]
    fn flags_become_the_rest_body() {
        let page = PageArgs {
            formats: vec!["markdown,links".into()],
            full_page: true,
            include_tags: vec!["article".into(), "h1, h2".into()],
            schema: Some("{\"type\":\"object\"}".into()),
            full_page_screenshot: true,
            max_pages: Some(3),
            country: Some("DE".into()),
            languages: Some("de,en".into()),
            profile: Some("p".into()),
            no_save_changes: true,
            actions: Some("[{\"type\":\"wait\",\"milliseconds\":5}]".into()),
            engine: "browser".into(),
            ..PageArgs::default()
        };
        assert_eq!(
            Value::Object(page.body().unwrap()),
            json!({
                "formats": ["markdown", "links", {"type": "json", "schema": {"type": "object"}},
                    {"type": "screenshot", "fullPage": true}],
                "onlyMainContent": false, "includeTags": ["article", "h1", "h2"],
                "parsers": [{"type": "pdf", "maxPages": 3}],
                "location": {"country": "DE", "languages": ["de", "en"]},
                "profile": {"name": "p", "saveChanges": false},
                "actions": [{"type": "wait", "milliseconds": 5}], "x-engine": "browser"
            })
        );
        let plain = PageArgs {
            engine: "auto".into(),
            ..PageArgs::default()
        };
        assert!(plain.body().unwrap().is_empty());
    }

    #[test]
    fn output_is_raw_for_one_text_format_and_json_otherwise() {
        let document = json!({"markdown": "# Hi", "links": ["a", "b"], "metadata": {"title": "t"},
            "branding": {"x": 1}, "answer": "42"});
        let out = Output::default();
        let show = |names: &[&str], page: &PageArgs| {
            let names: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
            readable(&document, &names, page, &out)
        };
        let plain = PageArgs::default();
        assert_eq!(show(&[], &plain), "# Hi");
        assert_eq!(show(&["links"], &plain), "a\nb");
        assert_eq!(show(&["branding"], &plain), "{\"x\":1}");
        assert_eq!(
            show(&["markdown", "links"], &plain),
            "{\"markdown\":\"# Hi\",\"links\":[\"a\",\"b\"],\"metadata\":{\"title\":\"t\"}}"
        );
        let asked = PageArgs {
            query: Some("q".into()),
            ..PageArgs::default()
        };
        assert_eq!(show(&[], &asked), "42");
    }

    #[test]
    fn file_names_stay_inside_their_directory() {
        assert_eq!(file_name("https://www.x.test/a/b"), "x.test-a-b.md");
        assert_eq!(file_name("https://x.test/"), "x.test.md");
        assert_ne!(
            file_name("https://x.test/?p=1"),
            file_name("https://x.test/?p=2")
        );
        for evil in [
            "https://x.test/../../etc/passwd",
            "../../x",
            "https://x.test/%2e%2e%2fa",
        ] {
            let name = file_name(evil);
            assert!(!name.contains('/') && !name.starts_with('.'), "{name}");
        }
    }
}
