//! Interact through the real binary: `serve`, the CLI and the MCP tools, against a real Chromium
//! and the real sandbox container (`PROMPT.md` M12).
//!
//! The container tests are gated: `just images images-sandbox`, then
//! `FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p ferrocrawl --test interact --run-ignored all`.
//! The fixture is named by the address at which containers reach this machine, because the
//! browser's only way out is the egress gateway's container.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::response::Html;
use axum::routing::{get, post};
use fc_core::config::Config;
use fc_testkit::{assert_conforms, test_config};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const PAGE: &str = r#"<!doctype html><html><head><title>Shop</title></head><body>
<main><h1>Shop</h1><p>Three rings are on sale today in the old shop by the river.</p>
<button id="buy" onclick="document.title='Bought'">Buy</button>
<form action="/order" method="post"><input id="name" name="name"><button id="order">Order</button></form>
</main></body></html>"#;

/// A model that buys, then reports.
fn model_reply(body: &Value) -> Value {
    let text = body["messages"].to_string();
    if text.contains("Title: Bought") {
        json!({"action": "done", "answer": "Bought it."})
    } else {
        json!({"action": "click", "element": 0})
    }
}

/// The fixture site and a fake model, reachable from containers and from this machine.
struct Site {
    port: u16,
    host: String,
    orders: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Site {
    async fn start(host: String) -> Self {
        let orders = Arc::new(AtomicUsize::new(0));
        let count = orders.clone();
        let app = Router::new()
            .route(
                "/page",
                get(|| async {
                    (
                        [(header::SET_COOKIE, "sid=42; HttpOnly; Path=/")],
                        Html(PAGE),
                    )
                }),
            )
            .route(
                "/who",
                get(|headers: HeaderMap| async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    Html(format!("<title>{cookie}</title><p>hello</p>"))
                }),
            )
            .route(
                "/order",
                post(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(20)).await;
                        Html("<title>Ordered</title>")
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|axum::Json(body): axum::Json<Value>| async move {
                    axum::Json(json!({
                        "choices": [{"finish_reason": "stop", "message":
                            {"role": "assistant", "content": model_reply(&body).to_string()}}],
                        "usage": {"prompt_tokens": 40, "completion_tokens": 9}
                    }))
                }),
            );
        let bind = if host == "127.0.0.1" {
            "127.0.0.1:0"
        } else {
            "0.0.0.0:0"
        };
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            port,
            host,
            orders,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}:{}{path}", self.host, self.port)
    }
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The egress gateways that allow `port`, which only one test's servers do.
fn gateways(port: u16) -> Vec<String> {
    docker(&["ps", "-aq", "--filter", "name=ferrocrawl-gw-"])
        .lines()
        .filter(|id| {
            // One that another test's sweep or shutdown removes meanwhile is not ours.
            let out = Command::new("docker")
                .args(["inspect", "--format", "{{.Config.Env}}", id])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&format!(",{port} "))
        })
        .map(str::to_string)
        .collect()
}

/// The address at which containers reach this machine.
fn host_ip() -> String {
    let image = Config::default().security.egress_image;
    let name = "host.docker.internal";
    let host = format!("{name}:host-gateway");
    let out = docker(&[
        "run",
        "--rm",
        "--add-host",
        &host,
        "--entrypoint",
        "getent",
        &image,
        "ahostsv4",
        name,
    ]);
    out.split_whitespace().next().unwrap().to_string()
}

fn enabled() {
    assert_eq!(
        std::env::var("FERROCRAWL_BROWSER_TESTS").as_deref(),
        Ok("1"),
        "set FERROCRAWL_BROWSER_TESTS=1 to run the real-container suites"
    );
}

/// A configuration, data directory and home of its own.
struct Env {
    dir: tempfile::TempDir,
    config: Config,
}

