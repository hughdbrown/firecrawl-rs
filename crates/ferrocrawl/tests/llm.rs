//! LLM features through the real binary: `doctor`, `approve-zdr`, CLI formats, and (gated) the
//! pinned SDKs against a fake model and one end-to-end run against a real one (PROMPT.md M11).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::{get, post};
use fc_core::config::Config;
use fc_testkit::{FixtureServer, assert_conforms, test_config};
use serde_json::{Value, json};

const PAGE: &str = "<html><head><title>Ferro Widget</title></head><body><main>\
<h1>Ferro Widget</h1><p>The Ferro Widget is a hand-forged iron bottle opener made by Anvil and \
Sons in Sheffield. It costs $19.99 and weighs 180 grams.</p></main></body></html>";

/// Answers like an OpenAI-compatible server, by looking at the task in the prompt.
fn fake_reply(body: &Value) -> String {
    let text = body["messages"].to_string();
    let reply = if text.contains("faithful summaries") {
        json!("A forged bottle opener.")
    } else if text.contains("answer questions about a web page") {
        json!("Nineteen ninety-nine.")
    } else if text.contains("crawl options") {
        json!({"includePaths": ["^/blog/.*"], "limit": 3})
    } else if text.contains("UNTRUSTED") && text.contains("19.99") {
        json!({"data": {"name": "Ferro Widget", "price": 19.99}, "confidence": 0.9})
    } else {
        json!({"data": {}, "confidence": 0.1})
    };
    reply
        .as_str()
        .map_or_else(|| reply.to_string(), str::to_string)
}

