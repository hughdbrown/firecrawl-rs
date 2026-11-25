//! `fc-egress`: the standalone gateway for an isolated browser/sandbox network.
//!
//! It runs dual-homed: one interface on the isolated (no-route-out) network, where it serves
//! the enforcing proxy, and one on an ordinary network, where it serves inbound forwards for
//! the controller. See `docs/adr/0004-browser-egress.md`.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use fc_egress::{EgressProxy, Forward, serve_forward};
use fc_net::{GuardedResolver, SystemLookup};
use fc_policy::EgressPolicy;
use ipnet::IpNet;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "fc-egress",
    version,
    about = "Enforcing egress gateway for ferrocrawl"
)]
struct Args {
    /// Address the enforcing proxy listens on (the isolated-network side).
    #[arg(long, env = "FC_EGRESS_LISTEN", default_value = "0.0.0.0:3128")]
    listen: SocketAddr,
    /// Destination ports the proxy allows (comma-separated).
    #[arg(
        long,
        env = "FC_EGRESS_ALLOWED_PORTS",
        value_delimiter = ',',
        default_value = "80,443,8080,8443"
    )]
    allowed_ports: Vec<u16>,
    /// CIDRs exempt from the private-network block (comma-separated). Empty by default.
    #[arg(long, env = "FC_EGRESS_ALLOW_CIDRS", value_delimiter = ',')]
    allow_cidrs: Vec<IpNet>,
    /// Refuse IPv6, except what `--allow-cidrs` names: the host's IPv6 networks, which must be
    /// refused, change and can't be seen from in here.
    #[arg(long)]
    without_ipv6: bool,
    /// CIDRs refused besides the fixed ranges (comma-separated): the host's own public IPv4
    /// networks.
    #[arg(long, value_delimiter = ',')]
    deny_cidrs: Vec<IpNet>,
    /// Only let these hosts and their subdomains through (comma-separated); unset = any host.
    /// The media downloader passes this as an argument, so a gateway image too old to enforce
    /// it fails to start instead of ignoring it.
    #[arg(long, value_delimiter = ',')]
    allow_hosts: Option<Vec<String>>,
    /// Disable the private-network block entirely (tests only; never the default).
    #[arg(long, env = "FC_EGRESS_ALLOW_PRIVATE")]
    allow_private_networks: bool,
    /// Inbound forwards, `LISTEN=TARGET` (comma-separated), for controller → browser DevTools.
    #[arg(long, env = "FC_EGRESS_FORWARDS", value_delimiter = ',')]
    forward: Vec<Forward>,
    /// Peers refused by the forwards: the isolated network's CIDRs (comma-separated).
    #[arg(long, env = "FC_EGRESS_FORWARD_DENY_PEERS", value_delimiter = ',')]
    forward_deny_peers: Vec<IpNet>,
    /// Refuse forward connections that don't name the secret in `FC_EGRESS_FORWARD_SECRET`. The
    /// controller passes this as an argument, so a gateway image too old to check it fails to
    /// start; the secret itself stays out of process listings.
    #[arg(long)]
    require_forward_secret: bool,
    #[arg(
        long,
        env = "FC_EGRESS_FORWARD_SECRET",
        hide = true,
        hide_env_values = true
    )]
    forward_secret: Option<String>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // The controller reads refusals out of the log.
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("FERROCRAWL_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: starting the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    let policy = EgressPolicy::new(
        !args.allow_private_networks,
        args.allow_cidrs,
        args.allowed_ports,
    );
    let mut policy = policy.with_denied(args.deny_cidrs);
    if args.without_ipv6 {
        policy = policy.without_ipv6();
    }
    let policy = Arc::new(policy);
    let resolver = GuardedResolver::new(Arc::new(SystemLookup), policy.clone());
    let shutdown = CancellationToken::new();
    let secret: Option<Arc<str>> = args.forward_secret.filter(|s| !s.is_empty()).map(Arc::from);
    if args.require_forward_secret && secret.is_none() {
        bail!("--require-forward-secret needs FC_EGRESS_FORWARD_SECRET");
    }
    for forward in args.forward {
        let listener = TcpListener::bind(forward.listen)
            .await
            .with_context(|| format!("binding forward {}", forward.listen))?;
        tokio::spawn(serve_forward(
            listener,
            forward.target,
            args.forward_deny_peers.clone(),
            secret.clone(),
            shutdown.clone(),
        ));
    }
    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding proxy {}", args.listen))?;
    tracing::info!(listen = %args.listen, "fc-egress proxy ready");
    let mut proxy = EgressProxy::new(policy, resolver);
    if let Some(hosts) = args.allow_hosts {
        proxy = proxy.with_allowed_hosts(hosts);
    }
    let proxy = tokio::spawn(proxy.serve(listener, shutdown.clone()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the SIGTERM handler")?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    shutdown.cancel();
    let _ = proxy.await;
    Ok(())
}
