//! `ferrocrawl`: self-hosted, credit-free, Firecrawl-compatible scraping CLI and server.

mod backend;
mod cli;
mod config;
mod doctor;
mod engine;
mod interact;
mod mcp;
mod media_docs;
mod service;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::DataHome;
use fc_core::config::Config;

#[derive(Debug, Parser)]
#[command(
    name = "ferrocrawl",
    version,
    about = "Self-hosted, credit-free, Firecrawl-compatible web scraping"
)]
struct Cli {
    /// Configuration file (default: $FERROCRAWL_CONFIG, then ./ferrocrawl.toml for `serve`, `doctor`,
    /// `adblock-update` and `approve-zdr`, then ~/.config/ferrocrawl/ferrocrawl.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Use this server instead of running the API in this process.
    #[arg(
        long,
        global = true,
        env = "FERROCRAWL_API_URL",
        hide_env_values = true
    )]
    api_url: Option<String>,
    /// API key for --api-url.
    #[arg(
        long,
        short = 'k',
        global = true,
        env = "FERROCRAWL_API_KEY",
        hide_env_values = true
    )]
    api_key: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Scrape URLs and print the result (Markdown by default).
    Scrape(Box<cli::scrape::ScrapeArgs>),
    /// Search the web.
    Search(cli::search::SearchArgs),
    /// Discover URLs from a site, sitemaps and this principal's saved history.
    Map(cli::map::MapArgs),
    /// Crawl a site, or show or cancel a crawl.
    Crawl(Box<cli::jobs::CrawlArgs>),
    /// Scrape a list of URLs as one job.
    BatchScrape(Box<cli::jobs::BatchArgs>),
    /// Download a site into .firecrawl/.
    Download(Box<cli::download::DownloadArgs>),
    /// Parse a local document.
    Parse(cli::parse::ParseArgs),
    /// Continue a scraped page with prompts or code.
    Interact(cli::interact::InteractArgs),
    /// Run a research agent.
    Agent(cli::agent::AgentArgs),
    /// Watch pages for changes.
    Monitor(cli::monitor::MonitorArgs),
    /// Search developer sources.
    Developer(cli::index::DeveloperArgs),
    /// Search government sources.
    Gov(cli::index::GovArgs),
    /// Search research papers and proteins.
    Research {
        #[command(subcommand)]
        command: cli::index::ResearchCommand,
    },
    /// Rate a finished search, scrape, parse or map.
    Feedback(cli::feedback::FeedbackArgs),
    /// Rate a finished search.
    SearchFeedback(cli::feedback::SearchFeedbackArgs),
    /// Show usage.
    CreditUsage(cli::usage::UsageArgs),
    /// The official CLI's experimental commands.
    #[command(hide = true)]
    X {
        #[command(subcommand)]
        command: Experimental,
    },
    /// Run the MCP server (stdio by default).
    Mcp(mcp::McpArgs),
    /// Run the Firecrawl-compatible REST server.
    Serve,
    /// Check every component ferrocrawl depends on and report what is missing.
    Doctor,
    /// Download the configured ad/cookie filter lists into the local cache.
    AdblockUpdate,
    /// Run the server in the background: start, stop, restart, status, logs, enable, disable.
    Service(service::ServiceArgs),
    /// Re-assert zero-data-retention approval of the configured LLM endpoints after their
    /// `base_url` or `model` changed. Restart a running server afterwards.
    ApproveZdr {
        /// Only this endpoint, e.g. `llm` or `llm.agent_models.spark-2` (default: every
        /// endpoint with `zdr_safe = true`).
        endpoint: Option<String>,
    },
    /// Parse one document from stdin (internal; run by the server in a resource-limited process).
    #[command(hide = true)]
    ParseWorker,
}

#[derive(Debug, Subcommand)]
enum Experimental {
    /// Download a site into .firecrawl/.
    Download(Box<cli::download::DownloadArgs>),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if matches!(cli.command, Command::ParseWorker) {
        // Before the runtime and logging: the worker starts without the runtime's open descriptors.
        return media_docs::parse_worker();
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(service::log_filter(&cli))
        .init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: starting the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    };
    // A blocked read of stdin must not keep a stopped `mcp` alive.
    runtime.shutdown_timeout(Duration::from_secs(1));
    code
}

