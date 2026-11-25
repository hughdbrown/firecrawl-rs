//! `ferrocrawl`: self-hosted, credit-free, Firecrawl-compatible scraping CLI and server.

mod config;
mod doctor;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fc_adblock::AdBlocker;
use fc_browser::{AutoBackend, BrowserBackend as _};
use fc_core::FcError;
use fc_core::config::Config;
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "ferrocrawl",
    version,
    about = "Self-hosted, credit-free, Firecrawl-compatible web scraping"
)]
struct Cli {
    /// Configuration file (default: $FERROCRAWL_CONFIG, then ./ferrocrawl.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Scrape one URL and print the result (Markdown by default).
    Scrape(ScrapeArgs),
    /// Discover URLs from a site, sitemaps and this principal's saved history.
    Map(MapArgs),
    /// Download the configured ad/cookie filter lists into the local cache.
    AdblockUpdate,
    /// Run the Firecrawl-compatible REST server.
    Serve,
    /// Check every component ferrocrawl depends on and report what is missing.
    Doctor,
}

#[derive(Debug, clap::Args)]
struct ScrapeArgs {
    /// URL to scrape.
    url: String,
    /// Output formats (repeatable): markdown, html, rawHtml, rawBase64, links, images.
    #[arg(long = "format", short = 'f')]
    formats: Vec<String>,
    /// Print the full Firecrawl-shaped JSON response instead of the primary format.
    #[arg(long)]
    json: bool,
    /// Write output to a file instead of stdout.
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,
    /// Keep the whole page instead of only the main content.
    #[arg(long)]
    full_page: bool,
    /// Only keep elements matching these CSS selectors (repeatable).
    #[arg(long = "include-tag")]
    include_tags: Vec<String>,
    /// Remove elements matching these CSS selectors (repeatable).
    #[arg(long = "exclude-tag")]
    exclude_tags: Vec<String>,
    /// Wait this many milliseconds after load before reading the page (uses the browser).
    #[arg(long)]
    wait_for: Option<u64>,
    /// Engine: auto, http or browser.
    #[arg(long, default_value = "auto")]
    engine: String,
    /// Request timeout in milliseconds.
    #[arg(long)]
    timeout: Option<u64>,
    /// Emulate a mobile client.
    #[arg(long)]
    mobile: bool,
    /// Redact PII from Markdown with the pattern-based (fast) mode.
    #[arg(long)]
    redact_pii: bool,
}

#[derive(Debug, clap::Args)]
struct MapArgs {
    url: String,
    #[arg(long)]
    search: Option<String>,
    #[arg(long, default_value = "include", value_parser = ["include", "skip", "only"])]
    sitemap: String,
    #[arg(long, default_value_t = 5000)]
    limit: usize,
    #[arg(long)]
    timeout: Option<u64>,
    #[arg(long)]
    ignore_cache: bool,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    include_subdomains: bool,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    ignore_query_parameters: bool,
    #[arg(long)]
    json: bool,
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,
}