impl Env {
    fn new(site: &Site) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(&[site.port]);
        config.storage.database_url = format!("sqlite://{}/db/f.db", dir.path().display());
        config.storage.blob_dir = dir.path().join("data/blobs").display().to_string();
        config.browser.profiles_dir = dir.path().join("profiles").display().to_string();
        config
            .security
            .target_allowlist_cidrs
            .push(format!("{}/32", site.host));
        // The fixture's container-side address can't be reached from this machine for robots.txt.
        config.fetch.respect_robots_default = false;
        config.llm.enabled = true;
        config.llm.base_url = format!("http://127.0.0.1:{}/v1", site.port);
        config.llm.model = "m".into();
        Self { dir, config }
    }

    fn command(&self, args: &[&str]) -> Command {
        let path: PathBuf = self.dir.path().join("ferrocrawl.toml");
        std::fs::write(&path, toml::to_string(&self.config).unwrap()).unwrap();
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
        command
            .arg("--config")
            .arg(path)
            .args(args)
            .current_dir(self.dir.path())
            .env_remove("FERROCRAWL_CONFIG")
            .env_remove("FERROCRAWL_BROWSER_TESTS")
            // The CLI remembers the last scrape; a test leaves none in the developer's home.
            .env("XDG_DATA_HOME", self.dir.path().join("home/data"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home/config"));
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    /// Run a command that must succeed; its stdout.
    async fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args).await;
        assert!(
            output.status.success(),
            "{args:?}\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    async fn serve(&mut self) -> Server {
        let (port, admin) = (free_port(), free_port());
        self.config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
        self.config.server.admin_bind = format!("127.0.0.1:{admin}").parse().unwrap();
        self.config.server.public_base_url = format!("http://127.0.0.1:{port}");
        let log = std::fs::File::create(self.dir.path().join("serve.log")).unwrap();
        let child = self
            .command(&["serve"])
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        let server = Server {
            child,
            base: self.config.server.public_base_url.clone(),
            client: reqwest::Client::new(),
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
    client: reqwest::Client,
}

impl Server {
    async fn send(&self, verb: &str, path: &str, body: Value) -> (u16, Value) {
        let mut request = self
            .client
            .request(verb.parse().unwrap(), format!("{}{path}", self.base));
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }

    async fn scrape(&self, body: Value) -> String {
        let (status, body) = self.send("POST", "/v2/scrape", body).await;
        assert_eq!(status, 200, "{body}");
        body["data"]["metadata"]["scrapeId"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Interact with a scrape; the response must be a successful one of the contract.
    async fn interact(&self, scrape: &str, body: Value) -> Value {
        let path = format!("/v2/scrape/{scrape}/interact");
        let (status, body) = self.send("POST", &path, body).await;
        assert_eq!(status, 200, "{body}");
        assert_conforms("POST", "/scrape/{jobId}/interact", 200, &body);
        body
    }

    async fn node(&self, scrape: &str, code: &str) -> Value {
        let out = self.interact(scrape, json!({"code": code})).await;
        assert_eq!(out["success"], true, "{out}");
        out["result"].clone()
    }

    /// Stop as an operator would.
    async fn stop(mut self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        tokio::task::spawn_blocking(move || self.child.wait().unwrap())
            .await
            .unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Gracefully, so that its containers go too.
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        for _ in 0..100 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn serve_continues_a_scrape_in_its_own_browser() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let scrape = server
        .scrape(json!({"url": site.url("/page"), "waitFor": 10}))
        .await;

    // Warm: the very page the scrape left, with its cookie, and one session for every call.
    let title = server
        .interact(
            &scrape,
            json!({"code": "await page.title()", "origin": "test"}),
        )
        .await;
    assert_eq!(title["result"], "Shop", "{title}");
    assert_eq!(
        (&title["exitCode"], &title["killed"]),
        (&json!(0), &json!(false))
    );
    server
        .node(&scrape, "await page.evaluate(() => { window.mark = 7 })")
        .await;
    assert_eq!(
        server
            .node(&scrape, "await page.evaluate(() => window.mark)")
            .await,
        "7"
    );
    let cookies = "(await context.cookies()).map(c => c.name + '=' + c.value).join()";
    assert_eq!(server.node(&scrape, cookies).await, "sid=42");

    let python = server
        .interact(
            &scrape,
            json!({"language": "python",
                   "code": "print('hi')\nawait page.click('#buy')\nawait page.title()"}),
        )
        .await;
    assert_eq!(python["success"], true, "{python}");
    assert_eq!(python["result"], "Bought");
    assert_eq!(python["stdout"], "hi\n");

    let bash = async |code: &str| {
        let body = json!({"language": "bash", "code": code, "timeout": 60});
        let out = server.interact(&scrape, body).await;
        assert_eq!(out["success"], true, "{out}");
        out["stdout"].as_str().unwrap().to_string()
    };
    let shown = bash("agent-browser get title && agent-browser snapshot -i").await;
    assert!(
        shown.contains("Bought") && shown.contains("Order"),
        "{shown}"
    );

    // Element refs of one call are good in the next.
    let listed = bash("agent-browser reload && agent-browser snapshot -i").await;
    let (_, rest) = listed.split_once("\"Buy\" [ref=").unwrap();
    let (buy, _) = rest.split_once(']').unwrap();
    let title = bash(&format!(
        "agent-browser click @{buy} && agent-browser get title"
    ))
    .await;
    assert!(title.contains("Bought"), "{title}");

    // Failures are results, not errors.
    let thrown = server
        .interact(&scrape, json!({"code": "throw new Error('broken')"}))
        .await;
    assert_eq!(thrown["success"], false);
    assert_eq!(thrown["error"], "broken");
    assert_eq!(thrown["exitCode"], 1);
    let hung = server
        .interact(&scrape, json!({"code": "for (;;) {}", "timeout": 2}))
        .await;
    assert_eq!(
        (&hung["success"], &hung["killed"]),
        (&json!(false), &json!(true)),
        "{hung}"
    );
    assert_eq!(
        server.node(&scrape, "await page.title()").await,
        "Bought",
        "still usable"
    );

    // A prompt works on the same page.
    server.node(&scrape, "await page.reload()").await;
    let prompted = server
        .interact(&scrape, json!({"prompt": "Buy the ring"}))
        .await;
    assert_eq!(prompted["output"], "Bought it.", "{prompted}");
    assert_eq!(server.node(&scrape, "await page.title()").await, "Bought");

    // Stopped: the next call restores the scrape's state in a new context.
    let path = format!("/v2/scrape/{scrape}/interact");
    let (status, body) = server.send("DELETE", &path, Value::Null).await;
    assert_eq!((status, &body["success"]), (200, &json!(true)));
    assert_conforms("DELETE", "/scrape/{jobId}/interact", 200, &body);
    assert_eq!(server.send("DELETE", &path, Value::Null).await.0, 404);
    assert_eq!(server.node(&scrape, "await page.title()").await, "Shop");
    let who = format!(
        "await page.goto('{}'); await page.title()",
        site.url("/who")
    );
    assert_eq!(
        server.node(&scrape, &who).await,
        "sid=42",
        "the cookie came along"
    );
    server.stop().await;

    // A new process continues where the old one's session was.
    let server = env.serve().await;
    assert_eq!(server.node(&scrape, "await page.title()").await, "sid=42");
    server.stop().await;
}

/// What sandboxed code can and can't reach.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn sandboxed_code_reaches_only_its_session_and_the_egress_proxy() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let (_, session) = server.send("POST", "/v2/interact", json!({})).await;
    assert_conforms("POST", "/interact", 200, &session);
    let id = session["id"].as_str().unwrap().to_string();
    let path = format!("/v2/interact/{id}/execute");
    let bash = async |code: &str| {
        let body = json!({"language": "bash", "code": code, "timeout": 60});
        let (status, out) = server.send("POST", &path, body).await;
        assert_eq!(status, 200, "{out}");
        assert_conforms("POST", "/interact/{sessionId}/execute", 200, &out);
        out["stdout"].as_str().unwrap().trim().to_string()
    };
    // No route out, no DNS, no way to write outside /tmp, no privileges.
    assert_eq!(
        bash("tail -n +2 /proc/net/route; getent hosts example.com || echo nothing").await,
        "nothing"
    );
    assert_eq!(
        bash("touch /opt/x 2>/dev/null || echo read-only").await,
        "read-only"
    );
    assert_eq!(
        bash("id -u; grep CapEff /proc/self/status").await,
        "10003\nCapEff:\t0000000000000000"
    );
    for target in [site.url("/who"), "http://1.1.1.1/".into()] {
        let direct =
            format!("curl -sS --noproxy '*' -m 5 {target} >/dev/null 2>&1 || echo unreachable");
        assert_eq!(bash(&direct).await, "unreachable");
    }
    // The egress proxy applies the policy to it.
    let via = "curl -sS -m 10 --noproxy '' -o /dev/null -w '%{http_code}' -x http://127.0.0.1:3128";
    assert_eq!(bash(&format!("{via} http://169.254.169.254/")).await, "403");
    let allowed = format!("{via} http://127.0.0.1:{}/who", site.port);
    assert_eq!(bash(&allowed).await, "200");
    // Nothing of another session's, or the browser's, is visible over its DevTools endpoint.
    let other = server
        .scrape(json!({"url": site.url("/page"), "waitFor": 10}))
        .await;
    let seen = bash("curl -sS http://127.0.0.1:9222/json/list").await;
    assert!(
        seen.contains("about:blank") && !seen.contains("/page"),
        "{seen}"
    );
    let (_, out) = server
        .send(
            "POST",
            &path,
            json!({"code": "browser.contexts().length + ':' + context.pages().length"}),
        )
        .await;
    assert_eq!(out["result"], "1:1", "{out}");
    let (_, out) = server
        .send(
            "POST",
            &path,
            json!({"code": "await page.goto('file:///etc/passwd')"}),
        )
        .await;
    assert_eq!(out["success"], false);
    assert_eq!(server.node(&other, "await page.title()").await, "Shop");

    let (status, ended) = server
        .send("DELETE", &format!("/v2/interact/{id}"), Value::Null)
        .await;
    assert_eq!(status, 200);
    assert_conforms("DELETE", "/interact/{sessionId}", 200, &ended);
    server.stop().await;
}

/// The session's URLs: raw CDP, the live view, and the interactive live view.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn session_urls_give_cdp_a_live_view_and_control() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let scrape = server
        .scrape(json!({"url": site.url("/page"), "waitFor": 10}))
        .await;
    let out = server.interact(&scrape, json!({"code": "1"})).await;
    let url = |field: &str| out[field].as_str().unwrap().to_string();

    let (mut cdp, _) = tokio_tungstenite::connect_async(url("cdpUrl"))
        .await
        .unwrap();
    cdp.send(Message::text(
        json!({"id": 1, "method": "Target.getTargets"}).to_string(),
    ))
    .await
    .unwrap();
    let answer = loop {
        let message = cdp.next().await.unwrap().unwrap();
        let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        if value["id"] == 1 {
            break value;
        }
    };
    let targets = answer["result"]["targetInfos"].as_array().unwrap();
    assert_eq!(targets.len(), 1, "{answer}");
    assert_eq!(targets[0]["title"], "Shop");

    let page = reqwest::get(url("liveViewUrl")).await.unwrap();
    assert_eq!(page.status(), 200);
    let csp = page.headers()["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains("default-src 'none'") && !csp.contains("frame-ancestors"),
        "{csp}"
    );
    assert!(
        page.text()
            .await
            .unwrap()
            .contains("data-control=\"false\"")
    );

    // Watching gives frames; a viewer's input is ignored, a controller's is not.
    let click = r#"document.querySelector('#buy').getBoundingClientRect().toJSON()"#;
    let at = server
        .node(&scrape, &format!("await page.evaluate(() => {click})"))
        .await;
    let at: Value = serde_json::from_str(at.as_str().unwrap()).unwrap();
    let (x, y) = (
        at["x"].as_f64().unwrap() + 3.0,
        at["y"].as_f64().unwrap() + 3.0,
    );
    for (field, expected) in [
        ("liveViewUrl", "Shop"),
        ("interactiveLiveViewUrl", "Bought"),
    ] {
        let socket = url(field)
            .replacen("http", "ws", 1)
            .replace("/live?", "/live/ws?");
        let (mut view, _) = tokio_tungstenite::connect_async(socket).await.unwrap();
        let frame = view.next().await.unwrap().unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], "frame");
        assert!(frame["data"].as_str().unwrap().len() > 100);
        for event in ["down", "up"] {
            let input = json!({"type": "mouse", "event": event, "button": "left", "x": x, "y": y,
                               "clickCount": 1});
            view.send(Message::text(input.to_string())).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            server.node(&scrape, "await page.title()").await,
            expected,
            "{field}"
        );
    }

    // The URLs die with the session, and every connection with it.
    let path = format!("/v2/scrape/{scrape}/interact");
    assert_eq!(server.send("DELETE", &path, Value::Null).await.0, 200);
    assert_eq!(
        reqwest::get(url("liveViewUrl")).await.unwrap().status(),
        404
    );
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = cdp.next().await {
            if message.is_close() {
                break;
            }
        }
    });
    assert!(closed.await.is_ok(), "the CDP connection is closed");
    server.stop().await;
}

