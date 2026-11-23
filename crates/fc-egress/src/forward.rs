//! Inbound TCP forwards for the gateway (`PROMPT.md` M0b).
//!
//! The isolated network has no published ports, so the controller (ferrocrawl) reaches a
//! browser's DevTools endpoint through the dual-homed gateway: it connects to a forward
//! listener, which splices the connection to a fixed target inside the isolated network.
//!
//! A forward is **inbound only**. Connections arriving *from* the isolated network are dropped,
//! so an untrusted page can't use a forward to reach its own (or another browser's) DevTools
//! endpoint.

use std::net::SocketAddr;

use ipnet::IpNet;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// One forward: accept on `listen`, splice to `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub listen: SocketAddr,
    pub target: SocketAddr,
}

impl std::str::FromStr for Forward {
    type Err = String;

    /// Parse `LISTEN_ADDR=TARGET_ADDR`, e.g. `0.0.0.0:9300=172.31.250.3:9223`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (listen, target) = s
            .split_once('=')
            .ok_or_else(|| format!("`{s}`: expected LISTEN=TARGET"))?;
        Ok(Self {
            listen: listen
                .parse()
                .map_err(|e| format!("listen address `{listen}`: {e}"))?,
            target: target
                .parse()
                .map_err(|e| format!("target address `{target}`: {e}"))?,
        })
    }
}

/// Serve one forward until `shutdown` is cancelled, refusing peers inside `deny_peers`.
pub async fn serve_forward(
    listener: TcpListener,
    target: SocketAddr,
    deny_peers: Vec<IpNet>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => {
                let Ok((mut inbound, peer)) = accepted else { continue };
                if deny_peers.iter().any(|net| net.contains(&peer.ip())) {
                    tracing::warn!(%peer, "forward refused a peer inside the isolated network");
                    continue;
                }
                tokio::spawn(async move {
                    match TcpStream::connect(target).await {
                        Ok(mut outbound) => {
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                        Err(e) => tracing::debug!(%target, error = %e, "forward target unreachable"),
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 16];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn parses_listen_equals_target() {
        let f: Forward = "0.0.0.0:9300=172.31.250.3:9223".parse().unwrap();
        assert_eq!(f.listen.port(), 9300);
        assert_eq!(f.target.to_string(), "172.31.250.3:9223");
        assert!("nonsense".parse::<Forward>().is_err());
        assert!("0.0.0.0:1=host:2".parse::<Forward>().is_err());
    }

    #[tokio::test]
    async fn splices_allowed_peers_and_drops_denied_ones() {
        let target = echo().await;
        for (deny, expect_echo) in [
            (Vec::new(), true),
            (vec!["127.0.0.0/8".parse().unwrap()], false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = CancellationToken::new();
            tokio::spawn(serve_forward(listener, target, deny, stop.clone()));
            let mut client = TcpStream::connect(addr).await.unwrap();
            let _ = client.write_all(b"ping").await;
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.read_to_end(&mut buf),
            )
            .await;
            assert_eq!(buf == b"ping", expect_echo, "deny list changed the outcome");
            stop.cancel();
        }
    }
}