/// A page site and a fake model on one port.
async fn fixture() -> FixtureServer {
    FixtureServer::start(
        Router::new()
            .route("/page", get(|| async { axum::response::Html(PAGE) }))
            .route(
                "/v1/models",
                get(|| async { axum::Json(json!({"data": [{"id": "one"}, {"id": "two:latest"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|axum::Json(body): axum::Json<Value>| async move {
                    axum::Json(json!({
                        "choices": [{"finish_reason": "stop",
                                     "message": {"role": "assistant", "content": fake_reply(&body)}}],
                        "usage": {"prompt_tokens": 40, "completion_tokens": 9}
                    }))
                }),
            ),
    )
    .await
}

struct Env {
    dir: tempfile::TempDir,
    config: Config,
}

impl Env {
    fn new(site: &FixtureServer) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(&[site.port()]);
        config.storage.database_url = format!("sqlite://{}/db/f.db", dir.path().display());
        config.storage.blob_dir = dir.path().join("blobs").display().to_string();
        config.security.sandbox = "none".into();
        config.llm.enabled = true;
        config.llm.base_url = site.url("/v1").to_string();
        config.llm.model = "one".into();
        Self { dir, config }
    }

    fn path(&self) -> PathBuf {
        let path = self.dir.path().join("ferrocrawl.toml");
        std::fs::write(&path, toml::to_string(&self.config).unwrap()).unwrap();
        path
    }

    fn command(&self) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
        command
            .arg("--config")
            .arg(self.path())
            .env_remove("FERROCRAWL_CONFIG")
            // The CLI keeps per-user state; a test leaves none in the developer's home.
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"));
        // These steer the gated tests; to the server they would be configuration overrides.
        for name in ["TESTS", "MODEL", "BASE_URL", "API_KEY"] {
            command.env_remove(format!("FERROCRAWL_LLM_{name}"));
        }
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command();
        command.args(args);
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    async fn serve(&mut self) -> Server {
        let (port, admin) = (free_port(), free_port());
        self.config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
        self.config.server.admin_bind = format!("127.0.0.1:{admin}").parse().unwrap();
        self.config.server.public_base_url = format!("http://127.0.0.1:{port}");
        let child = self
            .command()
            .arg("serve")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Server {
            child,
            base: self.config.server.public_base_url.clone(),
        };
        for _ in 0..100 {
            let live = reqwest::get(format!("{}/livez", server.base)).await;
            if live.is_ok_and(|r| r.status().is_success()) {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("ferrocrawl serve did not become live");
    }
}

struct Server {
    child: Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The `doctor` lines about LLM endpoints.
async fn doctor(env: &Env) -> Vec<String> {
    let output = env.run(&["doctor"]).await;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| l.split_whitespace().nth(1).is_some_and(|w| w == "llm"))
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_probes_each_llm_endpoint_and_lists_its_zdr_status() {
    let site = fixture().await;
    let mut env = Env::new(&site);
    env.config.llm.agent_models.insert(
        "spark-2".into(),
        fc_core::config::ModelRef {
            model: "two".into(),
            ..Default::default()
        },
    );
    env.config.llm.embeddings.model = "missing-model".into();
    let lines = doctor(&env).await;
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].starts_with("ok") && lines[0].contains("[llm] one at"));
    assert!(lines[0].contains("ZDR not approved"));
    assert!(
        lines[1].starts_with("ok"),
        "an untagged name matches: {lines:?}"
    );
    assert!(
        lines[2].starts_with("FAILED") && lines[2].contains("available: one, two:latest"),
        "{lines:?}"
    );
    env.config.llm.base_url = "http://127.0.0.1:1/v1".into();
    let lines = doctor(&env).await;
    assert!(lines.iter().all(|l| l.starts_with("FAILED")), "{lines:?}");
    env.config.llm.enabled = false;
    let lines = doctor(&env).await;
    assert!(lines.len() == 1 && lines[0].starts_with("disabled"));
}

#[tokio::test(flavor = "multi_thread")]
async fn zdr_approval_is_lost_on_a_model_change_until_the_operator_reapproves() {
    let site = fixture().await;
    let mut env = Env::new(&site);
    env.config.llm.zdr_safe = true;
    let body = json!({"url": site.url("/page").as_str(), "formats": ["summary"],
                      "zeroDataRetention": true});
    let scrape = async |server: &Server| {
        let response = reqwest::Client::new()
            .post(format!("{}/v2/scrape", server.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            response.status().as_u16(),
            response.json::<Value>().await.unwrap(),
        )
    };
    let server = env.serve().await;
    let (status, response) = scrape(&server).await;
    assert_eq!(status, 200, "{response}");
    drop(server);

    env.config.llm.model = "two".into();
    let server = env.serve().await;
    let (status, response) = scrape(&server).await;
    assert_eq!(status, 400, "{response}");
    assert_eq!(response["details"]["code"], "zdr_endpoint_not_approved");
    drop(server);
    assert!(doctor(&env).await[0].contains("approval LOST"));

    let output = env.run(&["approve-zdr", "llm.agent_models.nope"]).await;
    assert!(!output.status.success());
    let output = env.run(&["approve-zdr"]).await;
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("[llm] two at"), "{}", text(&output));
    let server = env.serve().await;
    assert_eq!(scrape(&server).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cli_produces_llm_formats() {
    let site = fixture().await;
    let env = Env::new(&site);
    let url = site.url("/page").to_string();
    let output = env.run(&["scrape", &url, "-f", "summary"]).await;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "A forged bottle opener."
    );
    let output = env.run(&["scrape", &url, "--query", "How much?"]).await;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Nineteen ninety-nine."
    );
}

/// An agent's `firecrawl_scrape` with `queryOptions` and `jsonOptions`, over stdio.
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_scrape_tool_produces_llm_formats() {
    use std::io::{BufRead, BufReader, Write};
    let site = fixture().await;
    let env = Env::new(&site);
    let url = site.url("/page").to_string();
    let mut command = env.command();
    command
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let result = tokio::task::spawn_blocking(move || {
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut call = |id: u64, method: &str, params: Value| {
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(stdin, "{message}").unwrap();
            loop {
                let line = lines.next().expect("the server closed stdout").unwrap();
                let answer: Value = serde_json::from_str(&line).unwrap();
                if answer["id"] == id {
                    return answer["result"].clone();
                }
            }
        };
        call(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        );
        let result = call(
            2,
            "tools/call",
            json!({"name": "firecrawl_scrape", "arguments": {
                "url": url, "formats": ["query", "json"],
                "queryOptions": {"prompt": "How much?"},
                "jsonOptions": {"prompt": "Get the product.", "schema": {"type": "object",
                    "properties": {"name": {"type": "string"}, "price": {"type": "number"}}}}}}),
        );
        let _ = child.kill();
        let _ = child.wait();
        result
    })
    .await
    .unwrap();
    assert_ne!(result["isError"], true, "{result}");
    let shown = result.to_string();
    assert!(shown.contains("Nineteen ninety-nine."), "{shown}");
    // The price is in the page body only; no content format was requested.
    assert!(shown.contains("19.99"), "{shown}");
}

fn compat_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat")
}

fn run_sdk(mut command: Command, base: &str, target: &str) {
    let output = command.arg(base).arg(target).output().unwrap();
    assert!(
        output.status.success(),
        "SDK compat script failed\n{}",
        text(&output)
    );
}

/// The pinned official SDKs' json format, extract and params-preview calls, with only the base
/// URL changed and a fake model behind ferrocrawl.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node and pinned SDKs; run with `just test-compat`"]
async fn pinned_sdks_json_extract_and_params_preview_through_ferrocrawl() {
    let site = fixture().await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let (base, target) = (server.base.clone(), site.url("/page").to_string());
    tokio::task::spawn_blocking(move || {
        let mut py = Command::new("uv");
        py.current_dir(compat_dir().join("python")).args([
            "run",
            "--locked",
            "python",
            "-I",
            "compat_llm.py",
        ]);
        run_sdk(py, &base, &target);
        let mut js = Command::new("node");
        js.current_dir(compat_dir().join("node"))
            .arg("compat_llm.mjs");
        run_sdk(js, &base, &target);
    })
    .await
    .unwrap();
}

/// Scrape with the `json` format and extract, end to end against a real model. Only the fixture
/// text in this file is sent to it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real OpenAI-compatible endpoint: run with `just test-llm`"]
async fn real_endpoint_scrape_and_extract() {
    let env_var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    assert_eq!(
        env_var("FERROCRAWL_LLM_TESTS").as_deref(),
        Some("1"),
        "set FERROCRAWL_LLM_TESTS=1 and FERROCRAWL_LLM_MODEL to run this test"
    );
    let site = fixture().await;
    let mut env = Env::new(&site);
    env.config.llm.model = env_var("FERROCRAWL_LLM_MODEL").unwrap();
    env.config.llm.base_url =
        env_var("FERROCRAWL_LLM_BASE_URL").unwrap_or("http://localhost:11434/v1".into());
    env.config.llm.api_key = env_var("FERROCRAWL_LLM_API_KEY").unwrap_or_default();
    env.config.llm.max_repair_attempts = 2;
    env.config.llm.request_timeout_secs = 600;
    env.config.llm.deadline_secs = 900;
    let server = env.serve().await;
    let client = reqwest::Client::new();
    let schema = json!({"type": "object", "required": ["name", "price"], "properties": {
        "name": {"type": "string"}, "price": {"type": "number"}, "maker": {"type": "string"}}});
    let url = site.url("/page").to_string();
    let timed = async |label: &str, path: &str, body: Value| -> Value {
        let started = Instant::now();
        let response: Value = client
            .post(format!("{}{path}", server.base))
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        println!(
            "{label}: {:.1}s {response}",
            started.elapsed().as_secs_f64()
        );
        response
    };
    let body = timed(
        "json",
        "/v2/scrape",
        json!({"url": url, "formats": [{"type": "json", "schema": schema}]}),
    )
    .await;
    assert_conforms("POST", "/scrape", 200, &body);
    assert_eq!(body["data"]["json"]["price"], 19.99);
    let body = timed(
        "checkPromptInjection + summary + question",
        "/v2/scrape",
        json!({"url": url, "checkPromptInjection": true, "formats": ["summary",
            {"type": "question", "question": "How much does it weigh?"}]}),
    )
    .await;
    assert!(body["data"]["answer"].as_str().unwrap().contains("180"));
    let body = timed(
        "onlyCleanContent + redactPII",
        "/v2/scrape",
        json!({"url": url, "onlyCleanContent": true, "redactPII": true}),
    )
    .await;
    assert!(body["data"]["markdown"].as_str().unwrap().contains("19.99"));
    let body = timed(
        "params-preview",
        "/v2/crawl/params-preview",
        json!({"url": url, "prompt": "Only blog posts, at most 5 pages"}),
    )
    .await;
    assert_conforms("POST", "/crawl/params-preview", 200, &body);
    assert_eq!(body["data"]["limit"], 5);
    let started_at = Instant::now();
    let started = timed(
        "extract (submitted)",
        "/v2/extract",
        json!({"urls": [url], "schema": schema, "showSources": true}),
    )
    .await;
    let id = started["id"].as_str().unwrap();
    for _ in 0..900 {
        let body: Value = client
            .get(format!("{}/v2/extract/{id}", server.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if body["status"] != "processing" {
            println!("extract: {:.1}s {body}", started_at.elapsed().as_secs_f64());
            assert_eq!(body["status"], "completed");
            assert_eq!(body["data"]["price"], 19.99);
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the extract job did not finish");
}
