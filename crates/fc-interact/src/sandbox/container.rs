//! The container sandbox.
//!
//! A sandbox has **no network at all** (`--network none`): its one channel is the frame protocol
//! on stdin/stdout, so the only things it can reach are the two services ferrocrawl splices into
//! that channel. It has no host mounts, a read-only root, dropped capabilities, and CPU, memory,
//! process and file limits. Its stdin is ours: if ferrocrawl dies, the shim sees the end of input
//! and the container removes itself; `sweep_stale` covers the rest.

use std::sync::Arc;
use std::time::Duration;

use fc_browser::instance::label_args;
use fc_browser::{detect_runtime, instance};
use fc_core::config::{Config, InteractConfig};
use fc_core::sandbox::{
    CodeOutput, CodeRun, Sandbox, SandboxDialer, SandboxHandle, sandbox_unavailable,
};
use fc_core::{FcError, FcResult};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, OnceCell};

use super::mux::Multiplexer;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// Limits of one sandbox container.
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxLimits {
    pub image: String,
    pub memory: String,
    pub cpus: f64,
    pub pids: u32,
    pub max_output: usize,
}

impl SandboxLimits {
    /// From `[interact]`.
    #[must_use]
    pub fn from_config(config: &InteractConfig) -> Self {
        Self {
            image: config.sandbox_image.clone(),
            memory: config.sandbox_memory.clone(),
            cpus: config.sandbox_cpus,
            pids: config.sandbox_pids,
            max_output: config.max_output_bytes,
        }
    }

    /// The whole command line that starts a sandbox named `name`.
    #[must_use]
    pub fn run_args(&self, name: &str, labels: &[String]) -> Vec<String> {
        let (cpus, pids) = (self.cpus.to_string(), self.pids.to_string());
        let fixed = [
            "run",
            "-i",
            "--rm",
            "--pull",
            "never",
            "--name",
            name,
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,size=128m,mode=1777",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--ipc",
            "private",
            "--memory",
            &self.memory,
            "--memory-swap",
            &self.memory,
            "--cpus",
            &cpus,
            "--pids-limit",
            &pids,
            "--ulimit",
            "nofile=1024:1024",
            "--ulimit",
            "core=0",
            // The frame stream carries page content and code output; it must not be logged.
            "--log-driver",
            "none",
        ];
        fixed
            .into_iter()
            .map(str::to_string)
            .chain(labels.iter().cloned())
            .chain([self.image.clone()])
            .collect()
    }
}

/// Starts sandbox containers with the runtime `security.sandbox` selects.
#[derive(Debug)]
pub struct ContainerSandbox {
    selector: String,
    limits: SandboxLimits,
    runtime: OnceCell<Option<String>>,
}

impl ContainerSandbox {
    /// From configuration. The runtime is looked for on first use.
    #[must_use]
    pub fn new(config: &Config) -> Self {
        Self {
            selector: config.security.sandbox.clone(),
            limits: SandboxLimits::from_config(&config.interact),
            runtime: OnceCell::new(),
        }
    }

    async fn runtime(&self) -> Result<&str, String> {
        self.runtime
            .get_or_init(|| async {
                let runtime = detect_runtime(&self.selector).await?;
                instance::sweep_stale(&runtime).await;
                Some(runtime)
            })
            .await
            .as_deref()
            .ok_or_else(|| match self.selector.as_str() {
                "none" => "`security.sandbox = \"none\"` disables it".to_string(),
                _ => "no container runtime is installed and running".to_string(),
            })
    }
}

async fn cli(runtime: &str, args: &[&str]) -> bool {
    let command = Command::new(runtime)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(CLI_TIMEOUT, command).await,
        Ok(Ok(status)) if status.success()
    )
}

#[async_trait::async_trait]
impl Sandbox for ContainerSandbox {
    async fn availability(&self) -> Result<(), String> {
        let runtime = self.runtime().await?;
        if cli(runtime, &["image", "inspect", &self.limits.image]).await {
            Ok(())
        } else {
            Err(format!(
                "container image `{}` is not built",
                self.limits.image
            ))
        }
    }

