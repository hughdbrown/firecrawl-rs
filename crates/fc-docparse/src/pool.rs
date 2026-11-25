//! The parent side: a bounded pool of parser processes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use fc_core::config::{BudgetConfig, Config, OcrConfig};
use fc_core::scrape::Parsers;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::format::FormatInfo;
use crate::options::{CancelFlag, ParseOptions};
use crate::output::ParsedOutput;
use crate::supported_formats;
use crate::worker::{FailureKind, Header, ParseFailure, ProcessLimits, Response};

/// Largest response accepted from a worker.
const MAX_OUTPUT_BYTES: u64 = 128 * 1024 * 1024;
/// How long an OCR availability check is trusted.
const PROBE_TTL: Duration = Duration::from_secs(60);

/// The document to parse.
#[derive(Debug, Clone)]
pub enum DocumentSource {
    /// Held in memory (every zero-data-retention request).
    Bytes(Bytes),
    /// Spooled to a temporary file owned by the caller.
    File(PathBuf),
}

/// One document and how to parse it.
#[derive(Debug, Clone)]
pub struct ParseRequest {
    pub source: DocumentSource,
    /// Upload name or last URL path segment; only its extension matters.
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub parsers: Parsers,
    /// Input size limit for this request.
    pub max_input_bytes: u64,
    /// When the parse is abandoned and its process killed.
    pub deadline: Instant,
}

#[derive(Debug)]
enum Backend {
    /// Parse on the blocking pool. A runaway parse keeps its thread: library use and tests only.
    InProcess,
    /// Parse in a child process that can be killed.
    Process {
        program: PathBuf,
        args: Vec<OsString>,
    },
}

#[derive(Debug)]
struct Inner {
    backend: Backend,
    permits: Arc<Semaphore>,
    queue: Duration,
    budgets: BudgetConfig,
    ocr: OcrConfig,
    probe: Mutex<Option<(Instant, bool)>>,
}

/// Parses documents, at most `budgets.max_parser_processes` at a time.
#[derive(Debug, Clone)]
pub struct DocumentPool {
    inner: Arc<Inner>,
}

impl DocumentPool {
    /// Parse in this process. A document that hangs a parser can't be killed this way, so the
    /// server and CLI use [`DocumentPool::with_worker`]; this is for embedding and tests.
    #[must_use]
    pub fn in_process(config: &Config) -> Self {
        Self::build(config, Backend::InProcess)
    }

    /// Parse each document in a fresh `program args...` process speaking the
    /// [`crate::worker`] protocol.
    #[must_use]
    pub fn with_worker(config: &Config, program: PathBuf, args: Vec<OsString>) -> Self {
        Self::build(config, Backend::Process { program, args })
    }

