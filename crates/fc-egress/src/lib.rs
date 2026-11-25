//! Enforcing forward proxy for the browser, sandboxes and media tools (`PROMPT.md` §1.6, M0b).
//!
//! Untrusted clients (Chromium, sandboxed code, yt-dlp) run in a network namespace whose only
//! route out is this proxy. For every connection the proxy:
//!
//! 1. applies the egress policy to the target (scheme, port, IP-literal hosts);
//! 2. resolves the name itself and validates **every** address;
//! 3. connects to one of those validated addresses — the client never chooses the address, so
//!    DNS rebinding and client-side DNS tricks (DoH) cannot redirect the connection.
//!
//! `CONNECT host:port` tunnels (HTTPS, WebSockets over TLS) and absolute-form HTTP requests are
//! supported. Plain HTTP requests are forwarded with `Connection: close`, so each request gets
//! its own policy check; a keep-alive connection can't be reused for a different host.

mod forward;

pub use forward::{Forward, serve_forward};

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use fc_net::GuardedResolver;
use fc_policy::{EgressPolicy, PolicyViolation};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

pub use fc_policy::EGRESS_REFUSAL_HEADER as REFUSAL_HEADER;

const MAX_HEAD_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The proxy.
#[derive(Debug, Clone)]
pub struct EgressProxy {
    policy: Arc<EgressPolicy>,
    resolver: GuardedResolver,
    /// When set, only these hosts and their subdomains may be reached (the media downloader).
    allowed_hosts: Option<Arc<Vec<String>>>,
}

/// Why a proxied request was refused.
#[derive(Debug, thiserror::Error)]
enum Refusal {
    #[error("malformed proxy request")]
    Malformed,
    #[error("{0}")]
    Policy(#[from] PolicyViolation),
    #[error("host {0:?} is not in the host allowlist")]
    Host(String),
    #[error("could not resolve or reach the target")]
    Unreachable,
}

impl Refusal {
    /// Value of the [`REFUSAL_HEADER`] response header for this refusal.
    fn kind(&self) -> &'static str {
        match self {
            Refusal::Malformed => "malformed",
            Refusal::Policy(_) => "policy",
            Refusal::Host(_) => "host",
            Refusal::Unreachable => "unreachable",
        }
    }

    fn status_line(&self) -> &'static str {
        match self {
            Refusal::Malformed => "400 Bad Request",
            Refusal::Policy(_) | Refusal::Host(_) => "403 Forbidden",
            Refusal::Unreachable => "502 Bad Gateway",
        }
    }
}

impl EgressProxy {
    /// Build a proxy enforcing `policy`, resolving names through `resolver` (which must wrap the
    /// same policy).
    #[must_use]
    pub fn new(policy: Arc<EgressPolicy>, resolver: GuardedResolver) -> Self {
        Self {
            policy,
            resolver,
            allowed_hosts: None,
        }
    }

