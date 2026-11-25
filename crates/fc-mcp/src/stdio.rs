//! The stdio transport: one JSON message per line.
//!
//! Output is written by one task and is only ever protocol lines. Nothing a client sends, however
//! malformed or large, stops the loop or reaches the output as anything but a JSON-RPC error.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::rpc;
use crate::server::{McpServer, Outbox, Session, Work};

/// How long calls may still run once the client has closed its end.
pub const DRAIN: Duration = Duration::from_secs(10);
/// How long cancelled calls get to clean up.
const CLEANUP: Duration = Duration::from_secs(5);
const OUTBOX: usize = 256;
/// Requests being answered before more input is read. Above the number of calls a session may have
/// open, so only a client that does not read its answers gets here.
const MAX_TASKS: usize = 256;

enum Line {
    Message(Vec<u8>),
    TooLong,
    End,
}

/// Read one line of at most `limit` bytes; a longer one is skipped, not buffered.
async fn read_line(input: &mut (impl AsyncBufRead + Unpin), limit: usize) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut too_long = false;
    loop {
        let buffer = input.fill_buf().await?;
        if buffer.is_empty() {
            return Ok(match (too_long, line.is_empty()) {
                (true, _) => Line::TooLong,
                (false, true) => Line::End,
                // A last line without a newline is still a message.
                (false, false) => Line::Message(line),
            });
        }
        let (chunk, done) = match buffer.iter().position(|b| *b == b'\n') {
            Some(at) => (&buffer[..at], true),
            None => (buffer, false),
        };
        if !too_long {
            if line.len() + chunk.len() > limit {
                too_long = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let used = chunk.len() + usize::from(done);
        input.consume(used);
        if done {
            return Ok(if too_long {
                Line::TooLong
            } else {
                Line::Message(line)
            });
        }
    }
}

/// Serve one client until its input ends, its output closes, or `shutdown` fires.
///
/// # Errors
/// An input that can't be read.
pub async fn serve<R, W>(
    server: Arc<McpServer>,
    mut input: R,
    mut output: W,
    shutdown: CancellationToken,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let limit = server.max_message_bytes();
    let session = Arc::new(Session::new(server));
    let (out, mut lines): (Outbox, _) = mpsc::channel::<Value>(OUTBOX);
    let closed = CancellationToken::new();
    let writer = tokio::spawn({
        let closed = closed.clone();
        async move {
            while let Some(message) = lines.recv().await {
                // serde_json escapes newlines, so a message is always one line.
                let mut line = message.to_string();
                line.push('\n');
                let sent = async {
                    output.write_all(line.as_bytes()).await?;
                    output.flush().await
                };
                if sent.await.is_err() {
                    closed.cancel();
                    break;
                }
            }
        }
    });
    let mut calls: JoinSet<()> = JoinSet::new();
    let ended = loop {
        let line = tokio::select! {
            () = shutdown.cancelled() => break Ok(false),
            () = closed.cancelled() => break Ok(false),
            line = read_line(&mut input, limit) => line,
        };
        let answered = async {
            match line {
                Ok(Line::Message(line)) => {
                    if !line.iter().all(u8::is_ascii_whitespace) {
                        accept(&session, &line, &out, &mut calls).await;
                    }
                }
                Ok(Line::TooLong) => {
                    let message =
                        format!("Invalid Request: a message may not exceed {limit} bytes");
                    let reply = rpc::error(&Value::Null, rpc::INVALID_REQUEST, message);
                    let _ = out.send(reply).await;
                }
                Ok(Line::End) => return Some(Ok(true)),
                Err(e) => return Some(Err(e)),
            }
            while calls.try_join_next().is_some() {}
            while calls.len() >= MAX_TASKS && calls.join_next().await.is_some() {}
            None
        };
        // A client that does not read its answers holds this up, and must not hold up the end.
        tokio::select! {
            () = shutdown.cancelled() => break Ok(false),
            () = closed.cancelled() => break Ok(false),
            end = answered => if let Some(end) = end { break end },
        }
    };
    // A client that closed its input may still be reading (`printf ... | ferrocrawl mcp`).
    if matches!(ended, Ok(true)) {
        tokio::select! {
            () = shutdown.cancelled() => {}
            () = closed.cancelled() => {}
            _ = tokio::time::timeout(DRAIN, join(&mut calls)) => {}
        }
    }
    session.cancel_all();
    let _ = tokio::time::timeout(CLEANUP, join(&mut calls)).await;
    calls.shutdown().await;
    drop(out);
    let _ = tokio::time::timeout(CLEANUP, writer).await;
    ended.map(|_| ())
}

async fn join(calls: &mut JoinSet<()>) {
    while calls.join_next().await.is_some() {}
}

async fn accept(session: &Arc<Session>, line: &[u8], out: &Outbox, calls: &mut JoinSet<()>) {
    match session.receive(line) {
        Work::Reply(replies) => {
            for reply in replies {
                let _ = out.send(reply).await;
            }
        }
        Work::Request(request) if request.method == "initialize" => {
            // Answered in order, so that what follows sees the negotiated version.
            if let Some(reply) = session.request(*request, None, out).await {
                let _ = out.send(reply).await;
            }
        }
        Work::Request(request) => {
            let (session, out) = (session.clone(), out.clone());
            calls.spawn(async move {
                if let Some(reply) = session.request(*request, None, &out).await {
                    let _ = out.send(reply).await;
                }
            });
        }
        Work::Batch { requests, replies } => {
            let (session, out) = (session.clone(), out.clone());
            calls.spawn(async move {
                let answers = requests
                    .into_iter()
                    .map(|request| session.request(request, None, &out));
                let mut replies = replies;
                replies.extend(
                    futures::future::join_all(answers)
                        .await
                        .into_iter()
                        .flatten(),
                );
                if !replies.is_empty() {
                    let _ = out.send(Value::Array(replies)).await;
                }
            });
        }
    }
}