    fn build(config: &Config, backend: Backend) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                permits: Arc::new(Semaphore::new(config.budgets.max_parser_processes.max(1))),
                queue: Duration::from_millis(config.fetch.timeouts_ms.queue),
                budgets: config.budgets.clone(),
                ocr: config.ocr.clone(),
                probe: Mutex::new(None),
            }),
        }
    }

    /// Parses running right now (the `ferrocrawl_parser_processes` gauge).
    #[must_use]
    pub fn active(&self) -> usize {
        self.inner.budgets.max_parser_processes.max(1) - self.inner.permits.available_permits()
    }

    /// Why OCR can't run, if it can't.
    ///
    /// # Errors
    /// The reason, worded for an operator.
    pub async fn ocr_status(&self) -> Result<(), String> {
        let ocr = self.inner.ocr.clone();
        tokio::task::spawn_blocking(move || crate::ocr::probe(&ocr).map_err(|e| e.to_string()))
            .await
            .unwrap_or_else(|_| Err("the OCR check failed".into()))
    }

    /// The formats this process can parse right now (`GET /v2/parse/formats`).
    pub async fn formats(&self) -> Vec<FormatInfo> {
        let cached = self.inner.probe.lock().ok().and_then(|p| *p);
        let available = match cached {
            Some((at, available)) if at.elapsed() < PROBE_TTL => available,
            _ => {
                let available = self.ocr_status().await.is_ok();
                if let Ok(mut slot) = self.inner.probe.lock() {
                    *slot = Some((Instant::now(), available));
                }
                available
            }
        };
        supported_formats(available)
    }

    /// Parse one document.
    ///
    /// # Errors
    /// A [`ParseFailure`]; in particular `Busy` when no slot became free within
    /// `fetch.timeouts_ms.queue`, `TimedOut` at the deadline and `Cancelled`. In the process
    /// backend the parser is dead by the time the last two are returned.
    pub async fn parse(
        &self,
        request: ParseRequest,
        cancel: &CancellationToken,
    ) -> Result<ParsedOutput, ParseFailure> {
        let permit = self.slot(request.deadline, cancel).await?;
        let mut options = ParseOptions::from_request(&request.parsers, &self.inner.budgets);
        options.limits.max_input_bytes = request.max_input_bytes;
        let header = Header::new(
            request.filename.as_deref(),
            request.content_type.as_deref(),
            &options,
            &self.inner.ocr,
        );
        match &self.inner.backend {
            Backend::InProcess => in_process(header, request, permit, cancel).await,
            Backend::Process { program, args } => {
                let limits = self.process_limits(request.deadline);
                let response = bounded(
                    request.deadline,
                    cancel,
                    exchange(program, args, header, limits, &request.source),
                )
                .await??;
                drop(permit);
                match response {
                    Response::Parsed(output) => Ok(*output),
                    Response::Failed(failure) => Err(failure),
                    Response::Probe(_) => Err(internal("the parser answered something else")),
                }
            }
        }
    }

    /// Check whether a worker can open additional files, sockets or process pipes, or exceed its memory, after
    /// applying resource limits. This is a resource-limit diagnostic, not a sandbox test.
    ///
    /// # Errors
    /// When the worker can't be run (or parsing is in-process).
    pub async fn probe_worker(&self) -> Result<Vec<String>, String> {
        let Backend::Process { program, args } = &self.inner.backend else {
            return Err("documents are parsed in-process".into());
        };
        let mut header = Header::new(None, None, &ParseOptions::default(), &self.inner.ocr);
        header.probe = true;
        let deadline = Instant::now() + Duration::from_secs(30);
        let source = DocumentSource::Bytes(Bytes::new());
        let limits = self.process_limits(deadline);
        match bounded(
            deadline,
            &CancellationToken::new(),
            exchange(program, args, header, limits, &source),
        )
        .await
        {
            Ok(Ok(Response::Probe(possible))) => Ok(possible),
            Ok(Ok(_)) => Err("the parser worker answered something else".into()),
            Ok(Err(e)) | Err(e) => Err(e.message),
        }
    }

    fn process_limits(&self, deadline: Instant) -> ProcessLimits {
        let wall = deadline.saturating_duration_since(Instant::now()).as_secs() + 1;
        let cores = std::thread::available_parallelism().map_or(1, usize::from) as u64;
        ProcessLimits {
            cpu_secs: wall.saturating_mul(cores),
            memory_bytes: self.inner.budgets.max_parser_memory_bytes,
        }
    }

    async fn slot(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<OwnedSemaphorePermit, ParseFailure> {
        let queue_until = Instant::now() + self.inner.queue;
        let acquire = self.inner.permits.clone().acquire_owned();
        tokio::select! {
            () = cancel.cancelled() => Err(cancelled()),
            result = tokio::time::timeout_at(deadline.min(queue_until), acquire) => match result {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(_)) => Err(internal("the parser pool is closed")),
                Err(_) if deadline <= queue_until => Err(timed_out()),
                Err(_) => Err(ParseFailure::new(
                    FailureKind::Busy,
                    "Concurrency limit reached: every document parser is busy",
                )),
            },
        }
    }
}

fn internal(message: &str) -> ParseFailure {
    tracing::error!("{message}");
    ParseFailure::new(FailureKind::Internal, "Internal Server Error")
}

fn cancelled() -> ParseFailure {
    ParseFailure::new(FailureKind::Cancelled, "request cancelled")
}