/// A standalone session's profile, through the route names the pinned SDKs use.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn a_profile_is_saved_when_its_session_ends_and_read_by_the_next() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let open = async |save: bool| {
        let profile = json!({"name": "work", "saveChanges": save});
        let body = json!({"profile": profile, "streamWebView": false, "ttl": 120});
        server.send("POST", "/v2/browser", body).await
    };
    let run = async |id: &str, code: &str| {
        let path = format!("/v2/browser/{id}/execute");
        let (_, out) = server.send("POST", &path, json!({"code": code})).await;
        assert_eq!(out["success"], true, "{out}");
        out["result"].clone()
    };
    let (status, first) = open(true).await;
    assert_eq!(status, 200, "{first}");
    assert!(first.get("liveViewUrl").is_none());
    let id = first["id"].as_str().unwrap();
    let who = site.url("/who");
    run(id, &format!("await page.goto('{who}'); \
        await page.evaluate(() => {{ localStorage.setItem('k', 'saved'); document.cookie = 'p=1; max-age=3600' }})"))
        .await;
    assert_eq!(open(true).await.0, 409, "one saving session at a time");
    let (status, _) = server
        .send("DELETE", &format!("/v2/browser/{id}"), Value::Null)
        .await;
    assert_eq!(status, 200);

    let (_, second) = open(false).await;
    let id = second["id"].as_str().unwrap();
    let read = format!(
        "await page.goto('{who}'); (await page.evaluate(() => localStorage.getItem('k'))) + await page.title()"
    );
    assert_eq!(run(id, &read).await, "savedp=1");
    let (_, listed) = server
        .send("GET", "/v2/browser?status=active", Value::Null)
        .await;
    assert_conforms("GET", "/interact", 200, &listed);
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["id"], id);
    server.stop().await;
}

