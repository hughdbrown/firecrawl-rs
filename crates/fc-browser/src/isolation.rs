//! The enforced browser boundary: Chromium in a container on an isolated network whose only
//! peer is the `fc-egress` gateway (`PROMPT.md` §1.6, M0b; ADR 0004).
//!
//! ```text
//!   ferrocrawl (host) ──127.0.0.1:published──▶ gateway ──forward──▶ browser:9223 (DevTools)
//!                                              gateway ◀──proxy───  browser (all page traffic)
//!                                              gateway ──policy-checked──▶ the internet
//! ```
//!
//! The isolated network is created `--internal`: it has no route out, so a page can reach
//! nothing but the gateway's proxy, which resolves names itself and validates every address.
//! There is deliberately no code path that starts Chromium outside this boundary.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fc_core::config::Config;
use fc_core::{ErrorCode, FcError, FcResult};
use fc_policy::own::{deny_argument, own_public_networks};
use ipnet::IpNet;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::cdp::{DevTools, debugger_url};

const PROXY_PORT: u16 = 3128;
const DEVTOOLS_PORT: u16 = 9223;
const FORWARD_BASE_PORT: u16 = 9300;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// The documented error for browser-backed requests when no isolation mechanism is usable.
#[must_use]
pub fn egress_unavailable(reason: &str) -> FcError {
    FcError::new(
        ErrorCode::BrowserEgressUnavailable,
        format!(
            "browser-backed features are unavailable: {reason}. ferrocrawl only runs Chromium \
             behind an enforced egress boundary; install and start a container runtime \
             (Docker, Podman or Colima), build the images with `just images`, then run \
             `ferrocrawl doctor`"
        ),
    )
}

/// Everything needed to build the isolated stack.
#[derive(Debug, Clone)]
pub struct IsolationSettings {
    /// Container CLI: `docker` or `podman`.
    pub runtime: String,
    pub egress_image: String,
    pub browser_image: String,
    /// Destination ports the proxy allows.
    pub allowed_ports: Vec<u16>,
    /// CIDRs exempt from the private-network block (the operator's `target_allowlist_cidrs`).
    pub allow_cidrs: Vec<String>,
    pub block_private_networks: bool,
    /// Browser slots: slot 0 is the shared incognito browser, the rest serve profiles.
    pub slots: usize,
    /// Extra `/etc/hosts` entries for the gateway (tests model DNS answers with these).
    pub gateway_hosts: Vec<(String, String)>,
    /// Extra Chromium flags (tests only).
    pub chromium_extra_args: String,
    /// Memory limit per browser container, e.g. `2g`.
    pub browser_memory: String,
}

impl IsolationSettings {
    /// Settings from the operator's configuration.
    #[must_use]
    pub fn from_config(config: &Config, runtime: &str) -> Self {
        Self {
            runtime: runtime.to_string(),
            egress_image: config.security.egress_image.clone(),
            browser_image: config.browser.image.clone(),
            allowed_ports: config.fetch.allowed_ports.clone(),
            allow_cidrs: config.security.target_allowlist_cidrs.clone(),
            block_private_networks: config.security.block_private_networks,
            slots: config.browser.pool_size.max(1) + 1,
            gateway_hosts: Vec::new(),
            chromium_extra_args: String::new(),
            browser_memory: "2g".into(),
        }
    }
}

/// What a browser image holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserImage {
    /// e.g. `156.0.8078.108`.
    pub chromium: String,
    /// When it was built, as the runtime reports it (RFC 3339).
    pub created: String,
}

/// Ask `image` which Chromium it holds and when it was built.
///
/// # Errors
/// What the runtime said.
pub async fn browser_image(runtime: &str, image: &str) -> Result<BrowserImage, String> {
    let created = run(
        runtime,
        &["image", "inspect", "--format", "{{.Created}}", image],
    )
    .await?;
    let version = run(
        runtime,
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            "--entrypoint",
            "chromium",
            image,
            "--version",
        ],
    )
    .await?;
    let chromium = version
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))
        .ok_or_else(|| format!("unexpected answer {version:?}"))?
        .to_string();
    Ok(BrowserImage { chromium, created })
}

