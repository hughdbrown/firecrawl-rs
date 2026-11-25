//! A scripted API and a stdio client.
#![allow(dead_code, reason = "each test binary uses a part of it")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers fail the test on setup errors"
)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_mcp::api::{ApiBackend, ApiFailure, ApiRequest, ApiResponse};
use fc_mcp::{McpServer, McpSettings};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct Seen {
    pub call: String,
    pub body: Value,
    pub bearer: Option<String>,
    pub headers: Vec<(&'static str, String)>,
}

/// Answers `METHOD /path` with scripted responses; the last one repeats. Unscripted calls answer
/// 501, as ferrocrawl does for endpoints it does not serve.
#[derive(Debug, Default)]
pub struct Fake {
    pub answers: Mutex<HashMap<String, VecDeque<ApiResponse>>>,
    pub seen: Mutex<Vec<Seen>>,
    /// Calls that never answer.
    pub hang: Mutex<Vec<String>>,
    /// Calls that answer once they are let go.
    pub held: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
}

impl Fake {
    pub fn on(&self, call: &str, status: u16, body: Value) {
        self.answers
            .lock()
            .unwrap()
            .entry(call.into())
            .or_default()
            .push_back(ApiResponse::json(status, &body));
    }

    pub fn push(&self, call: &str, response: ApiResponse) {
        self.answers
            .lock()
            .unwrap()
            .entry(call.into())
            .or_default()
            .push_back(response);
    }

    pub fn hang(&self, call: &str) {
        self.hang.lock().unwrap().push(call.into());
    }

    /// Make `call` wait, after it was received, until the returned handle is notified.
    pub fn hold(&self, call: &str) -> Arc<tokio::sync::Notify> {
        let go = Arc::new(tokio::sync::Notify::new());
        self.held.lock().unwrap().insert(call.into(), go.clone());
        go
    }

    /// Wait until `call` was received.
    pub async fn received(&self, call: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.calls().iter().any(|c| c == call) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {call} in {:?}", self.calls()));
    }

    pub fn calls(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.call.clone())
            .collect()
    }

    /// The last request to `call`.
    pub fn last(&self, call: &str) -> Seen {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .rev()
            .find(|s| s.call == call)
            .unwrap_or_else(|| panic!("no {call} in {seen:?}"))
            .clone()
    }
}

#[async_trait::async_trait]
impl ApiBackend for Fake {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiFailure> {
        let call = format!("{} {}", request.method, request.path);
        self.seen.lock().unwrap().push(Seen {
            call: call.clone(),
            body: serde_json::from_slice(&request.body).unwrap_or(Value::Null),
            bearer: request.bearer.clone(),
            headers: request.headers.clone(),
        });
        if self.hang.lock().unwrap().contains(&call) {
            std::future::pending::<()>().await;
        }
        let held = self.held.lock().unwrap().get(&call).cloned();
        if let Some(go) = held {
            go.notified().await;
        }
        let mut answers = self.answers.lock().unwrap();
        let path_only = call.split('?').next().unwrap_or_default().to_string();
        let key = if answers.contains_key(&call) {
            call
        } else {
            path_only
        };
        Ok(match answers.get_mut(&key) {
            Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
            Some(queue) => queue.front().unwrap().clone(),
            None => ApiResponse::json(
                501,
                &json!({"success": false, "code": "FEATURE_NOT_IMPLEMENTED",
                        "error": "`endpoint` is not implemented in this ferrocrawl build"}),
            ),
        })
    }
}

pub fn settings() -> McpSettings {
    let mut settings = McpSettings::default();
    settings.tools.poll = Duration::from_millis(5);
    settings
}

/// A client on the other end of a stdio server.
pub struct Client {
    input: Option<WriteHalf<DuplexStream>>,
    output: BufReader<ReadHalf<DuplexStream>>,
    pub shutdown: CancellationToken,
    pub server: tokio::task::JoinHandle<std::io::Result<()>>,
    _keep: WriteHalf<DuplexStream>,
}

impl Client {
    pub fn start(fake: &Arc<Fake>, settings: McpSettings) -> Self {
        let server = McpServer::new(fake.clone(), settings);
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (server_out, our_out) = tokio::io::duplex(1 << 20);
        let (_unused, input) = tokio::io::split(ours);
        let (output, keep) = tokio::io::split(our_out);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(fc_mcp::stdio::serve(
            server,
            BufReader::new(theirs),
            server_out,
            shutdown.clone(),
        ));
        Self {
            input: Some(input),
            output: BufReader::new(output),
            shutdown,
            server: task,
            _keep: keep,
        }
    }

    pub async fn raw(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().unwrap();
        input.write_all(bytes).await.unwrap();
        input.flush().await.unwrap();
    }

    pub async fn send(&mut self, message: Value) {
        self.raw(format!("{message}\n").as_bytes()).await;
    }

    /// The next protocol line.
    pub async fn next(&mut self) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), self.output.read_line(&mut line))
            .await
            .expect("a message within 10 s")
            .unwrap();
        assert!(line.ends_with('\n'), "not a whole line: {line:?}");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line:?}"))
    }

    /// Nothing arrives for a moment.
    pub async fn silent(&mut self) {
        let mut line = String::new();
        let got =
            tokio::time::timeout(Duration::from_millis(150), self.output.read_line(&mut line))
                .await;
        assert!(got.is_err(), "unexpected output: {line:?}");
    }

    pub async fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let reply = self.next().await;
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    pub async fn initialize(&mut self, version: &str) -> Value {
        let reply = self
            .request(
                0,
                "initialize",
                json!({"protocolVersion": version, "capabilities": {},
                       "clientInfo": {"name": "test", "version": "1"}}),
            )
            .await;
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        reply["result"].clone()
    }

    /// Call a tool and return its result.
    pub async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self
            .request(
                77,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        reply["result"].clone()
    }

    /// Close the client's end and wait for the server to stop.
    pub async fn close(&mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = input.shutdown().await;
        }
        tokio::time::timeout(Duration::from_secs(20), &mut self.server)
            .await
            .expect("the server stops")
            .unwrap()
            .unwrap();
    }
}