async fn map(config: Config, args: MapArgs) -> Result<ExitCode> {
    let mut body = json!({
        "url": args.url, "search": args.search, "sitemap": args.sitemap,
        "limit": args.limit, "ignoreCache": args.ignore_cache,
        "includeSubdomains": args.include_subdomains, "ignoreQueryParameters": args.ignore_query_parameters,
    });
    if let Some(timeout) = args.timeout {
        body["timeout"] = json!(timeout);
    }
    let request = match fc_wire::parse_map_request(&body) {
        Ok(request) => request,
        Err(e) => return Ok(report_error(&e, args.json)),
    };
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup))?;
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(24 * 3600));
    let clock = Arc::new(fc_core::SystemClock);
    let store = fc_store::Store::open(&config.storage.database_url).await?;
    let history = fc_crawl::past_urls::StoredPastUrls::new(
        store,
        clock,
        Duration::from_secs(config.storage.past_url_retention_hours.saturating_mul(3600)),
        config.budgets.max_frontier_urls,
    );
    let mut mapper =
        fc_crawl::Mapper::new(fetcher.clone(), robots, &config).with_past_urls(Arc::new(history));
    if config.search.map_supplement {
        let engine = search_engine(&config, &fetcher)?;
        mapper = mapper.with_supplement(Arc::new(fc_server::SearchMapSupplement::new(
            engine, &config,
        )));
    }
    let outcome = match mapper
        .map(
            &fc_core::PrincipalId::local(),
            &request,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(e) => return Ok(report_error(&e, args.json)),
    };
    let output = if args.json {
        serde_json::to_string_pretty(
            &json!({"success": true, "links": outcome.links.iter().map(fc_crawl::MapLink::to_json).collect::<Vec<_>>()}),
        )?
    } else {
        outcome
            .links
            .iter()
            .map(|link| link.url.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    if let Some(path) = args.output {
        std::fs::write(&path, format!("{output}\n"))
            .with_context(|| format!("writing {}", path.display()))?;
    } else {
        println!("{output}");
    }
    Ok(ExitCode::SUCCESS)
}

fn search_engine(config: &Config, fetcher: &TargetFetcher) -> Result<fc_search::SearchEngine> {
    let clock = Arc::new(fc_core::SystemClock);
    fc_search::SearchEngine::from_config(config, fetcher, clock).map_err(anyhow::Error::from)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("FERROCRAWL_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: starting the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let config = config::load(cli.config.as_deref())?;
    match cli.command {
        Command::Scrape(args) => scrape(config, args).await,
        Command::Map(args) => map(config, args).await,
        Command::AdblockUpdate => adblock_update(&config).await,
        Command::Serve => serve(config).await,
        Command::Doctor => doctor::run(config).await,
    }
}

fn adblock_dir(config: &Config) -> PathBuf {
    Path::new(&config.storage.blob_dir)
        .parent()
        .unwrap_or(Path::new("."))
        .join("adblock")
}

fn load_adblock(config: &Config) -> Option<Arc<AdBlocker>> {
    let dir = adblock_dir(config);
    let lists: Vec<String> = config
        .adblock
        .lists
        .iter()
        .filter_map(|name| {
            std::fs::read_to_string(dir.join(format!("{}.txt", sanitize(name)))).ok()
        })
        .collect();
    if lists.is_empty() {
        tracing::debug!(
            "no cached filter lists in {}; run `ferrocrawl adblock-update`",
            dir.display()
        );
        return None;
    }
    Some(Arc::new(AdBlocker::from_lists(&lists)))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

async fn adblock_update(config: &Config) -> Result<ExitCode> {
    let dir = adblock_dir(config);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .user_agent(config.fetch.user_agent.clone())
        .build()?;
    for name in &config.adblock.lists {
        let Some(url) = fc_adblock::list_url(name) else {
            eprintln!("skipping unknown list `{name}`");
            continue;
        };
        let text = client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let path = dir.join(format!("{}.txt", sanitize(name)));
        std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
        println!(
            "{name}: {} lines → {}",
            text.lines().count(),
            path.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn scrape_body(args: &ScrapeArgs) -> Value {
    let mut body = json!({
        "url": args.url,
        "onlyMainContent": !args.full_page,
        "x-engine": args.engine,
        "mobile": args.mobile,
    });
    if !args.formats.is_empty() {
        body["formats"] = json!(args.formats);
    }
    if !args.include_tags.is_empty() {
        body["includeTags"] = json!(args.include_tags);
    }
    if !args.exclude_tags.is_empty() {
        body["excludeTags"] = json!(args.exclude_tags);
    }
    if let Some(t) = args.timeout {
        body["timeout"] = json!(t);
    }
    if let Some(w) = args.wait_for {
        body["waitFor"] = json!(w);
    }
    if args.redact_pii {
        body["redactPII"] = json!({"mode": "fast"});
    }
    body
}

async fn scrape(config: Config, args: ScrapeArgs) -> Result<ExitCode> {
    let request = match fc_wire::parse_scrape_request(&scrape_body(&args)) {
        Ok(r) => r,
        Err(e) => return Ok(report_error(&e, args.json)),
    };
    let fetcher =
        TargetFetcher::new(&config, Arc::new(SystemLookup)).map_err(anyhow::Error::from)?;
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(24 * 3600));
    let adblock = load_adblock(&config);
    let config = Arc::new(config);
    let browser = Arc::new(AutoBackend::new(config.clone(), adblock.clone()));
    let scraper = Scraper::new(config, fetcher, robots, adblock).with_browser(browser.clone());
    let result = scraper.scrape(&request, &CancellationToken::new()).await;
    // Stop the isolated browser (if one was started) before reporting.
    browser.shutdown().await;
    let doc = match result {
        Ok(d) => d,
        Err(e) => return Ok(report_error(&e, args.json)),
    };
    let output = if args.json {
        serde_json::to_string_pretty(&fc_wire::scrape_response(&doc))?
    } else {
        let primary = request
            .options
            .formats
            .first()
            .map(fc_core::scrape::Format::name)
            .unwrap_or("markdown");
        let wire = fc_wire::document_to_wire(&doc);
        match wire.get(primary) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => serde_json::to_string_pretty(other)?,
            None => String::new(),
        }
    };
    for warning in &doc.warnings {
        eprintln!("warning: {warning}");
    }
    match &args.output {
        Some(path) => {
            std::fs::write(path, output).with_context(|| format!("writing {}", path.display()))?
        }
        None => println!("{output}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn report_error(err: &FcError, json_output: bool) -> ExitCode {
    if json_output {
        println!("{}", fc_wire::error_body(err));
    } else {
        eprintln!("error [{}]: {}", err.code.as_str(), err.message);
    }
    ExitCode::FAILURE
}

async fn serve(config: Config) -> Result<ExitCode> {
    let fetcher =
        TargetFetcher::new(&config, Arc::new(SystemLookup)).map_err(anyhow::Error::from)?;
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(24 * 3600));
    let adblock = load_adblock(&config);
    let store = fc_store::Store::open(&config.storage.database_url)
        .await
        .with_context(|| format!("opening database {}", config.storage.database_url))?;
    let config = Arc::new(config);
    let browser = Arc::new(AutoBackend::new(config.clone(), adblock.clone()));
    let scraper =
        Scraper::new(config.clone(), fetcher, robots, adblock).with_browser(browser.clone());
    let state = fc_server::AppState::new(
        config.clone(),
        scraper,
        store.clone(),
        Arc::new(fc_core::SystemClock),
    );
    let engine = search_engine(&config, &state.scraper.fetcher())?;
    let state = state.with_search(engine);

    let webhooks =
        fc_net::WebhookClient::new(&config, Arc::new(SystemLookup)).map_err(anyhow::Error::from)?;

    let public = tokio::net::TcpListener::bind(config.server.bind)
        .await
        .with_context(|| format!("binding {}", config.server.bind))?;
    let admin = tokio::net::TcpListener::bind(config.server.admin_bind)
        .await
        .with_context(|| format!("binding admin listener {}", config.server.admin_bind))?;
    eprintln!(
        "ferrocrawl listening on http://{} (admin http://{}), profile {:?}, auth {}",
        public.local_addr()?,
        admin.local_addr()?,
        config.security.profile,
        if state.auth.is_open() { "off" } else { "on" }
    );

    let shutdown = state.shutdown.clone();
    let signal = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal.cancel();
    });
    // Hourly retention sweep.
    let sweeper = shutdown.clone();
    let artifacts = state.artifacts.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tokio::select! {
                () = sweeper.cancelled() => break,
                _ = tick.tick() => {
                    if let Err(e) = store.purge_expired(fc_core::Clock::now_utc(&fc_core::SystemClock)).await {
                        tracing::warn!(error = %e, "retention sweep failed");
                    }
                    if store.purge_expired_urls(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                        tracing::warn!("URL history retention sweep failed");
                    }
                    if store.purge_expired_cache(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                        tracing::warn!("source cache retention sweep failed");
                    }
                    if store.purge_expired_search(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                        tracing::warn!("search retention sweep failed");
                    }
                    if store.purge_expired_jobs(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                        tracing::warn!("job retention sweep failed");
                    }
                    artifacts.purge_expired().await;
                }
            }
        }
    });

    let (jobs, jobs_shutdown) = (state.jobs.clone(), shutdown.clone());
    let jobs_task = tokio::spawn(async move { jobs.run(webhooks, jobs_shutdown).await });

    let admin_shutdown = shutdown.clone();
    let admin_task = tokio::spawn(
        axum::serve(admin, fc_server::admin_router(state.clone()))
            .with_graceful_shutdown(async move { admin_shutdown.cancelled().await })
            .into_future(),
    );
    axum::serve(public, fc_server::router(state))
        .with_graceful_shutdown(async move { shutdown.cancelled().await })
        .await
        .context("serving")?;
    let _ = admin_task.await;
    // Running jobs stop and go back to the queue before the browser goes away.
    let _ = jobs_task.await;
    browser.shutdown().await;
    Ok(ExitCode::SUCCESS)
}