    /// Additionally refuse every host that isn't in `hosts` or below one of them. This narrows
    /// the policy; it never exempts an address from it.
    #[must_use]
    pub fn with_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.allowed_hosts = Some(Arc::new(hosts));
        self
    }

    /// Accept connections on `listener` until `shutdown` is cancelled.
    pub async fn serve(self, listener: TcpListener, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let proxy = self.clone();
                    tokio::spawn(async move { proxy.serve_stream(stream).await });
                }
            }
        }
    }

    /// Serve one client connection, whatever carries it (a TCP connection, or a stream out of a
    /// sandbox that has no network).
    pub async fn serve_stream<S>(&self, client: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let mut client = BufReader::new(client);
        let head = match read_head(&mut client).await {
            Some(h) => h,
            None => return,
        };
        if let Err(refusal) = self.dispatch(&mut client, &head).await {
            tracing::info!(kind = refusal.kind(), reason = %refusal, "egress proxy refused a request");
            let body = refusal.to_string();
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: text/plain\r\n{REFUSAL_HEADER}: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                refusal.status_line(),
                refusal.kind(),
                body.len()
            );
            let _ = client.get_mut().write_all(response.as_bytes()).await;
        }
    }

    async fn dispatch<S>(&self, client: &mut BufReader<S>, head: &str) -> Result<(), Refusal>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let mut lines = head.split("\r\n");
        let request_line = lines.next().ok_or(Refusal::Malformed)?;
        let mut parts = request_line.split(' ');
        let (method, target, version) = match (parts.next(), parts.next(), parts.next()) {
            (Some(m), Some(t), Some(v)) => (m, t, v),
            _ => return Err(Refusal::Malformed),
        };
        if method.eq_ignore_ascii_case("CONNECT") {
            // Tunnels carry TLS; validate as an https URL so the port rules apply.
            let url = Url::parse(&format!("https://{target}/")).map_err(|_| Refusal::Malformed)?;
            let mut upstream = self.connect(&url).await?;
            client
                .get_mut()
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .map_err(|_| Refusal::Unreachable)?;
            // Bytes the client sent after the CONNECT head are already buffered.
            let buffered = client.buffer().to_vec();
            if !buffered.is_empty() {
                upstream
                    .write_all(&buffered)
                    .await
                    .map_err(|_| Refusal::Unreachable)?;
                client.consume(buffered.len());
            }
            let _ = tokio::io::copy_bidirectional(client.get_mut(), &mut upstream).await;
            return Ok(());
        }
        let url = Url::parse(target).map_err(|_| Refusal::Malformed)?;
        if url.scheme() != "http" {
            return Err(Refusal::Policy(PolicyViolation::Scheme(
                url.scheme().to_string(),
            )));
        }
        let mut upstream = self.connect(&url).await?;
        let mut path = url.path().to_string();
        if let Some(q) = url.query() {
            path.push('?');
            path.push_str(q);
        }
        let mut request = format!("{method} {path} {version}\r\n");
        for line in lines.filter(|l| !l.is_empty()) {
            let name = line
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if name.starts_with("proxy-") || name == "connection" {
                continue;
            }
            request.push_str(line);
            request.push_str("\r\n");
        }
        request.push_str("Connection: close\r\n\r\n");
        upstream
            .write_all(request.as_bytes())
            .await
            .map_err(|_| Refusal::Unreachable)?;
        let buffered = client.buffer().to_vec();
        if !buffered.is_empty() {
            upstream
                .write_all(&buffered)
                .await
                .map_err(|_| Refusal::Unreachable)?;
            client.consume(buffered.len());
        }
        let _ = tokio::io::copy_bidirectional(client.get_mut(), &mut upstream).await;
        Ok(())
    }

    /// Validate `url` and connect to an address that passed the policy.
    async fn connect(&self, url: &Url) -> Result<TcpStream, Refusal> {
        self.policy.check_url(url)?;
        if let Some(allowed) = &self.allowed_hosts {
            let host = url.host_str().ok_or(Refusal::Malformed)?;
            if !fc_core::hosts::host_allowed(allowed, host) {
                return Err(Refusal::Host(host.to_string()));
            }
        }
        let port = url.port_or_known_default().ok_or(Refusal::Malformed)?;
        let addrs: Vec<IpAddr> = match url.host().ok_or(Refusal::Malformed)? {
            Host::Ipv4(ip) => vec![IpAddr::V4(ip)],
            Host::Ipv6(ip) => vec![IpAddr::V6(ip)],
            Host::Domain(name) => {
                self.resolver
                    .resolve_checked(name)
                    .await
                    .map_err(|e| match e {
                        fc_net::resolver::ResolveError::Denied(v) => Refusal::Policy(v),
                        fc_net::resolver::ResolveError::Dns(_) => Refusal::Unreachable,
                    })?
            }
        };
        for ip in addrs {
            let attempt = tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect(SocketAddr::new(ip, port)),
            );
            if let Ok(Ok(stream)) = attempt.await {
                return Ok(stream);
            }
        }
        Err(Refusal::Unreachable)
    }
}

/// Read the request head (through the blank line), bounded in size.
async fn read_head<S: AsyncRead + Unpin>(client: &mut BufReader<S>) -> Option<String> {
    let mut head = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(30), client.read_exact(&mut byte)).await {
            Ok(Ok(_)) => head.push(byte[0]),
            _ => return None,
        }
        if head.ends_with(b"\r\n\r\n") {
            head.truncate(head.len() - 4);
            return String::from_utf8(head).ok();
        }
        if head.len() > MAX_HEAD_BYTES {
            return None;
        }
    }
}