async fn run(cli: Cli) -> Result<ExitCode> {
    if let Command::Service(args) = cli.command {
        return service::run(cli.config.as_deref(), args).await;
    }
    let home = match cli.command {
        Command::Serve | Command::Doctor | Command::AdblockUpdate | Command::ApproveZdr { .. } => {
            DataHome::Server
        }
        _ => DataHome::User,
    };
    let config = config::load(cli.config.as_deref(), home)?;
    engine::private_parent(&config.storage.database_url);
    match cli.command {
        Command::Serve => serve(config).await,
        Command::Doctor => doctor::run(config).await,
        Command::AdblockUpdate => adblock_update(&config).await,
        Command::ApproveZdr { endpoint } => approve_zdr(&config, endpoint.as_deref()).await,
        Command::Mcp(args) => mcp::run(config, args, cli.api_url, cli.api_key).await,
        Command::Service(args) => service::run(cli.config.as_deref(), args).await,
        command => {
            let ctx = cli::Ctx::open(config, cli.api_url.as_deref(), cli.api_key).await?;
            let (outcome, as_json) = client(&ctx, command).await;
            ctx.close().await;
            Ok(outcome.unwrap_or_else(|failure| cli::report(failure, as_json)))
        }
    }
}

async fn approve_zdr(config: &Config, endpoint: Option<&str>) -> Result<ExitCode> {
    let store = fc_store::Store::open(&config.storage.database_url)
        .await
        .with_context(|| format!("opening database {}", config.storage.database_url))?;
    match fc_server::reassert_zdr(config, &store, endpoint).await {
        Ok(reports) => {
            for report in &reports {
                println!("{}", fc_server::describe_zdr(report));
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            eprintln!("error [{}]: {}", e.code.as_str(), e.message);
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Run a command that only uses the REST API. Returns whether failures are printed as JSON.
async fn client(ctx: &cli::Ctx, command: Command) -> (cli::Outcome, bool) {
    match command {
        Command::Scrape(args) => cli::scrape::run(ctx, *args).await,
        Command::Search(args) => cli::search::run(ctx, args).await,
        Command::Map(args) => cli::map::run(ctx, args).await,
        Command::Crawl(args) => cli::jobs::crawl(ctx, *args).await,
        Command::BatchScrape(args) => cli::jobs::batch(ctx, *args).await,
        Command::Download(args)
        | Command::X {
            command: Experimental::Download(args),
        } => cli::download::run(ctx, *args).await,
        Command::Parse(args) => cli::parse::run(ctx, args).await,
        Command::Interact(args) => cli::interact::run(ctx, args).await,
        Command::Agent(args) => cli::agent::run(ctx, args).await,
        Command::Monitor(args) => cli::monitor::run(ctx, args).await,
        Command::Developer(args) => cli::index::developer(ctx, args).await,
        Command::Gov(args) => cli::index::gov(ctx, args).await,
        Command::Research { command } => cli::index::research(ctx, command).await,
        Command::Feedback(args) => cli::feedback::run(ctx, args).await,
        Command::SearchFeedback(args) => cli::feedback::search(ctx, args).await,
        Command::CreditUsage(args) => cli::usage::run(ctx, args).await,
        Command::Mcp(_)
        | Command::Serve
        | Command::Doctor
        | Command::AdblockUpdate
        | Command::ApproveZdr { .. }
        | Command::Service(_)
        | Command::ParseWorker => (Ok(ExitCode::SUCCESS), false),
    }
}

async fn adblock_update(config: &Config) -> Result<ExitCode> {
    let dir = engine::adblock_dir(config);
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
        let path = dir.join(format!("{}.txt", engine::list_file(name)));
        std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
        println!(
            "{name}: {} lines → {}",
            text.lines().count(),
            path.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn serve(config: Config) -> Result<ExitCode> {
    let engine = engine::Engine::build(config, true).await?;
    let (config, state) = (engine.config.clone(), engine.state.clone());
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

    let shutdown = engine.shutdown();
    let (stop, signal) = (mcp::stop_signal()?, shutdown.clone());
    tokio::spawn(async move {
        stop.cancelled().await;
        service::stopping();
        signal.cancel();
    });
    let sweeper = engine.spawn_sweeper();
    let jobs = engine.spawn_jobs()?;
    let interact = engine.spawn_interact();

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
    let _ = sweeper.await;
    // Running jobs stop and go back to the queue before the browser goes away.
    let _ = jobs.await;
    let _ = interact.await;
    engine.stop_browser().await;
    Ok(ExitCode::SUCCESS)
}
