//! Inbound TCP forwards for the gateway (`PROMPT.md` M0b).
//!
//! The isolated network has no published ports, so the controller (ferrocrawl) reaches a
//! browser's DevTools endpoint through the dual-homed gateway: it connects to a forward
//! listener, which splices the connection to a fixed target inside the isolated network.
//!
//! A forward is **inbound only**. Connections arriving *from* the isolated network are dropped,
//! so an untrusted page can't use a forward to reach its own (or another browser's) DevTools
//! endpoint. With a secret, a connection must also name it in the path of its first request
//! (`GET /<secret>/json/version`), because other containers and local users can reach the
//! listeners too. The secret is taken out again before the target sees the request.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const MAX_REQUEST_LINE: usize = 4096;
const REQUEST_LINE_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Read the request line of `stream` and return it without `secret`, or `None` when it names
/// another one.
async fn admitted(stream: &mut TcpStream, secret: &str) -> Option<String> {
    let mut line = Vec::new();
    let reading = async {
        while !line.ends_with(b"\n") {
            if line.len() >= MAX_REQUEST_LINE {
                return false;
            }
            match stream.read_u8().await {
                Ok(byte) => line.push(byte),
                Err(_) => return false,
            }
        }
        true
    };
    if !matches!(
        tokio::time::timeout(REQUEST_LINE_TIMEOUT, reading).await,
        Ok(true)
    ) {
        return None;
    }
    let line = String::from_utf8(line).ok()?;
    let (method, rest) = line.split_once(" /")?;
    let (presented, rest) = rest.split_once('/')?;
    bool::from(presented.as_bytes().ct_eq(secret.as_bytes())).then(|| format!("{method} /{rest}"))
}

/// Serve one forward until `shutdown` is cancelled, refusing peers inside `deny_peers` and, with
/// a `secret`, connections that don't name it.
pub async fn serve_forward(
    listener: TcpListener,
    target: SocketAddr,
    deny_peers: Vec<IpNet>,
    secret: Option<Arc<str>>,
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
                let secret = secret.clone();
                tokio::spawn(async move {
                    let line = match &secret {
                        None => String::new(),
                        Some(secret) => match admitted(&mut inbound, secret).await {
                            Some(line) => line,
                            None => {
                                tracing::warn!(%peer, "forward refused a connection without its secret");
                                return;
                            }
                        },
                    };
                    match TcpStream::connect(target).await {
                        Ok(mut outbound) => {
                            if outbound.write_all(line.as_bytes()).await.is_err() {
                                return;
                            }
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
            tokio::spawn(serve_forward(listener, target, deny, None, stop.clone()));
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

    async fn ask(addr: SocketAddr, request: &str) -> String {
        let mut client = TcpStream::connect(addr).await.unwrap();
        let _ = client.write_all(request.as_bytes()).await;
        let mut buf = Vec::new();
        let reading = client.read_to_end(&mut buf);
        let ended = tokio::time::timeout(Duration::from_secs(5), reading).await;
        assert!(ended.is_ok(), "the connection was kept open");
        String::from_utf8(buf).unwrap()
    }

    #[tokio::test]
    async fn a_secret_is_required_and_the_target_never_sees_it() {
        let target = echo().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let secret = Some(Arc::from("s3cret"));
        tokio::spawn(serve_forward(
            listener,
            target,
            Vec::new(),
            secret,
            stop.clone(),
        ));
        // The echo target answers the first 16 bytes of what reaches it.
        let answer = ask(addr, "GET /s3cret/json HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(
            !answer.is_empty() && "GET /json HTTP/1.1".starts_with(&answer),
            "{answer:?}"
        );
        for refused in [
            "GET /json HTTP/1.1\r\n\r\n",
            "GET //json HTTP/1.1\r\n\r\n",
            "GET /s3cre/json HTTP/1.1\r\n\r\n",
            "GET /s3cret2/json HTTP/1.1\r\n\r\n",
            "GET /x/s3cret/json HTTP/1.1\r\n\r\n",
            "GET s3cret/json HTTP/1.1\r\n\r\n",
            "\r\nGET /s3cret/json HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(ask(addr, refused).await, "", "{refused}");
        }
        let endless = format!("GET /{}", "a".repeat(2 * MAX_REQUEST_LINE));
        assert_eq!(ask(addr, &endless).await, "");
        stop.cancel();
    }
}