    async fn start(&self, dialer: Arc<dyn SandboxDialer>) -> FcResult<Box<dyn SandboxHandle>> {
        self.availability()
            .await
            .map_err(|e| sandbox_unavailable(&e))?;
        let runtime = self
            .runtime()
            .await
            .map_err(|e| sandbox_unavailable(&e))?
            .to_string();
        let id = format!("{:016x}", rand::random::<u64>());
        let name = format!("ferrocrawl-sbx-{id}");
        let mut child = Command::new(&runtime)
            .args(self.limits.run_args(&name, &label_args(&id)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                tracing::error!(error = %e, "starting the code sandbox");
                sandbox_unavailable("the container runtime could not be started")
            })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(FcError::internal("the sandbox has no pipes"));
        };
        let starting = Multiplexer::start(stdout, stdin, dialer, self.limits.max_output);
        let mux = match tokio::time::timeout(START_TIMEOUT, starting).await {
            Ok(Ok(mux)) => mux,
            _ => {
                cli(&runtime, &["rm", "-f", &name]).await;
                return Err(sandbox_unavailable("the sandbox container did not start"));
            }
        };
        Ok(Box::new(ContainerHandle {
            runtime,
            name,
            mux,
            child: Mutex::new(child),
        }))
    }
}

#[derive(Debug)]
struct ContainerHandle {
    runtime: String,
    name: String,
    mux: Multiplexer,
    child: Mutex<Child>,
}

#[async_trait::async_trait]
impl SandboxHandle for ContainerHandle {
    async fn run(&self, run: &CodeRun) -> FcResult<CodeOutput> {
        let (output, obeyed) = self.mux.run(run).await?;
        if !obeyed {
            self.stop().await;
        }
        Ok(output)
    }

    fn is_alive(&self) -> bool {
        self.mux.is_alive()
    }

    async fn stop(&self) {
        cli(&self.runtime, &["rm", "-f", &self.name]).await;
        let mut child = self.child.lock().await;
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_is_locked_down() {
        let limits = SandboxLimits::from_config(&InteractConfig::default());
        let args = limits.run_args("box", &["--label".into(), "a=b".into()]);
        let has = |flag: &str, value: &str| {
            args.windows(2)
                .any(|pair| pair[0] == flag && pair[1] == value)
        };
        assert!(has("--network", "none"));
        assert!(has("--cap-drop", "ALL"));
        assert!(has("--security-opt", "no-new-privileges"));
        assert!(has("--memory", "512m") && has("--memory-swap", "512m"));
        assert!(has("--cpus", "1") && has("--pids-limit", "256"));
        assert!(has("--log-driver", "none"));
        assert!(has("--label", "a=b"));
        assert!(args.iter().any(|a| a == "--read-only"));
        for mount in [
            "-v",
            "--volume",
            "--mount",
            "--privileged",
            "-p",
            "--env-file",
        ] {
            assert!(!args.iter().any(|a| a == mount), "{mount}");
        }
        assert_eq!(
            args.last().map(String::as_str),
            Some("ferrocrawl-sandbox:latest")
        );
    }

    #[tokio::test]
    async fn without_a_runtime_code_is_refused_with_the_documented_error() {
        #[derive(Debug)]
        struct Nothing;
        #[async_trait::async_trait]
        impl SandboxDialer for Nothing {
            async fn dial(
                &self,
                _: fc_core::sandbox::SandboxService,
            ) -> FcResult<Box<dyn fc_core::sandbox::SandboxStream>> {
                Err(FcError::internal("unused"))
            }
        }
        for sandbox in ["none", "bwrap"] {
            let mut config = Config::default();
            config.security.sandbox = sandbox.into();
            let sandbox = ContainerSandbox::new(&config);
            assert!(sandbox.availability().await.is_err());
            let err = sandbox.start(Arc::new(Nothing)).await.unwrap_err();
            assert_eq!(err.code.as_str(), "SANDBOX_UNAVAILABLE");
            assert_eq!(err.code.http_status(), 503);
        }
    }
}
