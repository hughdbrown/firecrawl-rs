//! The container sandbox itself, without a browser (`PROMPT.md` §1.6, M12).
//!
//! Gated: `just images-sandbox`, then
//! `FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-interact --run-ignored only`.
#![allow(clippy::unwrap_used, reason = "integration tests fail on setup errors")]

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_core::config::Config;
use fc_core::sandbox::{
    CodeLanguage, CodeOutput, CodeRun, Sandbox as _, SandboxDialer, SandboxHandle, SandboxService,
    SandboxStream,
};
use fc_core::{ErrorCode, FcError, FcResult};
use fc_interact::sandbox::ContainerSandbox;

#[derive(Debug)]
struct Nothing;

#[async_trait::async_trait]
impl SandboxDialer for Nothing {
    async fn dial(&self, _: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
        Err(FcError::internal("refused"))
    }
}

async fn run(sandbox: &dyn SandboxHandle, code: &str, secs: u64) -> FcResult<CodeOutput> {
    sandbox
        .run(&CodeRun {
            language: CodeLanguage::Bash,
            code: code.into(),
            timeout: Duration::from_secs(secs),
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn a_sandbox_is_bounded_and_dies_with_its_session() {
    assert_eq!(
        std::env::var("FERROCRAWL_BROWSER_TESTS").as_deref(),
        Ok("1"),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-container suites"
    );
    let mut config = Config::default();
    config.interact.max_output_bytes = 1000;
    config.interact.sandbox_memory = "256m".into();
    config.interact.sandbox_pids = 64;
    let factory = ContainerSandbox::new(&config);
    factory.availability().await.unwrap();
    let sandbox = factory.start(Arc::new(Nothing)).await.unwrap();
    let sandbox = sandbox.as_ref();

    let out = run(sandbox, "echo out; echo err >&2; exit 3", 10)
        .await
        .unwrap();
    assert_eq!(
        (out.stdout.as_str(), out.stderr.as_str()),
        ("out\n", "err\n")
    );
    assert_eq!((out.exit_code, out.killed), (Some(3), false));
    // Output is cut, and says so.
    let out = run(sandbox, "head -c 100000 /dev/zero | tr '\\0' x", 10)
        .await
        .unwrap();
    assert!(out.stdout.len() < 1100 && out.stdout.ends_with("[output truncated]\n"));
    // Neither a fork bomb nor a background process outlives its run.
    let started = Instant::now();
    let out = run(sandbox, "sleep 100 & f() { f | f & }; f; wait", 2)
        .await
        .unwrap();
    assert!(out.killed && started.elapsed() < Duration::from_secs(10));
    let out = run(sandbox, "grep -l sleep /proc/[0-9]*/comm | wc -l", 10)
        .await
        .unwrap();
    assert_eq!(out.stdout.trim(), "0");
    // A service the session does not offer is a closed connection.
    let out = run(
        sandbox,
        "curl -sS -m 5 http://127.0.0.1:9222/json; echo $?",
        10,
    )
    .await
    .unwrap();
    assert_ne!(out.stdout.trim(), "0");
    // Memory.
    let out = run(sandbox, "python3 -c 'x = bytearray(600 << 20)'", 20)
        .await
        .unwrap();
    assert_ne!(out.exit_code, Some(0));

    // Code that takes the sandbox down has an unknown outcome, and is not run again.
    let kill = "for p in /proc/[0-9]*; do grep -q shim $p/cmdline && kill -9 ${p#/proc/}; done; \
                sleep 10";
    let lost = run(sandbox, kill, 20).await.unwrap_err();
    assert_eq!(lost.code, ErrorCode::ActionOutcomeUnknown);
    assert!(!sandbox.is_alive());
    sandbox.stop().await;

    let second = factory.start(Arc::new(Nothing)).await.unwrap();
    let name = run(second.as_ref(), "cat /etc/hostname", 10)
        .await
        .unwrap()
        .stdout;
    second.stop().await;
    let gone = Command::new("docker")
        .args(["inspect", name.trim()])
        .output()
        .unwrap();
    assert!(!gone.status.success(), "its container is removed");
}