/// The replay-safety rule (§2.15.3): code that submitted a form when the server died is never
/// run again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn a_killed_server_never_repeats_a_submission_and_its_containers_are_swept() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let mut server = env.serve().await;
    let scrape = server
        .scrape(json!({"url": site.url("/page"), "waitFor": 10}))
        .await;
    server.node(&scrape, "1").await;
    let url = format!("{}/v2/scrape/{scrape}/interact", server.base);
    let client = server.client.clone();
    let pending = tokio::spawn(async move {
        let body = json!({"code": "await page.click('#order')", "timeout": 60});
        client.post(url).json(&body).send().await.is_err()
    });
    for _ in 0..100 {
        if site.orders.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(site.orders.load(Ordering::SeqCst), 1);
    let left = gateways(site.port);
    assert_eq!(left.len(), 1);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    assert!(pending.await.unwrap(), "the caller sees the connection die");

    let server = env.serve().await;
    assert_eq!(server.node(&scrape, "await page.title()").await, "Shop");
    let mut now = gateways(site.port);
    for _ in 0..60 {
        if !now.contains(&left[0]) {
            break;
        }
        // Another process may be in the middle of removing it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        now = gateways(site.port);
    }
    assert!(
        now.len() == 1 && now != left,
        "the dead server's containers are gone: {left:?} {now:?}"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        site.orders.load(Ordering::SeqCst),
        1,
        "exactly one submission"
    );
    server.stop().await;
}

