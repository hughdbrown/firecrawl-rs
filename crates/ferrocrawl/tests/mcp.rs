//! `ferrocrawl mcp` and the client commands end to end, through the real binary.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use fc_testkit::{FixtureServer, write_test_config};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const PAGE: &str = "<html><head><title>Ferrets</title></head><body><main><h1>Ferrets</h1>\
<p>Ferrets enjoy tunnels.</p><a href=\"/a/next\">Next</a></main></body></html>";

async fn site() -> FixtureServer {
    let page = || async { Html(PAGE) };
    FixtureServer::start(
        Router::new()
            .route("/a", get(page))
            .route("/a/next", get(page)),
    )
    .await
}

/// A fresh home, so a test sees neither the developer's configuration nor their data.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn config(&self, site: &FixtureServer) -> PathBuf {
        write_test_config(self.0.path(), &[site.port()])
    }

    fn command(&self, config: Option<&Path>, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.0.path())
            .current_dir(self.0.path())
            .kill_on_drop(true);
        if let Some(config) = config {
            command.arg("--config").arg(config);
        }
        command.args(args);
        command
    }

    async fn run(&self, config: Option<&Path>, args: &[&str]) -> Output {
        let output = self.command(config, args).stdin(Stdio::null()).output();
        tokio::time::timeout(Duration::from_secs(60), output)
            .await
            .unwrap()
            .unwrap()
    }
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Mcp {
    async fn start(home: &Home, config: &Path, extra: &[&str]) -> Self {
        let mut child = home
            .command(Some(config), &[&["mcp"], extra].concat())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut mcp = Self {
            stdin: child.stdin.take(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
        };
        let hello = mcp
            .call(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}}),
            )
            .await;
        assert_eq!(hello["result"]["protocolVersion"], "2025-06-18", "{hello}");
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        mcp
    }

    async fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
    }

    /// Every line on stdout must be a JSON-RPC message.
    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap_or_else(|| panic!("the server closed stdout"));
            let message: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("{line}"));
            assert_eq!(message["jsonrpc"], "2.0");
            if message["id"] == id {
                return message;
            }
        }
    }

    async fn tool(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.call(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await
    }
}

fn names(listed: &Value) -> Vec<String> {
    let tools = listed["result"]["tools"].as_array().unwrap();
    tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_session_lists_tools_scrapes_maps_and_crawls() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let mut mcp = Mcp::start(&home, &config, &[]).await;

    let listed = names(&mcp.call(2, "tools/list", json!({})).await);
    for served in [
        "firecrawl_scrape",
        "firecrawl_map",
        "firecrawl_crawl",
        "firecrawl_search",
    ] {
        assert!(listed.iter().any(|n| n == served), "{served} {listed:?}");
    }
    // A tool whose endpoint this build does not serve is not offered.
    assert!(!listed.iter().any(|n| n == "firecrawl_agent"), "{listed:?}");

    let page = site.url("/a").to_string();
    let scraped = mcp
        .tool(
            3,
            "firecrawl_scrape",
            json!({"url": page, "formats": ["markdown"]}),
        )
        .await;
    assert!(
        scraped.to_string().contains("Ferrets enjoy tunnels"),
        "{scraped}"
    );
    let mapped = mcp.tool(4, "firecrawl_map", json!({"url": page})).await;
    assert!(mapped.to_string().contains("/a/next"), "{mapped}");
    let crawled = mcp
        .tool(5, "firecrawl_crawl", json!({"url": page, "limit": 2}))
        .await;
    assert_ne!(crawled["result"]["isError"], true, "{crawled}");
    // Blocked targets are an answer, not a crash.
    let blocked = mcp
        .tool(
            6,
            "firecrawl_scrape",
            json!({"url": "http://169.254.169.254/"}),
        )
        .await;
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");

    // Closing stdin ends the session.
    drop(mcp.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(15), mcp.child.wait()).await;
    assert!(status.unwrap().unwrap().success());
}

