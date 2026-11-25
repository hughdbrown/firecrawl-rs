//! Shared harness for the real-Chromium suites (`FERROCRAWL_BROWSER_TESTS=1`).
//!
//! The fixture server runs on the host; the gateway reaches it at the container runtime's
//! host address, which the tests allowlist explicitly (`fixture.test`). Everything else that
//! is private stays blocked, which is what the suites assert.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::process::Command;
use std::sync::Arc;

use axum::Router;
use fc_browser::{ChromiumBackend, ContainerIsolation, IsolationSettings};
use fc_core::config::Config;
use fc_policy::EgressPolicy;
use fc_testkit::FixtureServer;
use url::Url;

pub const RUNTIME: &str = "docker";

/// Whether the gated suites should run. They are `#[ignore]`d as well, so a plain test run
/// never reports them as passed.
pub fn enabled() -> bool {
    std::env::var("FERROCRAWL_BROWSER_TESTS").as_deref() == Ok("1")
}

pub fn docker(args: &[&str]) -> String {
    let out = Command::new(RUNTIME)
        .args(args)
        .output()
        .expect("running the container CLI");
    assert!(
        out.status.success(),
        "`{RUNTIME} {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The address at which containers reach the host.
pub fn host_ip() -> String {
    let config = Config::default();
    let out = docker(&[
        "run",
        "--rm",
        "--add-host",
        "host.docker.internal:host-gateway",
        "--entrypoint",
        "getent",
        &config.security.egress_image,
        "ahostsv4",
        "host.docker.internal",
    ]);
    out.split_whitespace()
        .next()
        .expect("host address")
        .to_string()
}

/// A fixture reachable from the gateway: the router on loopback plus a relay on every
/// interface (on Linux the host address is the bridge, not loopback).
pub struct Site {
    pub server: FixtureServer,
    pub port: u16,
    relay: tokio::task::JoinHandle<()>,
}

impl Site {
    pub async fn start(router: Router) -> Self {
        let server = FixtureServer::start(router).await;
        let target = server.addr();
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Self {
            server,
            port,
            relay,
        }
    }

    /// `http://fixture.test:<port><path>`: the allowlisted name for the fixture.
    pub fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://fixture.test:{}{path}", self.port)).unwrap()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

/// Gateway settings that allowlist only the fixture's address and port.
pub fn settings(site_port: u16, host_ip: &str) -> IsolationSettings {
    let mut s = IsolationSettings::from_config(&Config::default(), RUNTIME);
    s.slots = 2;
    s.allowed_ports = vec![80, 443, 8080, site_port];
    s.allow_cidrs = vec![format!("{host_ip}/32")];
    s.gateway_hosts = vec![
        ("fixture.test".into(), host_ip.to_string()),
        ("rebind.test".into(), "127.0.0.1".into()),
        ("meta.test".into(), "169.254.169.254".into()),
    ];
    s
}

/// A backend whose *page-level* policy allows everything, so a block observed in these suites
/// is the gateway's doing, not the in-process first layer's.
pub fn permissive_backend(settings: IsolationSettings) -> ChromiumBackend {
    let mut ports = settings.allowed_ports.clone();
    ports.extend([3478, 9]);
    let page_policy = Arc::new(EgressPolicy::new(false, Vec::new(), ports));
    ChromiumBackend::new(ContainerIsolation::new(settings), page_policy, None, 4, 1)
}

/// A private-network HTTP + UDP listener on the runtime's default bridge that counts what
/// reaches it. It stands in for "something on the operator's LAN".
pub struct Canary {
    name: String,
    pub ip: String,
}

impl Canary {
    pub fn start() -> Self {
        let name = format!("ferrocrawl-canary-{:08x}", rand_u32());
        let config = Config::default();
        let http = "#!/bin/sh\necho tcp >> /tmp/hits\n\
            while IFS= read -r line; do [ \"$line\" = \"$(printf '\\r')\" ] && break; done\n\
            printf 'HTTP/1.1 200 OK\\r\\nAccess-Control-Allow-Origin: *\\r\\nContent-Type: text/plain\\r\\n\
            Content-Length: 6\\r\\nConnection: close\\r\\n\\r\\ncanary'\n";
        let udp = "#!/bin/sh\necho udp >> /tmp/hits\n";
        let script = "touch /tmp/hits; printf '%s' \"$HTTP_HANDLER\" > /tmp/http.sh; \
            printf '%s' \"$UDP_HANDLER\" > /tmp/udp.sh; chmod +x /tmp/http.sh /tmp/udp.sh; \
            socat UDP-RECVFROM:3478,fork EXEC:/tmp/udp.sh & \
            exec socat TCP-LISTEN:8080,fork,reuseaddr EXEC:/tmp/http.sh";
        docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-e",
            &format!("HTTP_HANDLER={http}"),
            "-e",
            &format!("UDP_HANDLER={udp}"),
            "--entrypoint",
            "sh",
            &config.browser.image,
            "-c",
            script,
        ]);
        let ip = docker(&[
            "inspect",
            "--format",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            &name,
        ]);
        assert!(!ip.is_empty(), "canary has no address");
        Self { name, ip }
    }

    /// Everything that reached the canary, one line per connection or datagram.
    pub fn hits(&self) -> Vec<String> {
        docker(&["exec", &self.name, "cat", "/tmp/hits"])
            .lines()
            .map(str::to_string)
            .collect()
    }
}

impl Drop for Canary {
    fn drop(&mut self) {
        let _ = Command::new(RUNTIME)
            .args(["rm", "-f", &self.name])
            .output();
    }
}

fn rand_u32() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    nanos ^ std::process::id().rotate_left(16)
}