/// `ferrocrawl scrape`, then `interact` in processes of their own: the state is carried along.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn the_cli_continues_its_last_scrape_and_stops_it() {
    enabled();
    let site = Site::start(host_ip()).await;
    let env = Env::new(&site);
    env.ok(&["scrape", &site.url("/page"), "--wait-for", "10"])
        .await;
    assert_eq!(
        env.ok(&["interact", "-c", "await page.title()"]).await,
        "Shop"
    );
    let goto = format!("await page.goto('{}')", site.url("/who"));
    env.ok(&["interact", "-c", &goto]).await;
    assert_eq!(
        env.ok(&["interact", "--python", "-c", "await page.title()"])
            .await,
        "sid=42",
        "the next command starts where the last one ended"
    );
    assert_eq!(
        env.ok(&["interact", "--bash", "-c", "agent-browser get title"])
            .await,
        "sid=42"
    );
    let back = format!("await page.goto('{}')", site.url("/page"));
    env.ok(&["interact", "-c", &back]).await;
    assert_eq!(env.ok(&["interact", "Buy the ring"]).await, "Bought it.");
    let body: Value =
        serde_json::from_str(&env.ok(&["interact", "-c", "1", "--json"]).await).unwrap();
    assert_conforms("POST", "/scrape/{jobId}/interact", 200, &body);
    assert_eq!(body["cdpUrl"], Value::Null, "this process serves no URLs");
    assert!(
        env.ok(&["interact", "stop"])
            .await
            .contains("Session stopped")
    );
    let again = env.run(&["interact", "-c", "1"]).await;
    assert!(String::from_utf8_lossy(&again.stderr).contains("no scrape to continue"));
}

