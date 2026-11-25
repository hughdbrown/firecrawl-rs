//! The parser pool: bounded, killable, and unimpressed by workers that misbehave. The workers
//! here are small shell scripts; `ferrocrawl/tests/parse_worker.rs` covers the real one.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use fc_core::config::Config;
use fc_core::scrape::Parsers;
use fc_docparse::{DocumentPool, DocumentSource, FailureKind, ParseRequest};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

fn shell(config: &Config, script: &str) -> DocumentPool {
    DocumentPool::with_worker(
        config,
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), script.into()],
    )
}

fn request(bytes: &'static [u8], limit: Duration) -> ParseRequest {
    ParseRequest {
        source: DocumentSource::Bytes(Bytes::from_static(bytes)),
        filename: Some("a.txt".into()),
        content_type: None,
        parsers: Parsers::default(),
        max_input_bytes: 1024,
        deadline: Instant::now() + limit,
    }
}

const LONG: Duration = Duration::from_secs(30);

fn alive(pid_file: &Path) -> bool {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn assert_dies(pid_file: &Path) {
    for _ in 0..50 {
        if !alive(pid_file) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the process survived");
}

/// A worker that never answers and whose own child would outlive it.
fn hung(dir: &Path) -> String {
    format!(
        "sleep 300 & echo $! > {0}/child; echo $$ > {0}/worker; wait",
        dir.display()
    )
}

#[tokio::test]
async fn a_hung_worker_and_its_children_are_killed_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let pool = shell(&Config::default(), &hung(dir.path()));
    let started = Instant::now();
    let failure = pool
        .parse(
            request(b"x", Duration::from_millis(700)),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_dies(&dir.path().join("worker")).await;
    assert_dies(&dir.path().join("child")).await;
}

#[tokio::test]
async fn cancellation_and_dropping_kill_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let pool = shell(&Config::default(), &hung(dir.path()));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.cancel();
    });
    let failure = pool.parse(request(b"x", LONG), &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::Cancelled);
    assert_dies(&dir.path().join("child")).await;

    // A client that disconnects drops the request future.
    let dropped = tempfile::tempdir().unwrap();
    let pool = shell(&Config::default(), &hung(dropped.path()));
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        pool.parse(request(b"x", LONG), &CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert_dies(&dropped.path().join("worker")).await;
    assert_dies(&dropped.path().join("child")).await;
}

#[tokio::test]
async fn crashes_garbage_and_floods_are_failures_not_hangs() {
    for (script, kind) in [
        ("kill -9 $$", FailureKind::Crashed),
        ("exit 3", FailureKind::Crashed),
        ("cat > /dev/null; echo not-json", FailureKind::Internal),
        (
            "cat > /dev/null; echo '{\"probe\":[]}'",
            FailureKind::Internal,
        ),
        (
            "cat > /dev/null; head -c 140000000 /dev/zero",
            FailureKind::TooLarge,
        ),
    ] {
        let failure = shell(&Config::default(), script)
            .parse(request(b"x", LONG), &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(failure.kind, kind, "{script}: {failure}");
        assert!(!failure.message.contains("/bin/sh"));
    }
    let missing = DocumentPool::with_worker(
        &Config::default(),
        PathBuf::from("/nonexistent/worker"),
        Vec::new(),
    );
    let failure = missing
        .parse(request(b"x", LONG), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::Internal);
    assert!(!failure.message.contains("nonexistent"));
}

#[tokio::test]
async fn the_number_of_parser_processes_is_bounded() {
    let mut config = Config::default();
    config.budgets.max_parser_processes = 2;
    config.fetch.timeouts_ms.queue = 300;
    let pool = shell(&config, "sleep 300");
    let cancel = CancellationToken::new();
    let mut running = Vec::new();
    for _ in 0..2 {
        let (pool, cancel) = (pool.clone(), cancel.clone());
        running.push(tokio::spawn(async move {
            pool.parse(request(b"x", LONG), &cancel).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pool.active(), 2);
    let busy = pool.parse(request(b"x", LONG), &cancel).await.unwrap_err();
    assert_eq!(busy.kind, FailureKind::Busy);
    // A request whose own deadline comes first timed out; it was not refused.
    let late = pool
        .parse(request(b"x", Duration::from_millis(100)), &cancel)
        .await
        .unwrap_err();
    assert_eq!(late.kind, FailureKind::TimedOut);
    cancel.cancel();
    for task in running {
        assert_eq!(
            task.await.unwrap().unwrap_err().kind,
            FailureKind::Cancelled
        );
    }
    assert_eq!(pool.active(), 0);
    // The slots are free again: this one starts, and only then runs out of time.
    let failure = pool
        .parse(
            request(b"x", Duration::from_secs(1)),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::TimedOut);
}

#[tokio::test]
async fn workers_inherit_no_environment_but_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("env");
    // `cargo test` sets plenty of variables; none of them may reach the worker.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    let _ = shell(
        &Config::default(),
        &format!("env > {}; exit 1", out.display()),
    )
    .parse(request(b"x", LONG), &CancellationToken::new())
    .await;
    let env = std::fs::read_to_string(out).unwrap();
    let names: Vec<&str> = env
        .lines()
        .filter_map(|l| l.split_once('=').map(|(name, _)| name))
        // Set by the shell itself.
        .filter(|n| {
            !matches!(
                *n,
                "PWD" | "SHLVL" | "_" | "OLDPWD" | "__CF_USER_TEXT_ENCODING"
            )
        })
        .collect();
    assert_eq!(names, ["PATH"], "{env}");
}

#[tokio::test]
async fn in_process_parsing_works_and_honors_limits() {
    let pool = DocumentPool::in_process(&Config::default());
    let cancel = CancellationToken::new();
    let parsed = pool.parse(request(b"hello", LONG), &cancel).await.unwrap();
    assert_eq!(parsed.markdown, "hello");
    let mut big = request(b"hello", LONG);
    big.max_input_bytes = 4;
    let failure = pool.parse(big, &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::TooLarge);
    assert!(pool.probe_worker().await.is_err());
    // A file source reads the same.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "from disk").unwrap();
    let mut spooled = request(b"", LONG);
    spooled.source = DocumentSource::File(file.path().to_path_buf());
    let parsed = pool.parse(spooled, &cancel).await.unwrap();
    assert_eq!(parsed.markdown, "from disk");
}
