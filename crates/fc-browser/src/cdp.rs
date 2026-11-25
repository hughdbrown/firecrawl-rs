//! A minimal Chrome DevTools Protocol client over one WebSocket (flattened sessions).
//!
//! Only what the engine needs: request/response correlation, per-call timeouts and an event
//! broadcast. See ADR 0005 for why this is hand-written instead of `chromiumoxide`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::{ErrorCode, FcError, FcResult};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// Largest DevTools message accepted (full-page screenshots and PDFs arrive base64-encoded).
const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;
/// Default time allowed for one protocol call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Time allowed to reach the DevTools endpoint.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// One protocol event.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A connected DevTools client. Cheap to clone.
#[derive(Debug, Clone)]
pub struct CdpClient {
    outbound: mpsc::UnboundedSender<String>,
    pending: Pending,
    events: broadcast::Sender<CdpEvent>,
    next_id: Arc<AtomicU64>,
}

fn browser_error(message: impl Into<String>) -> FcError {
    FcError::new(ErrorCode::BadGateway, message)
}

fn lock(
    pending: &Pending,
) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Result<Value, String>>>> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A browser's DevTools endpoint behind the gateway, whose forward wants `secret` at the start
/// of every path.
#[derive(Clone, Copy)]
pub(crate) struct DevTools<'a> {
    pub(crate) addr: std::net::SocketAddr,
    pub(crate) secret: &'a str,
}

/// Fetch `/json/version` and return the browser's WebSocket debugger URL, as a client of the
/// forward must use it.
///
/// # Errors
/// `BAD_GATEWAY` when the endpoint is unreachable or answers something unexpected.
pub(crate) async fn debugger_url(devtools: DevTools<'_>) -> FcResult<String> {
    let addr = devtools.addr;
    let url = tokio::time::timeout(CONNECT_TIMEOUT, debugger_url_inner(devtools))
        .await
        .map_err(|_| browser_error(format!("browser DevTools endpoint {addr} did not answer")))??;
    // Chromium builds it from the `Host` it was asked with.
    let path = url
        .strip_prefix(&format!("ws://{addr}/"))
        .ok_or_else(|| browser_error("browser DevTools answered for another address"))?;
    Ok(format!("ws://{addr}/{}/{path}", devtools.secret))
}

async fn debugger_url_inner(devtools: DevTools<'_>) -> FcResult<String> {
    let DevTools { addr, secret } = devtools;
    let io = |e: std::io::Error| browser_error(format!("browser DevTools endpoint {addr}: {e}"));
    let mut stream = TcpStream::connect(addr).await.map_err(io)?;
    let request =
        format!("GET /{secret}/json/version HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.map_err(io)?;
    // Chromium keeps the connection open, so read exactly the announced body.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let body = loop {
        let n = stream.read(&mut chunk).await.map_err(io)?;
        raw.extend_from_slice(chunk.get(..n).unwrap_or_default());
        let text = String::from_utf8_lossy(&raw);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok());
            if n == 0 || length.is_some_and(|len| body.len() >= len) {
                break body.to_string();
            }
        }
        if n == 0 || raw.len() > 1024 * 1024 {
            return Err(browser_error("browser DevTools endpoint sent no HTTP body"));
        }
    };
    let json: Value = serde_json::from_str(body.trim())
        .map_err(|e| browser_error(format!("browser DevTools /json/version: {e}")))?;
    json.get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| browser_error("browser DevTools /json/version has no webSocketDebuggerUrl"))
}

impl CdpClient {
    /// Connect to a `ws://` DevTools URL.
    ///
    /// # Errors
    /// `BAD_GATEWAY` when the handshake fails.
    pub async fn connect(ws_url: &str) -> FcResult<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (socket, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true),
        )
        .await
        .map_err(|_| browser_error("connecting to the browser timed out"))?
        .map_err(|e| browser_error(format!("connecting to the browser: {e}")))?;
        let (mut sink, mut stream) = socket.split();
        let (outbound, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(4096);

        tokio::spawn(async move {
            while let Some(text) = outbound_rx.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let reader_pending = pending.clone();
        let reader_events = events.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let waiter = lock(&reader_pending).remove(&id);
                    if let Some(waiter) = waiter {
                        let result = match value.get("error") {
                            Some(err) => Err(err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("protocol error")
                                .to_string()),
                            None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = waiter.send(result);
                    }
                } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                    let _ = reader_events.send(CdpEvent {
                        method: method.to_string(),
                        params: value.get("params").cloned().unwrap_or(Value::Null),
                        session_id: value
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            // Connection gone: fail every waiter instead of leaving it to time out.
            for (_, waiter) in lock(&reader_pending).drain() {
                let _ = waiter.send(Err("the browser connection closed".into()));
            }
        });

        Ok(Self {
            outbound,
            pending,
            events,
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Subscribe to protocol events (all sessions).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    /// Whether the connection is still open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.outbound.is_closed()
    }

    /// Call `method` on `session` (or the browser target) with the default timeout.
    ///
    /// # Errors
    /// `BAD_GATEWAY` for protocol errors and a closed connection, `GATEWAY_TIMEOUT` on timeout.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> FcResult<Value> {
        self.call_with_timeout(session, method, params, CALL_TIMEOUT)
            .await
    }

    /// [`CdpClient::call`] with an explicit timeout.
    ///
    /// # Errors
    /// As [`CdpClient::call`].
    pub async fn call_with_timeout(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> FcResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = Value::String(session.to_string());
        }
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        if self.outbound.send(message.to_string()).is_err() {
            lock(&self.pending).remove(&id);
            return Err(browser_error("the browser connection is closed"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(message))) => Err(browser_error(format!(
                "browser `{method}` failed: {message}"
            ))),
            Ok(Err(_)) => Err(browser_error("the browser connection closed")),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(FcError::new(
                    ErrorCode::GatewayTimeout,
                    format!("browser `{method}` did not answer within {timeout:?}"),
                ))
            }
        }
    }
}