fn document(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/docs")
        .join(name)
        .display()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_parsed_by_the_command_and_by_the_tool() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    for (name, expected) in [
        ("report.pdf", "Revenue grew by 12 percent"),
        ("report.docx", "Revenue grew by **12%**"),
        ("sales.xlsx", "| North | 1200 |"),
        ("page.html", "Revenue grew by **12%**"),
    ] {
        let output = home.run(Some(&config), &["parse", &document(name)]).await;
        assert!(stdout(&output).contains(expected), "{name}");
    }
    let output = home
        .run(
            Some(&config),
            &[
                "parse",
                &document("report.pdf"),
                "--max-pages",
                "1",
                "--json",
            ],
        )
        .await;
    let body: Value = serde_json::from_str(&stdout(&output)).unwrap();
    fc_testkit::assert_conforms("POST", "/parse", 200, &body);
    assert_eq!(body["data"]["metadata"]["numPages"], 1, "{body}");
    // A parser failure is the endpoint's documented error, not a crash.
    let scan = home
        .run(Some(&config), &["parse", &document("text.png"), "--json"])
        .await;
    assert_eq!(scan.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&scan.stdout).unwrap();
    assert_eq!(body["code"], "SERVICE_UNAVAILABLE", "{body}");

    let mut mcp = Mcp::start(&home, &config, &[]).await;
    let listed = names(&mcp.call(2, "tools/list", json!({})).await);
    assert!(listed.iter().any(|n| n == "firecrawl_parse"), "{listed:?}");
    let parsed = mcp
        .tool(
            3,
            "firecrawl_parse",
            json!({"filePath": document("report.docx"), "formats": ["markdown"]}),
        )
        .await;
    assert_ne!(parsed["result"]["isError"], true, "{parsed}");
    assert!(parsed.to_string().contains("Quarterly Report"), "{parsed}");
    let junk = home.0.path().join("junk.bin");
    std::fs::write(&junk, b"\x7fELF nonsense").unwrap();
    let refused = mcp
        .tool(4, "firecrawl_parse", json!({"filePath": junk}))
        .await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_names_can_have_a_prefix() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let mut mcp = Mcp::start(&home, &config, &["--tool-prefix", "local_"]).await;
    let listed = names(&mcp.call(2, "tools/list", json!({})).await);
    assert!(listed.iter().all(|n| n.starts_with("local_")), "{listed:?}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_an_idle_session() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let mut mcp = Mcp::start(&home, &config, &[]).await;
    let pid = mcp.child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .arg(&pid)
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(Duration::from_secs(15), mcp.child.wait()).await;
    assert!(status.unwrap().unwrap().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_run_the_api_in_their_own_process() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let page = site.url("/a").to_string();
    let crawl = home
        .run(
            Some(&config),
            &["crawl", &page, "--limit", "2", "--sitemap", "skip"],
        )
        .await;
    assert!(stdout(&crawl).contains("Ferrets enjoy tunnels"));
    let batch = home.run(Some(&config), &["batch-scrape", &page]).await;
    assert!(stdout(&batch).contains("Ferrets enjoy tunnels"));

    for args in [
        &["download", &page, "--yes"][..],
        &["x", "download", &page, "-y"][..],
    ] {
        stdout(&home.run(Some(&config), args).await);
        let saved = home.0.path().join(".firecrawl/127.0.0.1/a/index.md");
        let text = std::fs::read_to_string(&saved).unwrap();
        assert!(text.contains("Ferrets enjoy tunnels"), "{text}");
        std::fs::remove_dir_all(home.0.path().join(".firecrawl")).unwrap();
    }
    // Without a terminal nothing is downloaded unasked.
    let asked = home.run(Some(&config), &["download", &page]).await;
    assert!(!asked.status.success() && !home.0.path().join(".firecrawl").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_without_an_endpoint_say_so() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    for args in [
        &["monitor", "list"][..],
        &["credit-usage"],
        &[
            "feedback",
            "scrape",
            "0197a000-0000-7000-8000-000000000000",
            "--rating",
            "good",
        ],
    ] {
        let output = home.run(Some(&config), args).await;
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(said.contains("FEATURE_NOT_IMPLEMENTED"), "{args:?}: {said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_in_the_working_directory_is_not_trusted() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let here = home.0.path().join("ferrocrawl.toml");
    if config != here {
        std::fs::copy(&config, &here).unwrap();
    }
    // That file would allow loopback; a project's own file must not.
    let page = site.url("/a").to_string();
    let output = home.run(None, &["scrape", &page]).await;
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains("URL_BLOCKED") && said.contains("is not read here"),
        "{said}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_are_clients_of_a_server() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("PATCH"))
        .and(wiremock::matchers::path("/v2/monitor/m"))
        .and(wiremock::matchers::header("authorization", "Bearer fc-key"))
        .and(wiremock::matchers::body_json(json!({"status": "paused"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .expect(1)
        .mount(&server)
        .await;
    let home = Home::new();
    let uri = server.uri();
    let output = home
        .run(
            None,
            &[
                "--api-url",
                &uri,
                "-k",
                "fc-key",
                "monitor",
                "update",
                "m",
                "--state",
                "paused",
            ],
        )
        .await;
    assert_eq!(stdout(&output).trim(), "{\"success\":true}");
}

/// Saved copies of artifacts share their directory's parent with whatever the user keeps there.
#[tokio::test(flavor = "multi_thread")]
async fn only_saved_artifacts_are_cleaned_up() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let files = home.0.path().join("files");
    std::fs::create_dir(&files).unwrap();
    let names = [
        "thesis.pdf",
        "0197a000-0000-7000-8000-000000000000.txt",
        "0197a000-0000-7000-8000-000000000000.png",
    ];
    for name in names {
        let file = std::fs::File::create(files.join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 3600))
            .unwrap();
    }
    home.run(Some(&config), &["credit-usage"]).await;
    let left = names.map(|name| files.join(name).exists());
    assert_eq!(left, [true, true, false]);
}

/// The data directory holds scraped content and the database, whichever command made it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_data_directory_is_private_whichever_command_creates_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = Home::new();
    let data =
        json!({"markdown": "x", "metadata": {"scrapeId": "0197a000-0000-7000-8000-000000000000"}});
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/v2/scrape"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"success": true, "data": data})),
        )
        .mount(&server)
        .await;
    let uri = server.uri();
    let scrape = ["--api-url", &uri, "scrape", "https://x.test"];
    let dir = home.0.path().join(".local/share/ferrocrawl");
    // With the data elsewhere, only the last scrape is remembered there.
    let config = home.0.path().join("elsewhere.toml");
    std::fs::write(
        &config,
        "[storage]\ndatabase_url = \"sqlite://./mine.db\"\n",
    )
    .unwrap();
    for (config, args) in [
        (None, &scrape[..]),
        (Some(config.as_path()), &scrape),
        (None, &["doctor"]),
        (None, &["approve-zdr"]),
    ] {
        home.run(config, args).await;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{args:?}: {mode:o}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A server that knows `pages` (URL and Markdown/HTML content) and answers `map` with them.
async fn scripted(pages: &[(&str, &str)]) -> wiremock::MockServer {
    use wiremock::matchers::{body_partial_json, method, path};
    let server = wiremock::MockServer::start().await;
    let links: Vec<Value> = pages.iter().map(|(url, _)| json!({"url": url})).collect();
    wiremock::Mock::given(method("POST"))
        .and(path("/v2/map"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"success": true, "links": links})),
        )
        .mount(&server)
        .await;
    for (url, content) in pages {
        let data = json!({"markdown": content, "html": content});
        wiremock::Mock::given(method("POST"))
            .and(path("/v2/scrape"))
            .and(body_partial_json(json!({"url": url})))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"success": true, "data": data})),
            )
            .mount(&server)
            .await;
    }
    server
}

/// The content of every file below `dir`.
fn saved(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(saved(&path));
        } else {
            found.push(std::fs::read_to_string(path).unwrap());
        }
    }
    found.sort();
    found
}

