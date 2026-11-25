//! The host end of the frame protocol: runs snippets and serves the sandbox's two streams.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fc_core::sandbox::{CodeOutput, CodeRun, SandboxDialer, SandboxService};
use fc_core::{ErrorCode, FcError, FcResult};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use super::frames::{Frame, kind};

/// Streams one sandbox may have open.
const MAX_STREAMS: usize = 64;
/// How long a killed run may take to report its end before the sandbox itself is killed.
const KILL_GRACE: Duration = Duration::from_secs(3);
const CHUNK: usize = 32 * 1024;

#[derive(Debug, Default)]
struct Run {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    done: Option<oneshot::Sender<Exit>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Exit {
    exit_code: Option<i32>,
    result: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    runs: HashMap<u32, Run>,
    streams: HashMap<u32, mpsc::Sender<Vec<u8>>>,
}

/// One sandbox's connection.
#[derive(Debug)]
pub struct Multiplexer {
    outbound: mpsc::Sender<Frame>,
    state: Arc<Mutex<State>>,
    alive: Arc<AtomicBool>,
    next: AtomicU32,
    max_output: usize,
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep `text` within `max` bytes, saying so when it was cut.
fn bounded(mut bytes: Vec<u8>, max: usize) -> String {
    let cut = bytes.len() > max;
    bytes.truncate(max);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if cut && !text.ends_with("[output truncated]\n") {
        text.push_str("\n[output truncated]\n");
    }
    text
}

impl Multiplexer {
    /// Serve a sandbox over `reader`/`writer`, opening streams through `dialer`. Resolves once
    /// the sandbox reports that it is ready.
    ///
    /// # Errors
    /// When the sandbox goes away first.
    pub async fn start<R, W>(
        mut reader: R,
        mut writer: W,
        dialer: Arc<dyn SandboxDialer>,
        max_output: usize,
    ) -> FcResult<Self>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (outbound, mut queue) = mpsc::channel::<Frame>(64);
        tokio::spawn(async move {
            while let Some(frame) = queue.recv().await {
                if writer.write_all(&frame.encode()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });
        let ready = Frame::read(&mut reader).await;
        if !ready.is_some_and(|f| f.kind == kind::READY) {
            return Err(FcError::new(
                ErrorCode::SandboxUnavailable,
                "the code sandbox did not start",
            ));
        }
        let state = Arc::new(Mutex::new(State::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let mux = Self {
            outbound: outbound.clone(),
            state: state.clone(),
            alive: alive.clone(),
            next: AtomicU32::new(1),
            max_output,
        };
        tokio::spawn(async move {
            while let Some(frame) = Frame::read(&mut reader).await {
                handle(frame, &state, &outbound, &dialer, max_output).await;
            }
            alive.store(false, Ordering::SeqCst);
            // Runs learn that their sandbox is gone; streams close.
            let mut state = lock(&state);
            state.runs.clear();
            state.streams.clear();
        });
        Ok(mux)
    }

    /// Whether the sandbox is still connected.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Run one snippet. The second value is false when the sandbox ignored the kill and must be
    /// destroyed.
    ///
    /// # Errors
    /// `ACTION_OUTCOME_UNKNOWN` when the sandbox died meanwhile.
    pub async fn run(&self, run: &CodeRun) -> FcResult<(CodeOutput, bool)> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (done, mut exit) = oneshot::channel();
        lock(&self.state).runs.insert(
            id,
            Run {
                done: Some(done),
                ..Run::default()
            },
        );
        let request = json!({
            "language": run.language.as_str(),
            "code": run.code,
            "maxOutput": self.max_output,
        });
        let lost = || {
            FcError::new(
                ErrorCode::ActionOutcomeUnknown,
                "the code sandbox stopped while the code may have been running; it was not run \
                 again",
            )
        };
        self.outbound
            .send(Frame::new(kind::RUN, id, request.to_string()))
            .await
            .map_err(|_| lost())?;
        let (end, killed, obeyed) = match tokio::time::timeout(run.timeout, &mut exit).await {
            Ok(Ok(end)) => (end, false, true),
            Ok(Err(_)) => return Err(lost()),
            Err(_) => {
                let _ = self
                    .outbound
                    .send(Frame::new(kind::KILL, id, Vec::new()))
                    .await;
                let obeyed = matches!(tokio::time::timeout(KILL_GRACE, exit).await, Ok(Ok(_)));
                (Exit::default(), true, obeyed)
            }
        };
        let outputs = lock(&self.state).runs.remove(&id).unwrap_or_default();
        let error = if killed {
            Some(format!(
                "Execution timed out after {} seconds",
                run.timeout.as_secs()
            ))
        } else {
            end.error.map(|e| bounded(e.into_bytes(), self.max_output))
        };
        Ok((
            CodeOutput {
                stdout: bounded(outputs.stdout, self.max_output),
                stderr: bounded(outputs.stderr, self.max_output),
                result: end.result.map(|r| bounded(r.into_bytes(), self.max_output)),
                exit_code: end.exit_code,
                killed,
                error,
            },
            obeyed,
        ))
    }
}

async fn handle(
    frame: Frame,
    state: &Arc<Mutex<State>>,
    outbound: &mpsc::Sender<Frame>,
    dialer: &Arc<dyn SandboxDialer>,
    max_output: usize,
) {
    let Frame { kind, id, payload } = frame;
    match kind {
        kind::STDOUT | kind::STDERR => {
            if let Some(run) = lock(state).runs.get_mut(&id) {
                let buffer = if kind == kind::STDOUT {
                    &mut run.stdout
                } else {
                    &mut run.stderr
                };
                // One byte past the limit records that something was cut.
                let room = (max_output + 64).saturating_sub(buffer.len());
                buffer.extend_from_slice(payload.get(..room).unwrap_or(&payload));
            }
        }
        kind::EXIT => {
            let exit = serde_json::from_slice(&payload).unwrap_or_else(|_| Exit {
                error: Some("the sandbox reported nothing usable".into()),
                ..Exit::default()
            });
            let done = lock(state).runs.get_mut(&id).and_then(|r| r.done.take());
            if let Some(done) = done {
                let _ = done.send(exit);
            }
        }
        kind::OPEN => {
            let service = match payload.first() {
                Some(0) => Some(SandboxService::Cdp),
                Some(1) => Some(SandboxService::Egress),
                _ => None,
            };
            let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
            let accepted = match service {
                Some(service) => {
                    let mut state = lock(state);
                    let room = state.streams.len() < MAX_STREAMS;
                    room.then(|| {
                        state.streams.insert(id, tx);
                        service
                    })
                }
                None => None,
            };
            match accepted {
                Some(service) => {
                    let (state, outbound, dialer) =
                        (state.clone(), outbound.clone(), dialer.clone());
                    tokio::spawn(async move {
                        serve(service, id, rx, &outbound, &dialer).await;
                        lock(&state).streams.remove(&id);
                        let _ = outbound.send(Frame::new(kind::RESET, id, Vec::new())).await;
                    });
                }
                None => {
                    let _ = outbound.send(Frame::new(kind::RESET, id, Vec::new())).await;
                }
            }
        }
        kind::DATA => {
            let stream = lock(state).streams.get(&id).cloned();
            if let Some(stream) = stream {
                let _ = stream.send(payload).await;
            }
        }
        // Closing the channel half-closes (END) or drops (RESET) the service stream.
        kind::END | kind::RESET => {
            lock(state).streams.remove(&id);
        }
        _ => {}
    }
}

/// Splice one sandbox stream with the service it asked for.
async fn serve(
    service: SandboxService,
    id: u32,
    mut from_box: mpsc::Receiver<Vec<u8>>,
    outbound: &mpsc::Sender<Frame>,
    dialer: &Arc<dyn SandboxDialer>,
) {
    let stream = match dialer.dial(service).await {
        Ok(stream) => stream,
        Err(e) => {
            tracing::debug!(error = %e, ?service, "a sandbox stream was refused");
            return;
        }
    };
    let (mut read, mut write) = tokio::io::split(stream);
    let upstream = async {
        while let Some(bytes) = from_box.recv().await {
            if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() {
                return;
            }
        }
        let _ = write.shutdown().await;
    };
    let downstream = async {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            match read.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let bytes = buffer.get(..n).unwrap_or_default().to_vec();
                    if outbound
                        .send(Frame::new(kind::DATA, id, bytes))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
        let _ = outbound.send(Frame::new(kind::END, id, Vec::new())).await;
    };
    // The service's answer ends the stream; the box half-closing first is normal.
    tokio::select! {
        () = downstream => {}
        () = async { upstream.await; std::future::pending::<()>().await } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::sandbox::{CodeLanguage, SandboxStream};
    use tokio::io::DuplexStream;

    #[derive(Debug, Default)]
    struct Echo {
        dialed: Mutex<Vec<SandboxService>>,
    }

    #[async_trait::async_trait]
    impl SandboxDialer for Echo {
        async fn dial(&self, service: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
            self.dialed.lock().unwrap().push(service);
            if service == SandboxService::Egress {
                return Err(FcError::internal("no egress in this test"));
            }
            let (ours, theirs) = tokio::io::duplex(1024);
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(ours);
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
            Ok(Box::new(theirs))
        }
    }

    /// The box end of a connection, scripted by the test.
    struct FakeBox(DuplexStream);

    impl FakeBox {
        async fn send(&mut self, kind: u8, id: u32, payload: &[u8]) {
            self.0
                .write_all(&Frame::new(kind, id, payload).encode())
                .await
                .unwrap();
        }
        async fn next(&mut self) -> Frame {
            Frame::read(&mut self.0).await.unwrap()
        }
    }

    async fn connect(max_output: usize) -> (Multiplexer, FakeBox, Arc<Echo>) {
        let (host, boxed) = tokio::io::duplex(256 * 1024);
        let (read, write) = tokio::io::split(host);
        let echo = Arc::new(Echo::default());
        let mut fake = FakeBox(boxed);
        fake.send(kind::READY, 0, b"").await;
        let mux = Multiplexer::start(read, write, echo.clone(), max_output)
            .await
            .unwrap();
        (mux, fake, echo)
    }

    fn snippet(timeout: Duration) -> CodeRun {
        CodeRun {
            language: CodeLanguage::Python,
            code: "print(1)".into(),
            timeout,
        }
    }

    #[tokio::test]
    async fn a_run_reports_its_output_and_result() {
        let (mux, mut fake, _) = connect(100).await;
        let serving = tokio::spawn(async move {
            let run = fake.next().await;
            assert_eq!(run.kind, kind::RUN);
            let body: serde_json::Value = serde_json::from_slice(&run.payload).unwrap();
            assert_eq!(body["language"], "python");
            assert_eq!(body["code"], "print(1)");
            fake.send(kind::STDOUT, run.id, b"out").await;
            fake.send(kind::STDERR, run.id, &[b'e'; 5000]).await;
            // Output and an exit for a run that does not exist are ignored.
            fake.send(kind::STDOUT, 999, b"noise").await;
            fake.send(kind::EXIT, 999, b"{}").await;
            fake.send(
                kind::EXIT,
                run.id,
                br#"{"exitCode":3,"signal":null,"result":"42","error":"Boom"}"#,
            )
            .await;
            fake
        });
        let (out, obeyed) = mux.run(&snippet(Duration::from_secs(5))).await.unwrap();
        assert!(obeyed);
        assert_eq!(out.stdout, "out");
        assert!(out.stderr.starts_with(&"e".repeat(100)));
        assert!(out.stderr.ends_with("[output truncated]\n"));
        assert!(out.stderr.len() < 200, "bounded whatever the box sends");
        assert_eq!(out.result.as_deref(), Some("42"));
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.error.as_deref(), Some("Boom"));
        assert!(!out.killed);
        drop(serving.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timeout_kills_the_run_and_notices_a_box_that_ignores_it() {
        for obeys in [true, false] {
            let (mux, mut fake, _) = connect(100).await;
            let serving = tokio::spawn(async move {
                let run = fake.next().await;
                fake.send(kind::STDOUT, run.id, b"partial").await;
                let kill = fake.next().await;
                assert_eq!((kill.kind, kill.id), (kind::KILL, run.id));
                if obeys {
                    fake.send(kind::EXIT, run.id, br#"{"exitCode":null}"#).await;
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            let (out, obeyed) = mux.run(&snippet(Duration::from_secs(2))).await.unwrap();
            assert_eq!(obeyed, obeys);
            assert!(out.killed);
            assert_eq!(out.exit_code, None);
            assert_eq!(out.stdout, "partial");
            assert!(out.error.unwrap().contains("2 seconds"));
            serving.abort();
        }
    }

    #[tokio::test]
    async fn a_sandbox_that_dies_leaves_an_unknown_outcome() {
        let (mux, mut fake, _) = connect(100).await;
        tokio::spawn(async move {
            fake.next().await;
            drop(fake);
        });
        let err = mux.run(&snippet(Duration::from_secs(5))).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ActionOutcomeUnknown);
        assert!(!mux.is_alive());
    }

    #[tokio::test]
    async fn a_sandbox_that_never_gets_ready_is_an_error() {
        let (host, boxed) = tokio::io::duplex(1024);
        drop(boxed);
        let (read, write) = tokio::io::split(host);
        let err = Multiplexer::start(read, write, Arc::new(Echo::default()), 10)
            .await
            .unwrap_err();
        assert_eq!(err.code.as_str(), "SANDBOX_UNAVAILABLE");
    }

    #[tokio::test]
    async fn streams_reach_only_the_dialed_services() {
        let (_mux, mut fake, echo) = connect(100).await;
        fake.send(kind::OPEN, 1, &[0]).await;
        fake.send(kind::DATA, 1, b"ping").await;
        let back = fake.next().await;
        assert_eq!(back, Frame::new(kind::DATA, 1, b"ping".to_vec()));
        // Half-close travels through: the service finishes and ends the stream.
        fake.send(kind::END, 1, b"").await;
        assert_eq!(fake.next().await, Frame::new(kind::END, 1, Vec::new()));
        assert_eq!(fake.next().await.kind, kind::RESET);
        // A refused dial, an unknown service and a missing one are all reset.
        for payload in [&[1u8][..], &[9], &[]] {
            fake.send(kind::OPEN, 2, payload).await;
            assert_eq!(fake.next().await, Frame::new(kind::RESET, 2, Vec::new()));
        }
        assert_eq!(
            *echo.dialed.lock().unwrap(),
            [SandboxService::Cdp, SandboxService::Egress]
        );
    }

    #[tokio::test]
    async fn streams_are_bounded() {
        let (_mux, mut fake, _) = connect(100).await;
        for id in 0..u32::try_from(MAX_STREAMS).unwrap() {
            fake.send(kind::OPEN, id, &[0]).await;
        }
        fake.send(kind::OPEN, 1000, &[0]).await;
        assert_eq!(fake.next().await, Frame::new(kind::RESET, 1000, Vec::new()));
    }
}