fn timed_out() -> ParseFailure {
    ParseFailure::new(
        FailureKind::TimedOut,
        "Request Timeout: the document was not parsed within `timeout`",
    )
}

/// Run `work` until the deadline or cancellation; dropping it kills its process.
async fn bounded<T>(
    deadline: Instant,
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> Result<T, ParseFailure> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled()),
        result = tokio::time::timeout_at(deadline, work) => result.map_err(|_| timed_out()),
    }
}

async fn in_process(
    header: Header,
    request: ParseRequest,
    permit: OwnedSemaphorePermit,
    cancel: &CancellationToken,
) -> Result<ParsedOutput, ParseFailure> {
    let flag = CancelFlag::new();
    let worker_flag = flag.clone();
    let source = request.source;
    let parse = tokio::task::spawn_blocking(move || {
        // The slot stays taken until the thread is really done.
        let _permit = permit;
        let bytes = match source {
            DocumentSource::Bytes(bytes) => bytes,
            DocumentSource::File(path) => std::fs::read(&path)
                .map(Bytes::from)
                .map_err(|_| internal("reading a spooled document"))?,
        };
        header.parse(&bytes, worker_flag)
    });
    let result = bounded(request.deadline, cancel, parse).await;
    if result.is_err() {
        flag.cancel();
    }
    result?.unwrap_or_else(|_| {
        Err(ParseFailure::new(
            FailureKind::Crashed,
            "the document parser failed on this file",
        ))
    })
}

/// Kills the worker's whole process group (the worker and, with tesseract, its child).
struct KillGroup(Option<Pid>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

fn spawn(program: &Path, args: &[OsString]) -> std::io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Library diagnostics can quote the document; nothing from the worker is logged.
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    // Only for finding `tesseract`.
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command.spawn()
}

async fn exchange(
    program: &Path,
    args: &[OsString],
    mut header: Header,
    limits: ProcessLimits,
    source: &DocumentSource,
) -> Result<Response, ParseFailure> {
    header.process = Some(limits);
    let header = serde_json::to_vec(&header).map_err(|_| internal("encoding a parse request"))?;
    let header_len =
        u32::try_from(header.len()).map_err(|_| internal("the parse request is too large"))?;
    let mut child = spawn(program, args).map_err(|e| {
        tracing::error!(error = %e, "starting the document parser process");
        ParseFailure::new(
            FailureKind::Internal,
            "the document parser could not be started",
        )
    })?;
    let mut group = KillGroup(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw),
    );
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(internal("the document parser has no pipes"));
    };
    let send = async move {
        // A worker that stops reading early still answers, so write errors are not failures.
        let sent: std::io::Result<()> = async {
            stdin.write_all(&header_len.to_be_bytes()).await?;
            stdin.write_all(&header).await?;
            match source {
                DocumentSource::Bytes(bytes) => stdin.write_all(bytes).await?,
                DocumentSource::File(path) => {
                    let mut file = tokio::fs::File::open(path).await?;
                    tokio::io::copy(&mut file, &mut stdin).await?;
                }
            }
            stdin.shutdown().await
        }
        .await;
        if let Err(e) = sent {
            tracing::debug!(error = %e, "sending a document to its parser");
        }
    };
    let receive = async {
        let mut out = Vec::new();
        stdout
            .take(MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut out)
            .await
            .map(|_| out)
    };
    let ((), received) = tokio::join!(send, receive);
    let out = received.map_err(|_| internal("reading from the document parser"))?;
    if out.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(ParseFailure::new(
            FailureKind::TooLarge,
            "the parsed document exceeds the output limit",
        ));
    }
    let status = child
        .wait()
        .await
        .map_err(|_| internal("waiting for the document parser"))?;
    // Reaped: the process ID may be reused, so it must not be signalled any more.
    group.0 = None;
    if !status.success() {
        tracing::warn!(%status, "a document parser process died");
        return Err(ParseFailure::new(
            FailureKind::Crashed,
            "the document parser failed on this file (it crashed or exceeded its resource limits)",
        ));
    }
    serde_json::from_slice(&out).map_err(|_| internal("the document parser answered garbage"))
}