/// Pick the container runtime the configuration asks for, if it is installed and running.
///
/// `sandbox = "auto"` tries Docker then Podman. `none`, and the Linux namespace back ends that
/// are not built (`nsjail`, `bwrap`), yield `None`: browser features then fail with
/// `BROWSER_EGRESS_UNAVAILABLE`.
pub async fn detect_runtime(sandbox: &str) -> Option<String> {
    let candidates: &[&str] = match sandbox {
        "auto" => &["docker", "podman"],
        "docker" => &["docker"],
        "podman" => &["podman"],
        _ => &[],
    };
    for candidate in candidates {
        if run(candidate, &["version", "--format", "{{.Server.Version}}"])
            .await
            .is_ok()
        {
            return Some((*candidate).to_string());
        }
    }
    None
}

pub(crate) async fn run(bin: &str, args: &[&str]) -> Result<String, String> {
    run_with_env(bin, args, &[]).await
}

async fn run_with_env(bin: &str, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let output = tokio::time::timeout(
        COMMAND_TIMEOUT,
        Command::new(bin)
            .args(args)
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("`{bin} {}` timed out", args.first().copied().unwrap_or("")))?
    .map_err(|e| format!("running `{bin}`: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "`{bin} {}` failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[derive(Debug)]
struct Stack {
    network: String,
    gateway: String,
    /// The first three octets of the isolated /27 plus its base host number.
    base: Ipv4Addr,
    /// Host-side published DevTools port per slot.
    host_ports: Vec<u16>,
    browsers: HashMap<usize, String>,
    /// The host's networks the gateway was told to refuse.
    denied: Vec<IpNet>,
}

impl Stack {
    fn ip(&self, host: u8) -> Ipv4Addr {
        let [a, b, c, d] = self.base.octets();
        Ipv4Addr::new(a, b, c, d + host)
    }
    fn gateway_ip(&self) -> Ipv4Addr {
        self.ip(2)
    }
    fn browser_ip(&self, slot: usize) -> Ipv4Addr {
        self.ip(3 + u8::try_from(slot).unwrap_or(u8::MAX - 3))
    }
}

/// What the gateway's forwards want to see before they let anyone at DevTools, which any
/// container and local user can otherwise connect to. `Debug` never shows it.
struct ForwardSecret(String);

impl std::fmt::Debug for ForwardSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ForwardSecret(..)")
    }
}

const FORWARD_SECRET_ENV: &str = "FC_EGRESS_FORWARD_SECRET";

/// A lazily started isolated stack: one network, one gateway and up to `slots` browsers.
#[derive(Debug)]
pub struct ContainerIsolation {
    settings: IsolationSettings,
    instance: String,
    secret: ForwardSecret,
    stack: Mutex<Option<Stack>>,
}

impl ContainerIsolation {
    /// Create a handle. Nothing is started until the first browser is requested.
    #[must_use]
    pub fn new(settings: IsolationSettings) -> Self {
        let instance = format!("{:08x}", rand::random::<u32>());
        Self {
            settings,
            instance,
            secret: ForwardSecret(format!("{:032x}", rand::random::<u128>())),
            stack: Mutex::new(None),
        }
    }

    /// The runtime CLI in use.
    #[must_use]
    pub fn runtime(&self) -> &str {
        &self.settings.runtime
    }

    async fn cli(&self, args: &[&str]) -> FcResult<String> {
        run(&self.settings.runtime, args)
            .await
            .map_err(|e| egress_unavailable(&e))
    }

    async fn ensure_stack(&self, slot: &mut Option<Stack>) -> FcResult<()> {
        if slot.is_some() {
            return Ok(());
        }
        let s = &self.settings;
        if s.slots > 24 {
            return Err(FcError::internal("at most 24 browser slots are supported"));
        }
        for image in [&s.egress_image, &s.browser_image] {
            self.cli(&["image", "inspect", "--format", "{{.Id}}", image])
                .await
                .map_err(|_| {
                    egress_unavailable(&format!("container image `{image}` is not built"))
                })?;
        }
        let network = format!("ferrocrawl-iso-{}", self.instance);
        let gateway = format!("ferrocrawl-gw-{}", self.instance);
        crate::instance::sweep_stale(&s.runtime).await;
        let labels = crate::instance::label_args(&self.instance);

        // An --internal network with a subnet we choose (static addresses need one). Retry on
        // collisions with existing networks.
        let mut base = None;
        let mut last_error = String::new();
        for _ in 0..12 {
            let candidate =
                Ipv4Addr::new(10, 213, rand::random::<u8>(), rand::random::<u8>() & 0xE0);
            let subnet = format!("{candidate}/27");
            let mut args = vec!["network", "create", "--internal", "--subnet", &subnet];
            args.extend(labels.iter().map(String::as_str));
            args.push(&network);
            match run(&s.runtime, &args).await {
                Ok(_) => {
                    base = Some(candidate);
                    break;
                }
                Err(e) => last_error = e,
            }
        }
        let base = base.ok_or_else(|| egress_unavailable(&last_error))?;
        let denied = own_public_networks()
            .map_err(|e| egress_unavailable(&format!("listing this machine's networks: {e}")))?;
        let mut stack = Stack {
            denied,
            network,
            gateway,
            base,
            host_ports: Vec::new(),
            browsers: HashMap::new(),
        };

        let forwards: Vec<String> = (0..s.slots)
            .map(|i| {
                format!(
                    "0.0.0.0:{}={}:{DEVTOOLS_PORT}",
                    usize::from(FORWARD_BASE_PORT) + i,
                    stack.browser_ip(i)
                )
            })
            .collect();
        let ports: Vec<String> = s.allowed_ports.iter().map(u16::to_string).collect();
        let mut args: Vec<String> = vec![
            "create".into(),
            "--name".into(),
            stack.gateway.clone(),
            "--cap-drop".into(),
            "ALL".into(),
            "--security-opt".into(),
            "no-new-privileges".into(),
            "--read-only".into(),
            "-e".into(),
            format!("FC_EGRESS_LISTEN=0.0.0.0:{PROXY_PORT}"),
            "-e".into(),
            format!("FC_EGRESS_ALLOWED_PORTS={}", ports.join(",")),
            "-e".into(),
            format!("FC_EGRESS_FORWARDS={}", forwards.join(",")),
            "-e".into(),
            format!("FC_EGRESS_FORWARD_DENY_PEERS={base}/27"),
            // By name only: the runtime takes the value from its own environment.
            "-e".into(),
            FORWARD_SECRET_ENV.into(),
        ];
        args.extend(labels);
        if !s.allow_cidrs.is_empty() {
            // An empty value would be parsed as one (invalid) CIDR, so omit the variable.
            args.extend([
                "-e".into(),
                format!("FC_EGRESS_ALLOW_CIDRS={}", s.allow_cidrs.join(",")),
            ]);
        }
        if !s.block_private_networks {
            args.extend(["-e".into(), "FC_EGRESS_ALLOW_PRIVATE=true".into()]);
        }
        for i in 0..s.slots {
            args.extend([
                "-p".into(),
                format!("127.0.0.1:0:{}", usize::from(FORWARD_BASE_PORT) + i),
            ]);
        }
        for (name, ip) in &s.gateway_hosts {
            args.extend(["--add-host".into(), format!("{name}:{ip}")]);
        }
        args.push(s.egress_image.clone());
        args.push("--require-forward-secret".into());
        args.extend(deny_argument(&stack.denied));
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

        let started: FcResult<()> = async {
            let env = [(FORWARD_SECRET_ENV, self.secret.0.as_str())];
            run_with_env(&s.runtime, &arg_refs, &env)
                .await
                .map_err(|e| egress_unavailable(&e))?;
            let gateway_ip = stack.gateway_ip().to_string();
            self.cli(&[
                "network",
                "connect",
                "--ip",
                &gateway_ip,
                &stack.network,
                &stack.gateway,
            ])
            .await?;
            self.cli(&["start", &stack.gateway]).await?;
            for i in 0..s.slots {
                let container_port = format!("{}/tcp", usize::from(FORWARD_BASE_PORT) + i);
                // Port publishing can lag `start`, by more than ten seconds on a busy machine.
                let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
                let port = loop {
                    let mapping = self.cli(&["port", &stack.gateway, &container_port]).await;
                    let parsed = mapping.as_ref().ok().and_then(|m| {
                        m.lines()
                            .next()
                            .and_then(|line| line.rsplit(':').next())
                            .and_then(|p| p.trim().parse::<u16>().ok())
                    });
                    if let Some(port) = parsed {
                        break port;
                    }
                    let running = self
                        .cli(&["inspect", "--format", "{{.State.Running}}", &stack.gateway])
                        .await
                        .is_ok_and(|state| state == "true");
                    if !running || tokio::time::Instant::now() >= deadline {
                        let logs = self
                            .cli(&["logs", "--tail", "5", &stack.gateway])
                            .await
                            .unwrap_or_default();
                        return Err(egress_unavailable(&format!(
                            "the egress gateway {} ({})",
                            if running {
                                "published no DevTools port"
                            } else {
                                "exited at start"
                            },
                            logs.lines().last().unwrap_or("no log output")
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                };
                stack.host_ports.push(port);
            }
            Ok(())
        }
        .await;
        if let Err(e) = started {
            // A gateway that exited at start is the usual cause; its log says why.
            if let Ok(logs) = self.cli(&["logs", "--tail", "20", &stack.gateway]).await
                && !logs.is_empty()
            {
                tracing::warn!(%logs, "the egress gateway did not start");
            }
            self.remove(&stack).await;
            return Err(e);
        }
        *slot = Some(stack);
        Ok(())
    }

    /// Start (or reuse) the browser in `slot` and return its WebSocket debugger URL.
    ///
    /// `profile_dir`, when given, is mounted as Chromium's user-data directory.
    ///
    /// # Errors
    /// `BROWSER_EGRESS_UNAVAILABLE` when the boundary can't be built.
    pub async fn start_browser(&self, slot: usize, profile_dir: Option<&Path>) -> FcResult<String> {
        let mut guard = self.stack.lock().await;
        self.ensure_stack(&mut guard).await?;
        let stack = guard
            .as_mut()
            .ok_or_else(|| FcError::internal("isolated stack missing after start"))?;
        let host_port = *stack
            .host_ports
            .get(slot)
            .ok_or_else(|| FcError::internal(format!("browser slot {slot} does not exist")))?;
        let devtools = DevTools {
            addr: SocketAddr::from(([127, 0, 0, 1], host_port)),
            secret: &self.secret.0,
        };
        if stack.browsers.contains_key(&slot) {
            if let Ok(url) = debugger_url(devtools).await {
                return Ok(url);
            }
            // The browser died: replace it.
            if let Some(name) = stack.browsers.remove(&slot) {
                let _ = self.cli(&["rm", "-f", &name]).await;
            }
        }
        let name = format!("ferrocrawl-br-{}-{slot}", self.instance);
        let ip = stack.browser_ip(slot).to_string();
        let proxy = format!("FC_PROXY=http://{}:{PROXY_PORT}", stack.gateway_ip());
        let extra = format!(
            "FC_CHROMIUM_EXTRA_ARGS={}",
            self.settings.chromium_extra_args
        );
        let labels = crate::instance::label_args(&self.instance);
        let mut args: Vec<&str> = vec![
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--network",
            &stack.network,
            "--ip",
            &ip,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "2048",
            "--memory",
            &self.settings.browser_memory,
            "--shm-size",
            "1g",
            "-e",
            &proxy,
            "-e",
            &extra,
        ];
        args.extend(labels.iter().map(String::as_str));
        let mount;
        if let Some(dir) = profile_dir {
            mount = format!("{}:/data/profile", dir.display());
            args.extend(["-v", &mount]);
        }
        args.push(&self.settings.browser_image);
        self.cli(&args).await?;
        stack.browsers.insert(slot, name.clone());

        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        loop {
            if let Ok(url) = debugger_url(devtools).await {
                return Ok(url);
            }
            if tokio::time::Instant::now() >= deadline {
                let logs = self
                    .cli(&["logs", "--tail", "20", &name])
                    .await
                    .unwrap_or_default();
                tracing::warn!(%logs, "the isolated browser did not become ready");
                let _ = self.cli(&["rm", "-f", &name]).await;
                stack.browsers.remove(&slot);
                return Err(egress_unavailable("the isolated browser did not start"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Stop the browser in `slot` (its container and anything not persisted in a mounted
    /// profile are discarded).
    pub async fn stop_browser(&self, slot: usize) {
        let mut guard = self.stack.lock().await;
        if let Some(stack) = guard.as_mut()
            && let Some(name) = stack.browsers.remove(&slot)
        {
            let _ = self.cli(&["rm", "-f", &name]).await;
        }
    }

    async fn remove(&self, stack: &Stack) {
        for name in stack.browsers.values() {
            let _ = self.cli(&["rm", "-f", name]).await;
        }
        let _ = self.cli(&["rm", "-f", &stack.gateway]).await;
        let _ = self.cli(&["network", "rm", &stack.network]).await;
    }

    /// Whether this machine joined a network since the gateway was started, which the gateway
    /// therefore does not refuse.
    pub async fn is_outdated(&self) -> bool {
        match self.stack.lock().await.as_ref() {
            None => false,
            Some(stack) => own_public_networks().map_or(true, |now| {
                now.iter().any(|net| !stack.denied.contains(net))
            }),
        }
    }

    /// Stop every container and remove the network.
    pub async fn shutdown(&self) {
        let stack = self.stack.lock().await.take();
        if let Some(stack) = stack {
            self.remove(&stack).await;
        }
    }
}

impl Drop for ContainerIsolation {
    /// Best-effort synchronous cleanup so a dropped handle (e.g. a failed test) leaks nothing.
    fn drop(&mut self) {
        let Some(stack) = self.stack.get_mut().take() else {
            return;
        };
        let mut names: Vec<String> = stack.browsers.into_values().collect();
        names.push(stack.gateway);
        let _ = std::process::Command::new(&self.settings.runtime)
            .arg("rm")
            .arg("-f")
            .args(&names)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new(&self.settings.runtime)
            .args(["network", "rm", &stack.network])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Where a principal's named profile lives under `profiles_dir`.
///
/// Names are caller-controlled, so the path is built from hashes, never from the raw strings.
#[must_use]
pub fn profile_path(profiles_dir: &Path, principal: &str, name: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hex = |s: &str| -> String {
        Sha256::digest(s.as_bytes())
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    profiles_dir.join(hex(principal)).join(hex(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_none_and_unbuilt_back_ends_mean_no_runtime() {
        for sandbox in ["none", "nsjail", "bwrap", "nonsense"] {
            assert_eq!(detect_runtime(sandbox).await, None, "{sandbox}");
        }
    }

    #[tokio::test]
    async fn a_missing_runtime_binary_reports_the_documented_error() {
        let mut settings =
            IsolationSettings::from_config(&Config::default(), "definitely-not-a-runtime");
        settings.slots = 1;
        let iso = ContainerIsolation::new(settings);
        let err = iso.start_browser(0, None).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::BrowserEgressUnavailable);
        assert_eq!(err.code.as_str(), "BROWSER_EGRESS_UNAVAILABLE");
    }

    #[tokio::test]
    async fn a_gateway_that_misses_a_network_is_outdated() {
        let settings =
            IsolationSettings::from_config(&Config::default(), "definitely-not-a-runtime");
        let own = own_public_networks().unwrap();
        let iso = ContainerIsolation::new(settings);
        assert!(!iso.is_outdated().await, "nothing runs");
        // What a Wi-Fi left behind does not matter; what was joined does.
        let mut known = own.clone();
        known.push("2600:1:2:3::/64".parse().unwrap());
        for (denied, outdated) in [(known, false), (Vec::new(), !own.is_empty())] {
            *iso.stack.lock().await = Some(Stack {
                network: "none".into(),
                gateway: "none".into(),
                base: Ipv4Addr::new(10, 213, 0, 0),
                host_ports: Vec::new(),
                browsers: HashMap::new(),
                denied,
            });
            assert_eq!(iso.is_outdated().await, outdated);
        }
    }

    #[test]
    fn profile_paths_are_scoped_per_principal_and_never_contain_raw_names() {
        let root = Path::new("/p");
        let a = profile_path(root, "alice", "../../etc");
        let b = profile_path(root, "bob", "../../etc");
        assert_ne!(a, b);
        assert!(a.starts_with(root));
        assert!(!a.to_string_lossy().contains(".."));
        assert_eq!(a, profile_path(root, "alice", "../../etc"));
    }
}
