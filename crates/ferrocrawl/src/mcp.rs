//! `ferrocrawl mcp`: the MCP server over stdio or streamable HTTP.
//!
//! By default it needs no running server: the tools drive the API inside this process. With
//! `--api-url` it is a client of that server instead. Nothing is detected automatically, so the
//! same command always does the same thing. Several processes (other `mcp` sessions, a `serve`)
//! may use one database at once: jobs are claimed under leases.

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use fc_core::config::Config;
use fc_mcp::api::ApiBackend;
use fc_mcp::http::{HttpSettings, router};
use fc_mcp::{McpServer, McpSettings, ToolSettings};
use tokio_util::sync::CancellationToken;

use crate::backend::{HttpApi, InProcessApi};

/// MCP endpoint path of the HTTP transport.
pub const PATH: &str = "/mcp";
/// How long open connections get to finish when the server stops.
const GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Transport {
    /// One JSON message per line on stdin and stdout.
    Stdio,
    /// Streamable HTTP on `mcp.bind`.
    Http,
}

#[derive(Debug, clap::Args)]
pub struct McpArgs {
    /// Transport to serve.
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,
    /// Address for the HTTP transport (default: `mcp.bind`).
    #[arg(long)]
    bind: Option<std::net::SocketAddr>,
    /// List every tool, also those whose endpoint this build does not serve.
    #[arg(long)]
    all_tools: bool,
    /// Put before every tool name (default: `mcp.tool_prefix`).
    #[arg(long)]
    tool_prefix: Option<String>,
    /// Print the tools that would be listed, as JSON, and exit.
    #[arg(long)]
    list_tools: bool,
}

fn settings(config: &Config, args: &McpArgs) -> McpSettings {
    McpSettings {
        tools: ToolSettings {
            prefix: config.mcp.tool_prefix.clone(),
            hide_unavailable: config.mcp.hide_unavailable && !args.all_tools,
            local_files: args.transport == Transport::Stdio,
            ..ToolSettings::default()
        },
        max_concurrent_calls: config.mcp.max_concurrent_calls,
        max_message_bytes: config.mcp.max_message_bytes,
    }
}

/// A token that fires on Ctrl-C or SIGTERM.
pub fn stop_signal() -> Result<CancellationToken> {
    let stop = CancellationToken::new();
    let fired = stop.clone();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the SIGTERM handler")?;
    tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        fired.cancel();
    });
    Ok(stop)
}

pub async fn run(
    mut config: Config,
    args: McpArgs,
    api_url: Option<String>,
    api_key: Option<String>,
) -> Result<ExitCode> {
    if let Some(prefix) = &args.tool_prefix {
        config.mcp.tool_prefix.clone_from(prefix);
    }
    if let Some(bind) = args.bind {
        config.mcp.bind = bind;
    }
    if let Err(problems) = config.validate() {
        let list: Vec<String> = problems.iter().map(ToString::to_string).collect();
        anyhow::bail!("configuration is invalid:\n  {}", list.join("\n  "));
    }
    let stop = stop_signal()?;
    let http = args.transport == Transport::Http;
    let settings = settings(&config, &args);
    let (backend, local): (Arc<dyn ApiBackend>, Option<Arc<InProcessApi>>) = match &api_url {
        Some(url) => (Arc::new(HttpApi::new(url, api_key, &config)?), None),
        None if http => {
            // Artifact links must work for the callers, so this listener serves them.
            if config.server.public_base_url
                == fc_core::config::ServerConfig::default().public_base_url
                && !config.mcp.bind.ip().is_unspecified()
            {
                config.server.public_base_url = format!("http://{}", config.mcp.bind);
            }
            let api = InProcessApi::keyed(config.clone()).await?;
            (api.clone(), Some(api))
        }
        None => {
            let api = InProcessApi::local(config.clone()).await?;
            (api.clone(), Some(api))
        }
    };
    let outcome = if args.list_tools {
        list_tools(backend, settings).await
    } else if http {
        serve_http(&config, backend, local.clone(), settings, stop).await
    } else {
        // Only the protocol may reach stdout; everything else in this process writes to stderr.
        let server = McpServer::new(backend, settings);
        let input = tokio::io::BufReader::new(tokio::io::stdin());
        fc_mcp::stdio::serve(server, input, tokio::io::stdout(), stop)
            .await
            .context("reading stdin")
    };
    if let Some(api) = local {
        api.stop().await;
    }
    outcome.map(|()| ExitCode::SUCCESS)
}

async fn list_tools(backend: Arc<dyn ApiBackend>, settings: McpSettings) -> Result<()> {
    let tools = fc_mcp::tools::Tools::new(backend, settings.tools)
        .list(None)
        .await;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &serde_json::json!({ "tools": tools }))?;
    writeln!(out)?;
    Ok(())
}

async fn serve_http(
    config: &Config,
    backend: Arc<dyn ApiBackend>,
    local: Option<Arc<InProcessApi>>,
    settings: McpSettings,
    stop: CancellationToken,
) -> Result<()> {
    // The same keys as the REST API. Validation guarantees keys under `shared`, and a loopback
    // address without them.
    let auth = match &local {
        Some(api) => api.authenticator(),
        None => Arc::new(fc_server::Authenticator::from_config(config)),
    };
    let open = auth.is_open();
    let mut hosts = config.mcp.allowed_hosts.clone();
    if let Some(host) = reqwest::Url::parse(&config.server.public_base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    {
        hosts.push(host);
    }
    let http = HttpSettings {
        allowed_hosts: HttpSettings::hosts(config.mcp.bind.ip(), &hosts),
        allowed_origins: config.mcp.allowed_origins.clone(),
        authorize: Arc::new(move |header| {
            auth.authenticate(header)
                .ok()
                .map(|p| p.as_str().to_string())
        }),
    };
    let mut app = router(McpServer::new(backend, settings), http, PATH);
    if let Some(api) = local {
        // Signed artifact links carry their own authorization.
        let files = api.router();
        app = app.route(
            "/v2/files/{id}",
            axum::routing::get(move |request: axum::extract::Request| {
                let files = files.clone();
                async move {
                    use tower::ServiceExt as _;
                    match files.oneshot(request).await {
                        Ok(response) => response,
                        Err(never) => match never {},
                    }
                }
            }),
        );
    }
    let listener = tokio::net::TcpListener::bind(config.mcp.bind)
        .await
        .with_context(|| format!("binding {}", config.mcp.bind))?;
    eprintln!(
        "ferrocrawl MCP listening on http://{}{PATH}, auth {}",
        listener.local_addr()?,
        if open { "off" } else { "on" }
    );
    let stopping = stop.clone();
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async move { stopping.cancelled().await })
        .into_future();
    tokio::select! {
        served = served => served.context("serving MCP"),
        // Open event streams would keep a graceful shutdown waiting.
        () = async { stop.cancelled().await; tokio::time::sleep(GRACE).await } => Ok(()),
    }
}
