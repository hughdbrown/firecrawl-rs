//! Running the container CLI.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Output kept from a container command; the tools are chatty and untrusted.
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
/// Limit for housekeeping commands (create, inspect, remove).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// A finished command.
#[derive(Debug)]
pub(crate) struct Finished {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The container runtime the configuration asks for, if it is installed and running.
pub(crate) async fn detect(sandbox: &str) -> Option<String> {
    let candidates: &[&str] = match sandbox {
        "auto" => &["docker", "podman"],
        "docker" => &["docker"],
        "podman" => &["podman"],
        _ => &[],
    };
    for candidate in candidates {
        if cli(candidate, &["version", "--format", "{{.Server.Version}}"])
            .await
            .is_ok()
        {
            return Some((*candidate).to_string());
        }
    }
    None
}

async fn capped(stream: Option<impl AsyncRead + Unpin>) -> String {
    let mut out = Vec::new();
    if let Some(mut stream) = stream {
        let _ = (&mut stream)
            .take(MAX_OUTPUT_BYTES)
            .read_to_end(&mut out)
            .await;
        // Keep draining so the command can't block on a full pipe.
        let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Run a command to completion, without a time limit of its own.
pub(crate) async fn run<S: AsRef<str>>(bin: &str, args: &[S]) -> Result<Finished, String> {
    let mut child = Command::new(bin)
        .args(args.iter().map(AsRef::as_ref))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("running `{bin}`: {e}"))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (stdout, stderr, status) = tokio::join!(capped(stdout), capped(stderr), child.wait());
    let status = status.map_err(|e| format!("waiting for `{bin}`: {e}"))?;
    Ok(Finished {
        code: status.code(),
        stdout,
        stderr,
    })
}

/// Run a short housekeeping command; its trimmed stdout, or why it failed.
pub(crate) async fn cli<S: AsRef<str>>(bin: &str, args: &[S]) -> Result<String, String> {
    let verb = args.first().map_or("", AsRef::as_ref).to_owned();
    let finished = tokio::time::timeout(COMMAND_TIMEOUT, run(bin, args))
        .await
        .map_err(|_| format!("`{bin} {verb}` timed out"))??;
    if finished.code == Some(0) {
        Ok(finished.stdout.trim().to_owned())
    } else {
        Err(format!("`{bin} {verb}` failed: {}", finished.stderr.trim()))
    }
}

/// Stream a command's stdout into `path`. Returns the size, or `None` past `limit`.
pub(crate) async fn into_file<S: AsRef<str>>(
    bin: &str,
    args: &[S],
    path: &Path,
    limit: u64,
) -> Result<Option<u64>, String> {
    let mut child = Command::new(bin)
        .args(args.iter().map(AsRef::as_ref))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("running `{bin}`: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("`{bin}` has no stdout"))?;
    let copied: std::io::Result<u64> = async {
        let mut file = tokio::fs::File::create(path).await?;
        let copied = tokio::io::copy(&mut stdout.take(limit.saturating_add(1)), &mut file).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        Ok(copied)
    }
    .await;
    let copied = copied.map_err(|e| format!("receiving a file from `{bin}`: {e}"))?;
    if copied > limit {
        return Ok(None);
    }
    let status = child
        .wait()
        .await
        .map_err(|e| format!("waiting for `{bin}`: {e}"))?;
    if status.success() {
        Ok(Some(copied))
    } else {
        Err(format!("`{bin}` exited with {status}"))
    }
}

/// Best-effort synchronous cleanup, for destructors.
pub(crate) fn blocking(bin: &str, args: &[String]) {
    let _ = std::process::Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