/// An agent's `firecrawl_interact` and `firecrawl_interact_stop`, over stdio.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a container runtime and the ferrocrawl images; run with `just test-gated`"]
async fn the_mcp_tools_open_drive_and_stop_a_session() {
    enabled();
    let site = Site::start(host_ip()).await;
    let env = Env::new(&site);
    let url = site.url("/page");
    let results = mcp(&env, move |call| {
        let tool = |call: &mut dyn FnMut(&str, Value) -> Value, name: &str, arguments: Value| {
            call("tools/call", json!({"name": name, "arguments": arguments}))
        };
        let opened = tool(
            call,
            "firecrawl_interact",
            json!({"url": url, "scrapeOptions": {"waitFor": 10}, "code": "await page.title()"}),
        );
        let body = opened["structuredContent"].clone();
        let id = body["scrapeId"].as_str().unwrap_or_default().to_string();
        let prompted = tool(
            call,
            "firecrawl_interact",
            json!({"scrapeId": id, "prompt": "Buy the ring"}),
        );
        let stopped = tool(call, "firecrawl_interact_stop", json!({"scrapeId": id}));
        vec![opened, prompted, stopped]
    })
    .await;
    for result in &results {
        assert_ne!(result["isError"], true, "{result}");
    }
    assert!(results[0].to_string().contains("Shop"), "{}", results[0]);
    assert!(!results[0].to_string().contains("cdpUrl"));
    assert!(
        results[1].to_string().contains("Bought it."),
        "{}",
        results[1]
    );
}

/// Run `exchange` against `ferrocrawl mcp`.
async fn mcp(
    env: &Env,
    exchange: impl FnOnce(&mut dyn FnMut(&str, Value) -> Value) -> Vec<Value> + Send + 'static,
) -> Vec<Value> {
    use std::io::{BufRead as _, BufReader, Write as _};
    let mut command = env.command(&["mcp"]);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    tokio::task::spawn_blocking(move || {
        let mut child = command.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut id = 0;
        let mut call = |method: &str, params: Value| {
            id += 1;
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(stdin, "{message}").unwrap();
            loop {
                let line = lines.next().unwrap().unwrap();
                let answer: Value = serde_json::from_str(&line).unwrap();
                if answer["id"] == id {
                    return answer["result"].clone();
                }
            }
        };
        call(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        );
        let results = exchange(&mut call);
        // End of input ends the server, which ends its sessions and containers.
        drop(stdin);
        child.wait().unwrap();
        results
    })
    .await
    .unwrap()
}

// ----- without containers --------------------------------------------------------------------

