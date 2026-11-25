//! Health probes of the service's own listeners.
//!
//! A few lines of HTTP/1.0 over a local socket: no TLS, no redirects, bounded time and size.

use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs as _};
use std::time::{Duration, Instant};

use crate::JobCounts;

const MAX_REPLY: u64 = 256 * 1024;

/// Why a probe got no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    #[error("nothing is listening on {0}")]
    Refused(SocketAddr),
    #[error("no answer: {0}")]
    Failed(String),
    #[error("the answer is not HTTP")]
    NotHttp,
}

/// An HTTP status and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: String,
}

/// An address to connect to for a listener bound to `addr`.
#[must_use]
pub fn connect_addr(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// `GET path` from the listener bound to `addr`.
///
/// # Errors
/// If nothing answers in `timeout` or the answer isn't HTTP.
pub fn get(addr: SocketAddr, path: &str, timeout: Duration) -> Result<HttpReply, ProbeError> {
    let addr = connect_addr(addr);
    let deadline = Instant::now() + timeout;
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::ConnectionRefused => ProbeError::Refused(addr),
        _ => ProbeError::Failed(e.to_string()),
    };
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(failed)?;
    stream.set_write_timeout(Some(timeout)).map_err(failed)?;
    let request = format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(failed)?;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    while u64::try_from(bytes.len()).unwrap_or(u64::MAX) < MAX_REPLY {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ProbeError::Failed("timed out".into()));
        }
        stream.set_read_timeout(Some(left)).map_err(failed)?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(chunk.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(failed(e)),
        }
    }
    parse(&String::from_utf8_lossy(&bytes))
}

fn parse(text: &str) -> Result<HttpReply, ProbeError> {
    let (head, body) = text.split_once("\r\n\r\n").ok_or(ProbeError::NotHttp)?;
    let status = head
        .strip_prefix("HTTP/1.")
        .and_then(|rest| rest.split(' ').nth(1))
        .and_then(|code| code.get(..3))
        .and_then(|code| code.parse().ok())
        .ok_or(ProbeError::NotHttp)?;
    Ok(HttpReply {
        status,
        body: body.to_string(),
    })
}

/// Unfinished jobs, from the admin listener's metrics.
#[must_use]
pub fn jobs_from_metrics(text: &str) -> Option<JobCounts> {
    let value = |state: &str| {
        let prefix = format!("ferrocrawl_jobs{{state=\"{state}\"}} ");
        text.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .and_then(|n| n.trim().parse().ok())
    };
    Some(JobCounts {
        running: value("running")?,
        queued: value("queued")?,
    })
}

/// Whether something accepts connections at an operator-configured service URL. Only a TCP
/// connection is made; nothing is sent.
#[must_use]
pub fn reachable(base: &str, timeout: Duration) -> bool {
    let Ok(url) = url::Url::parse(base) else {
        return false;
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (host, port).to_socket_addrs().is_ok_and(|addrs| {
        addrs
            .take(4)
            .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(reply: &'static [u8], linger: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(reply);
            std::thread::sleep(linger);
        });
        addr
    }

    #[test]
    fn replies_are_parsed_and_wildcard_listeners_are_probed_on_loopback() {
        let _turn = crate::serial();
        let addr = serve_once(
            b"HTTP/1.1 503 Nope\r\nA: b\r\n\r\n{\"x\":1}",
            Duration::ZERO,
        );
        let any = SocketAddr::new("0.0.0.0".parse().unwrap(), addr.port());
        let reply = get(any, "/readyz", Duration::from_secs(5)).unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (503, "{\"x\":1}"));
    }

    #[test]
    fn silent_and_foreign_listeners_are_errors_within_the_timeout() {
        let _turn = crate::serial();
        let addr = serve_once(b"SSH-2.0-x\r\n", Duration::ZERO);
        assert_eq!(
            get(addr, "/", Duration::from_secs(5)),
            Err(ProbeError::NotHttp)
        );
        let addr = serve_once(b"HTTP/1.1 200 OK\r\n\r\n", Duration::from_secs(30));
        let started = Instant::now();
        assert!(matches!(
            get(addr, "/", Duration::from_millis(300)),
            Err(ProbeError::Failed(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert_eq!(
            get(free, "/", Duration::from_secs(1)),
            Err(ProbeError::Refused(free))
        );
    }

    #[test]
    fn job_gauges_are_read_from_metrics() {
        let _turn = crate::serial();
        let text = "# TYPE ferrocrawl_jobs gauge\nferrocrawl_jobs{state=\"queued\"} 3\n\
                    ferrocrawl_jobs{state=\"running\"} 2\n";
        assert_eq!(
            jobs_from_metrics(text),
            Some(JobCounts {
                running: 2,
                queued: 3
            })
        );
        assert_eq!(jobs_from_metrics("other 1\n"), None);
    }

    #[test]
    fn reachability_uses_the_url_host_and_port() {
        let _turn = crate::serial();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let t = Duration::from_secs(2);
        assert!(reachable(&format!("http://127.0.0.1:{port}/v1"), t));
        drop(listener);
        assert!(!reachable(&format!("http://127.0.0.1:{port}/v1"), t));
        assert!(!reachable("not a url", t));
    }
}