/// A project can hold links that lead out of it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn results_are_not_written_through_links_found_in_the_working_directory() {
    use std::os::unix::fs::symlink;
    let pages = [("https://x.test/a", "one"), ("https://x.test/b", "two")];
    let server = scripted(&pages).await;
    let uri = server.uri();
    let download = ["--api-url", &uri, "download", "https://x.test", "-y"];
    let scrape = ["--api-url", &uri, "scrape", pages[0].0, pages[1].0];
    let cases = [
        (&download, ".firecrawl"),
        (&download, ".firecrawl/x.test"),
        (&download, ".firecrawl/x.test/a/index.md"),
        (&scrape, ".firecrawl"),
        (&scrape, ".firecrawl/x.test-a.md"),
    ];
    for (args, link) in cases {
        let home = Home::new();
        let outside = tempfile::tempdir().unwrap();
        let link = home.0.path().join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        if link.extension().is_some_and(|e| e == "md") {
            std::fs::write(outside.path().join("mine"), "mine").unwrap();
            symlink(outside.path().join("mine"), &link).unwrap();
        } else {
            symlink(outside.path(), &link).unwrap();
        }
        let before = saved(outside.path());
        let output = home.run(None, args).await;
        assert_eq!(saved(outside.path()), before, "{link:?}");
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(said.contains("symbolic link"), "{link:?}: {said}");
    }
    // The user's own -o may lead anywhere.
    let home = Home::new();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), home.0.path().join("out")).unwrap();
    let args = [&scrape[..], &["-o", "out"]].concat();
    stdout(&home.run(None, &args).await);
    assert_eq!(saved(outside.path()), ["one", "two"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_page_gets_its_own_file() {
    let long = format!("https://x.test/{}", "a".repeat(200));
    let longer = format!("{long}b");
    let pages = [
        ("https://x.test/", "1"),
        ("https://x.test/index.html", "2"),
        ("https://x.test/docs", "3"),
        ("https://x.test/Docs", "4"),
        ("https://x.test/docs?p=1", "5"),
        ("https://x.test/docs/p_1", "6"),
        ("http://x.test:8080/docs", "7"),
        (&long, "8"),
        (&longer, "9"),
        ("https://x.test/a/b", "A"),
        ("https://x.test/a-b", "B"),
        ("https://www.x.test/a-b", "C"),
        ("https://x.test/index.html/deep", "D"),
    ];
    let want: Vec<&str> = pages.iter().map(|(_, content)| *content).collect();
    let server = scripted(&pages).await;
    let uri = server.uri();
    let home = Home::new();
    let base = ["--api-url", &uri];
    let download = ["download", "https://x.test", "-y", "-f", "html"];
    stdout(&home.run(None, &[&base[..], &download].concat()).await);
    assert_eq!(saved(&home.0.path().join(".firecrawl")), want);
    let urls: Vec<&str> = pages.iter().map(|(url, _)| *url).collect();
    let args = [&base[..], &["scrape", "-o", "out"], &urls].concat();
    stdout(&home.run(None, &args).await);
    assert_eq!(saved(&home.0.path().join("out")), want);
}

/// A path can be too long for the file system. That is one page's problem.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_can_not_be_saved_does_not_end_a_download() {
    let deep = format!("https://x.test{}", "/part-of-a-long-path".repeat(400));
    let server = scripted(&[(&deep, "lost"), ("https://x.test/a", "kept")]).await;
    let home = Home::new();
    let uri = server.uri();
    let args = ["--api-url", &uri, "download", "https://x.test", "-y"];
    let output = home.run(None, &args).await;
    stdout(&output);
    assert_eq!(saved(&home.0.path().join(".firecrawl")), ["kept"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("1/2 succeeded, 1 failed"), "{said}");
}

const JOB: &str = "0197a000-0000-7000-8000-000000000000";

/// A server whose job answers `states` in turn; the last one repeats.
async fn job(kind: &str, states: &[(u16, Value)]) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    let server = wiremock::MockServer::start().await;
    for (i, (status, body)) in states.iter().enumerate() {
        let mut mock = wiremock::Mock::given(method("GET"))
            .and(path(format!("/v2/{kind}/{JOB}")))
            .respond_with(wiremock::ResponseTemplate::new(*status).set_body_json(body));
        if i + 1 < states.len() {
            mock = mock.up_to_n_times(1);
        }
        mock.mount(&server).await;
    }
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_run_is_waited_for_like_any_job() {
    let home = Home::new();
    let running = json!({"success": true, "status": "processing"});
    // A rate limit is not a failure.
    let limited = json!({"success": false, "error": "slow down"});
    let done = json!({"success": true, "status": "completed", "data": {"x": 1}});
    let server = job(
        "agent",
        &[(200, running.clone()), (429, limited), (200, done)],
    )
    .await;
    let uri = server.uri();
    let wait = ["--wait", "--poll-interval", "0.05"];
    let args = [&["--api-url", &uri, "agent", JOB][..], &wait].concat();
    assert!(stdout(&home.run(None, &args).await).contains("\"x\":1"));

    let ended = json!({"success": true, "status": "cancelled"});
    let server = job("agent", &[(200, ended)]).await;
    let uri = server.uri();
    let args = [&["--api-url", &uri, "agent", JOB][..], &wait].concat();
    assert_eq!(home.run(None, &args).await.status.code(), Some(1));

    let server = job("agent", &[(200, running)]).await;
    let uri = server.uri();
    for flag in ["--poll-interval", "--timeout"] {
        let args = ["--api-url", &uri, "agent", JOB, "--wait", flag, "nan"];
        let output = home.run(None, &args).await;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{said}");
        assert!(said.contains(flag), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_does_not_end_in_time_is_a_json_error() {
    let home = Home::new();
    for (command, kind) in [("crawl", "crawl"), ("agent", "agent")] {
        let state = json!({"success": true, "status": "processing"});
        let server = job(kind, &[(200, state)]).await;
        let uri = server.uri();
        let args = [
            "--api-url",
            &uri,
            command,
            JOB,
            "--wait",
            "--timeout",
            "0.2",
            "--json",
        ];
        let output = home.run(None, &args).await;
        assert_eq!(output.status.code(), Some(1));
        let body: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        assert_eq!(body["code"], "CLI_TIMEOUT", "{command}: {body}");
        let message = body["error"].as_str().unwrap();
        assert!(
            message.contains(&format!("{command} {JOB} --wait")),
            "{message}"
        );
    }
}

/// Waiting for a job is not owning it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn giving_up_on_an_existing_job_does_not_claim_to_cancel_it() {
    let slow = || async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Html(PAGE)
    };
    let site = FixtureServer::start(Router::new().route("/a", get(slow))).await;
    let home = Home::new();
    let config = home.config(&site);
    let page = site.url("/a").to_string();
    let mut child = home
        .command(Some(&config), &["crawl", &page, "--limit", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let id = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            if let Some(id) = line.strip_prefix("Job ID: ") {
                return id.to_string();
            }
        }
    })
    .await
    .unwrap();
    child.kill().await.unwrap();
    let args = ["crawl", &id, "--wait", "--timeout", "0.3"];
    let output = home.run(Some(&config), &args).await;
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("did not finish in time"), "{said}");
    assert!(!said.contains("cancelled"), "{said}");
    let output = home.run(Some(&config), &["crawl", &id]).await;
    let status: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(status["status"], "scraping", "{status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_output_is_not_a_crash() {
    let (home, site) = (Home::new(), site().await);
    let config = home.config(&site);
    let mut child = home
        .command(
            Some(&config),
            &["scrape", "http://169.254.169.254/", "--json"],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().await.unwrap();
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(!said.contains("panicked"), "{said}");
}

/// The interrupt handler replaces the default one, so the prompt has to listen for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_question_before_a_download() {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    let server = scripted(&[("https://x.test/a", "one")]).await;
    let home = Home::new();
    let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&terminal).unwrap();
    unlockpt(&terminal).unwrap();
    let name = ptsname(&terminal, Vec::new()).unwrap();
    let name = name.to_str().unwrap().to_string();
    let end = std::fs::File::options()
        .read(true)
        .write(true)
        .open(name)
        .unwrap();
    let uri = server.uri();
    let mut child = home
        .command(None, &["--api-url", &uri, "download", "https://x.test"])
        .stdin(Stdio::from(end))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut asked = Vec::new();
    let mut stderr = child.stderr.take().unwrap();
    let question = async {
        while !asked.ends_with(b"[y/N] ") {
            asked.push(stderr.read_u8().await.unwrap());
        }
    };
    tokio::time::timeout(Duration::from_secs(30), question)
        .await
        .unwrap();
    interrupt(&child);
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
    assert_eq!(status.unwrap().unwrap().code(), Some(130));
    assert!(!home.0.path().join(".firecrawl").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_a_monitor_on_stdin() {
    let home = Home::new();
    let mut code = None;
    // It prints nothing before it reads. A signal that comes too early ends it without a code.
    for secs in [1, 5, 20] {
        let mut child = home
            .command(
                None,
                &["--api-url", "http://127.0.0.1:9", "monitor", "create"],
            )
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let _open = child.stdin.take();
        tokio::time::sleep(Duration::from_secs(secs)).await;
        interrupt(&child);
        let status = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
        code = status.unwrap().unwrap().code();
        if code.is_some() {
            break;
        }
    }
    assert_eq!(code, Some(130));
}

#[cfg(unix)]
fn interrupt(child: &Child) {
    let pid = child.id().unwrap().to_string();
    let kill = std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status();
    assert!(kill.unwrap().success());
}

/// A URL with credentials is refused, and help is what people paste into a report.
#[tokio::test(flavor = "multi_thread")]
async fn help_does_not_show_the_environment() {
    let home = Home::new();
    let mut command = home.command(None, &["--help"]);
    command
        .env("FERROCRAWL_API_URL", "http://user:hunter2@x")
        .env("FERROCRAWL_API_KEY", "hunter2");
    let help = stdout(&command.output().await.unwrap());
    assert!(
        help.contains("FERROCRAWL_API_URL") && !help.contains("hunter2"),
        "{help}"
    );
}

/// Nobody is left who knows the job's ID, so a later process must not take it up again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_http_transport_cancels_what_its_calls_started() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let slow = move || async move {
        counted.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(30)).await;
        Html(PAGE)
    };
    let quick = || async { Html(PAGE) };
    let site =
        FixtureServer::start(Router::new().route("/a", get(slow)).route("/b", get(quick))).await;
    let home = Home::new();
    let config = home.config(&site);
    let mut child = home
        .command(
            Some(&config),
            &["mcp", "--transport", "http", "--bind", "127.0.0.1:0"],
        )
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let url = loop {
        let line = lines.next_line().await.unwrap().unwrap();
        if let Some((_, rest)) = line.split_once("listening on ") {
            break rest.split(',').next().unwrap().to_string();
        }
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |session: Option<String>, message: Value| {
        let mut request = client
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(message.to_string());
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        async move { request.send().await.unwrap() }
    };
    let hello = send(
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}}),
    )
    .await;
    let session = hello.headers()["mcp-session-id"].to_str().unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "firecrawl_crawl",
            "arguments": {"url": site.url("/a").to_string(), "limit": 1, "sitemap": "skip"}}});
    let _stream = send(Some(session.to_string()), call).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while hits.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let pid = child.id().unwrap().to_string();
    let kill = std::process::Command::new("kill").arg(&pid).status();
    assert!(kill.unwrap().success());
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
    assert!(status.unwrap().unwrap().success());

    let page = site.url("/b").to_string();
    let args = ["crawl", &page, "--limit", "1", "--sitemap", "skip"];
    stdout(&home.run(Some(&config), &args).await);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