/// The endpoint is served, so the tools are offered and the commands reach it; without an
/// isolated browser they say so.
#[tokio::test(flavor = "multi_thread")]
async fn without_isolation_the_cli_and_the_tools_return_the_documented_error() {
    let site = Site::start("127.0.0.1".into()).await;
    let mut env = Env::new(&site);
    env.config.security.sandbox = "none".into();
    let url = site.url("/page");
    let id: Value = serde_json::from_str(&env.ok(&["scrape", &url, "--json"]).await).unwrap();
    let id = id["data"]["metadata"]["scrapeId"]
        .as_str()
        .unwrap()
        .to_string();

    let code = env.run(&["interact", "-c", "1"]).await;
    assert!(!code.status.success());
    let said = String::from_utf8_lossy(&code.stderr).to_string();
    assert!(
        said.contains(&id) && said.contains("SANDBOX_UNAVAILABLE"),
        "{said}"
    );
    let prompt = env.run(&["interact", "Buy the ring", "--json"]).await;
    let body: Value = serde_json::from_slice(&prompt.stdout).unwrap();
    assert_eq!(body["code"], "BROWSER_EGRESS_UNAVAILABLE", "{body}");
    let stop = env.run(&["interact", "stop"]).await;
    assert!(String::from_utf8_lossy(&stop.stderr).contains("Browser session not found."));
    let unknown = "019a0000-0000-7000-8000-000000000001";
    let missing = env.run(&["interact", unknown, "-c", "1"]).await;
    assert!(String::from_utf8_lossy(&missing.stderr).contains("NOT_FOUND"));

    let results = mcp(&env, move |call| {
        let listed = call("tools/list", json!({}));
        let arguments = json!({"scrapeId": id, "prompt": "Buy"});
        let called = call(
            "tools/call",
            json!({"name": "firecrawl_interact", "arguments": arguments}),
        );
        vec![listed, called]
    })
    .await;
    let names = results[0]["tools"].to_string();
    for name in ["\"firecrawl_interact\"", "\"firecrawl_interact_stop\""] {
        assert!(names.contains(name), "{name} is offered");
    }
    assert_eq!(results[1]["isError"], true);
    assert!(
        results[1]
            .to_string()
            .contains("BROWSER_EGRESS_UNAVAILABLE"),
        "{}",
        results[1]
    );
}

/// An MCP listener answers the links its tools hand out: artifacts and session URLs.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_over_http_serves_the_links_of_its_tools() {
    let site = Site::start("127.0.0.1".into()).await;
    let mut env = Env::new(&site);
    env.config.security.sandbox = "none".into();
    let bind = format!("127.0.0.1:{}", free_port());
    let mut child = env
        .command(&["mcp", "--transport", "http", "--bind", &bind])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let id = "019a0000-0000-7000-8000-000000000001";
    let mut answers = Vec::new();
    for path in [
        format!("interact/{id}/live?token=x"),
        format!("files/{id}?exp=1&sig=x"),
    ] {
        for _ in 0..100 {
            if let Ok(response) = reqwest::get(format!("http://{bind}/v2/{path}")).await {
                answers.push((response.status().as_u16(), response.text().await.unwrap()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(answers.len(), 2);
    for ((status, body), expected) in answers.iter().zip(["Browser session", "File"]) {
        assert_eq!(*status, 404, "{body}");
        assert!(body.contains(expected), "{body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_the_code_sandbox() {
    let site = Site::start("127.0.0.1".into()).await;
    let mut env = Env::new(&site);
    env.config.security.sandbox = "none".into();
    let output = env.run(&["doctor"]).await;
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let line = text
        .lines()
        .find(|l| l.contains("code sandbox"))
        .unwrap_or(&text);
    assert!(
        line.contains("FAILED") && line.contains("just images-sandbox"),
        "{text}"
    );
}

fn compat_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat")
}

/// The pinned official SDKs' interact and browser methods with only the base URL changed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node, pinned SDKs and the ferrocrawl images; run with `just test-compat`"]
async fn pinned_sdks_interact_through_ferrocrawl() {
    enabled();
    let site = Site::start(host_ip()).await;
    let mut env = Env::new(&site);
    let server = env.serve().await;
    let (base, target) = (server.base.clone(), site.url("/page"));
    tokio::task::spawn_blocking(move || {
        let mut py = Command::new("uv");
        py.current_dir(compat_dir().join("python")).args([
            "run",
            "--locked",
            "python",
            "-I",
            "compat_interact.py",
        ]);
        let mut js = Command::new("node");
        js.current_dir(compat_dir().join("node"))
            .arg("compat_interact.mjs");
        for mut command in [py, js] {
            let output = command.arg(&base).arg(&target).output().unwrap();
            assert!(
                output.status.success(),
                "SDK compat script failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    })
    .await
    .unwrap();
    server.stop().await;
}
