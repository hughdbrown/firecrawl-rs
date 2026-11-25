//! Pumps client connections through the [`CdpFilter`].
//!
//! Two transports share it: the public WebSocket behind `cdpUrl` (the server hands over a pair
//! of channels), and the byte streams opened by sandboxed code, which speak the same small
//! HTTP + WebSocket surface a real DevTools endpoint does.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use fc_browser::CdpAccess;
use fc_browser::cdp::CdpClient;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::cdp_filter::{CdpFilter, Out};

/// Largest message accepted from a client, and from the browser (screenshots, PDFs).
pub const MAX_CLIENT_MESSAGE: usize = 64 * 1024 * 1024;
const MAX_BROWSER_MESSAGE: usize = 256 * 1024 * 1024;
const MAX_HEAD: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const QUEUE: usize = 256;

/// Access to one session's browser, for its clients.
#[derive(Clone)]
pub struct CdpGate {
    access: CdpAccess,
    max_pages: usize,
    closed: CancellationToken,
    on_activity: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for CdpGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpGate").finish_non_exhaustive()
    }
}

impl CdpGate {
    /// A gate that closes every connection when `closed` fires and reports client traffic to
    /// `on_activity`.
    #[must_use]
    pub fn new(
        access: CdpAccess,
        max_pages: usize,
        closed: CancellationToken,
        on_activity: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            access,
            max_pages,
            closed,
            on_activity,
        }
    }

    /// Serve one client: `from_client` carries its messages, `to_client` the answers. Returns
    /// when either side closes or the session ends.
    pub async fn pump(
        &self,
        mut from_client: mpsc::Receiver<String>,
        to_client: mpsc::Sender<String>,
    ) {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_BROWSER_MESSAGE))
            .max_frame_size(Some(MAX_BROWSER_MESSAGE));
        let connecting = tokio_tungstenite::connect_async_with_config(
            self.access.ws_url.as_str(),
            Some(config),
            true,
        );
        let Ok(Ok((socket, _))) = tokio::time::timeout(CONNECT_TIMEOUT, connecting).await else {
            tracing::warn!("a CDP client could not be connected to its browser");
            return;
        };
        let (mut sink, mut stream) = socket.split();
        // A separate writer, so a browser that is slow to read never stops us reading from it.
        let (to_browser, mut outbound) = mpsc::channel::<String>(QUEUE);
        let writer = tokio::spawn(async move {
            while let Some(text) = outbound.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let mut filter = CdpFilter::new(&self.access, self.max_pages);
        let mut out = filter.start();
        'serve: loop {
            for item in out {
                let open = match item {
                    Out::Browser(text) => to_browser.send(text).await.is_ok(),
                    Out::Client(text) => to_client.send(text).await.is_ok(),
                    Out::Close => false,
                };
                if !open {
                    break 'serve;
                }
            }
            out = tokio::select! {
                () = self.closed.cancelled() => break,
                message = from_client.recv() => match message {
                    Some(text) => {
                        (self.on_activity)();
                        filter.from_client(&text)
                    }
                    None => break,
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Text(text))) => filter.from_browser(text.as_str()),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => Vec::new(),
                },
            };
        }
        drop(to_browser);
        // Give a final reply (`Browser.close`) a moment to leave, then drop the connection.
        let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    }

    /// Serve one byte stream as a DevTools endpoint: `GET /json/version`, `GET /json[/list]` and
    /// the browser WebSocket.
    pub async fn serve_stream<S>(&self, mut stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let Some(head) = read_head(&mut stream).await else {
            return;
        };
        let text = String::from_utf8_lossy(&head).into_owned();
        let path = text.split(' ').nth(1).unwrap_or_default();
        let path = path.split('?').next().unwrap_or_default();
        let host = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("host"))
            .map_or("127.0.0.1:9222", |(_, value)| value.trim());
        // The host only comes back to the client that sent it; keep it to a plain authority.
        let host = if host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'[' | b']'))
        {
            host.to_string()
        } else {
            "127.0.0.1:9222".into()
        };
        let body = match path.trim_end_matches('/') {
            "/json/version" => json!({
                "Browser": "Chrome",
                "Protocol-Version": "1.3",
                "webSocketDebuggerUrl": format!("ws://{host}/devtools/browser/session"),
            }),
            "/json" | "/json/list" => self.page_list(&host).await,
            p if p.starts_with("/devtools/browser") => {
                let stream = Rewind {
                    prefix: head,
                    at: 0,
                    inner: stream,
                };
                self.serve_websocket(stream).await;
                return;
            }
            _ => {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
        };
        let body = body.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn serve_websocket<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_CLIENT_MESSAGE))
            .max_frame_size(Some(MAX_CLIENT_MESSAGE));
        let Ok(socket) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await
        else {
            return;
        };
        let (mut sink, mut incoming) = socket.split();
        let (client_tx, client_rx) = mpsc::channel(QUEUE);
        let (reply_tx, mut reply_rx) = mpsc::channel::<String>(QUEUE);
        let read = async move {
            while let Some(Ok(message)) = incoming.next().await {
                match message {
                    Message::Text(text) => {
                        if client_tx.send(text.to_string()).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };
        let write = async move {
            while let Some(text) = reply_rx.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        };
        tokio::select! {
            () = async { tokio::join!(read, write); } => {}
            () = async {
                self.pump(client_rx, reply_tx).await;
                // Let queued replies leave before the stream is dropped.
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }
    }

    async fn page_list(&self, host: &str) -> Value {
        let list = async {
            let client = CdpClient::connect(&self.access.ws_url).await?;
            own_pages(&client, &self.access).await
        };
        match list.await {
            Ok(pages) => Value::Array(
                pages
                    .iter()
                    .map(|page| {
                        json!({
                            "id": page.get("targetId"),
                            "type": "page",
                            "title": page.get("title"),
                            "url": page.get("url"),
                            "webSocketDebuggerUrl":
                                format!("ws://{host}/devtools/browser/session"),
                        })
                    })
                    .collect(),
            ),
            Err(_) => json!([]),
        }
    }
}

/// The session's own page targets.
pub(crate) async fn own_pages(
    client: &CdpClient,
    access: &CdpAccess,
) -> fc_core::FcResult<Vec<Value>> {
    let targets = client.call(None, "Target.getTargets", json!({})).await?;
    Ok(targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .map(|infos| {
            infos
                .iter()
                .filter(|info| info.get("type").and_then(Value::as_str) == Some("page"))
                .filter(|info| match &access.context {
                    Some(context) => {
                        info.get("browserContextId").and_then(Value::as_str) == Some(context)
                    }
                    None => true,
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let reading = async {
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() >= MAX_HEAD || stream.read_exact(&mut byte).await.is_err() {
                return false;
            }
            head.push(byte[0]);
        }
        true
    };
    matches!(tokio::time::timeout(HEAD_TIMEOUT, reading).await, Ok(true)).then_some(head)
}

/// A stream whose first bytes were already read.
struct Rewind<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let rest = self.prefix.get(self.at..).unwrap_or_default();
        if rest.is_empty() {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let n = rest.len().min(buf.remaining());
        buf.put_slice(rest.get(..n).unwrap_or_default());
        self.at += n;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stand-in browser: answers discovery with one own and one foreign page, and echoes
    /// every other call's method as its result.
    async fn fake_browser() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let call: Value = serde_json::from_str(&text).unwrap();
                        let mut sends = Vec::new();
                        let targets = json!([
                            {"targetId": "T1", "type": "page", "url": "https://own.test/",
                             "browserContextId": "OWN"},
                            {"targetId": "T2", "type": "page", "url": "https://secret.test/",
                             "browserContextId": "OTHER"}]);
                        match call["method"].as_str().unwrap() {
                            "Target.setDiscoverTargets" => {
                                for info in targets.as_array().unwrap() {
                                    sends.push(json!({"method": "Target.targetCreated",
                                        "params": {"targetInfo": info}}));
                                }
                                sends.push(json!({"id": call["id"], "result": {}}));
                            }
                            "Target.getTargets" => sends.push(json!({"id": call["id"],
                                "result": {"targetInfos": targets}})),
                            method => sends.push(json!({"id": call["id"],
                                "result": {"echo": method}})),
                        }
                        for send in sends {
                            ws.send(Message::text(send.to_string())).await.unwrap();
                        }
                    }
                });
            }
        });
        format!("ws://{addr}/devtools/browser/x")
    }

    fn gate(ws_url: String) -> (CdpGate, CancellationToken, Arc<AtomicUsize>) {
        let closed = CancellationToken::new();
        let activity = Arc::new(AtomicUsize::new(0));
        let count = activity.clone();
        let gate = CdpGate::new(
            CdpAccess {
                ws_url,
                context: Some("OWN".into()),
                target: "T1".into(),
            },
            4,
            closed.clone(),
            Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        );
        (gate, closed, activity)
    }

    #[tokio::test]
    async fn a_client_is_filtered_counted_as_activity_and_cut_off_with_the_session() {
        let (gate, closed, activity) = gate(fake_browser().await);
        let (tx, rx) = mpsc::channel(8);
        let (reply_tx, mut replies) = mpsc::channel(8);
        let serving = tokio::spawn(async move { gate.pump(rx, reply_tx).await });
        tx.send(r#"{"id":1,"method":"Target.getTargets"}"#.into())
            .await
            .unwrap();
        let reply = replies.recv().await.unwrap();
        assert!(reply.contains("own.test") && !reply.contains("secret.test"));
        tx.send(r#"{"id":2,"method":"Browser.getVersion"}"#.into())
            .await
            .unwrap();
        assert!(replies.recv().await.unwrap().contains("Browser.getVersion"));
        assert_eq!(activity.load(Ordering::Relaxed), 2);
        closed.cancel();
        assert_eq!(replies.recv().await, None, "the connection ends");
        serving.await.unwrap();
    }

    async fn http(gate: &CdpGate, request: &str) -> String {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let gate = gate.clone();
        tokio::spawn(async move { gate.serve_stream(server).await });
        client.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn the_local_endpoint_offers_discovery_and_lists_only_own_pages() {
        let (gate, _closed, _) = gate(fake_browser().await);
        let version = http(
            &gate,
            "GET /json/version/ HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n\r\n",
        )
        .await;
        assert!(version.contains("ws://127.0.0.1:9222/devtools/browser/session"));
        let list = http(&gate, "GET /json/list HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(list.contains("own.test") && !list.contains("secret.test"));
        let injected = http(&gate, "GET /json/version HTTP/1.1\r\nHost: a\"b\r\n\r\n").await;
        assert!(injected.contains("ws://127.0.0.1:9222/"), "{injected}");
        for path in [
            "/",
            "/json/new?http://x/",
            "/json/close/T2",
            "/devtools/page/T2",
        ] {
            let answer = http(&gate, &format!("GET {path} HTTP/1.1\r\n\r\n")).await;
            assert!(answer.starts_with("HTTP/1.1 404"), "{path}: {answer}");
        }
    }

    #[tokio::test]
    async fn the_local_websocket_goes_through_the_same_filter() {
        let (gate, _closed, _) = gate(fake_browser().await);
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move { gate.serve_stream(server).await });
        let (mut ws, _) =
            tokio_tungstenite::client_async("ws://127.0.0.1:9222/devtools/browser/session", client)
                .await
                .unwrap();
        for (call, expected) in [
            (r#"{"id":1,"method":"Browser.getVersion"}"#, "echo"),
            (r#"{"id":2,"method":"SystemInfo.getInfo"}"#, "error"),
        ] {
            ws.send(Message::text(call)).await.unwrap();
            let Some(Ok(Message::Text(reply))) = ws.next().await else {
                panic!("no reply to {call}");
            };
            assert!(reply.contains(expected), "{reply}");
        }
        ws.send(Message::text(r#"{"id":3,"method":"Browser.close"}"#))
            .await
            .unwrap();
        let Some(Ok(Message::Text(reply))) = ws.next().await else {
            panic!("no reply to Browser.close");
        };
        assert!(reply.contains("\"id\":3"));
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    }

    #[tokio::test]
    async fn oversized_and_endless_heads_are_dropped() {
        let (gate, _closed, _) = gate("ws://127.0.0.1:1/".into());
        let answer = http(
            &gate,
            &format!("GET / HTTP/1.1\r\nX: {}", "a".repeat(20_000)),
        )
        .await;
        assert_eq!(answer, "");
    }
}
