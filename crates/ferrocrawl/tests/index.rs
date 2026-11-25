//! The specialized indexes and the provider library through the real binary: the client
//! commands and the `mcp` tools. Every upstream is wiremock with recorded responses.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fc_testkit::test_config;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A fresh home whose configuration points every index and provider at `upstream`.
struct Home {
    dir: tempfile::TempDir,
    config: PathBuf,
}

async fn upstream() -> MockServer {
    let server = MockServer::start().await;
    let file = |name: &str| {
        let path = format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(path).unwrap()
    };
    let json_file = |name: &str| {
        ResponseTemplate::new(200)
            .set_body_raw(file(&format!("upstream/{name}")), "application/json")
    };
    for (at, response) in [
        (
            "/github/search/repositories",
            json_file("github_repos.json"),
        ),
        ("/github/search/issues", json_file("github_issues.json")),
        ("/ecfr/api/search/v1/results", json_file("ecfr.json")),
        ("/openalex/works", json_file("openalex_search.json")),
        (
            "/uniprot/uniprotkb/search",
            json_file("uniprot_Q6P087.json").insert_header("x-uniprot-release", "2026_04"),
        ),
        (
            "/openalex/works/doi:10.48550%2Farxiv.2105.05233",
            json_file("openalex_work.json"),
        ),
        (
            "/arxiv/api/query",
            ResponseTemplate::new(200)
                .set_body_raw(file("upstream/arxiv_id.xml"), "application/atom+xml"),
        ),
        (
            "/arxiv/pdf/2105.05233",
            ResponseTemplate::new(200).set_body_raw(file("docs/report.pdf"), "application/pdf"),
        ),
        (
            "/npm/express/latest",
            ResponseTemplate::new(200)
                .set_body_json(json!({"name": "express", "version": "5.1.0"})),
        ),
    ] {
        Mock::given(path(at))
            .respond_with(response)
            .mount(&server)
            .await;
    }
    server
}

impl Home {
    fn new(upstream: &MockServer) -> Self {
        Self::with(upstream, test_config(&[]))
    }

    fn with(upstream: &MockServer, mut config: fc_core::config::Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let uri = upstream.uri();
        let b = &mut config.indexes.base_urls;
        b.github = format!("{uri}/github");
        b.ecfr = format!("{uri}/ecfr");
        b.openalex = format!("{uri}/openalex");
        b.arxiv = format!("{uri}/arxiv");
        b.uniprot = format!("{uri}/uniprot");
        config.tools.base_urls.npm = format!("{uri}/npm");
        config.indexes.min_interval_ms = 0;
        config.storage.database_url = format!("sqlite://{}/ferrocrawl.db", dir.path().display());
        config.storage.blob_dir = dir.path().join("blobs").display().to_string();
        config.browser.profiles_dir = dir.path().join("profiles").display().to_string();
        let config_path = dir.path().join("ferrocrawl.toml");
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        Self {
            dir,
            config: config_path,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.dir.path())
            .current_dir(self.dir.path())
            .kill_on_drop(true)
            .arg("--config")
            .arg(&self.config)
            .args(args);
        command
    }

    /// Run a command that must succeed; its stdout.
    async fn run(&self, args: &[&str]) -> String {
        let output = self.command(args).stdin(Stdio::null()).output();
        let output = tokio::time::timeout(Duration::from_secs(60), output)
            .await
            .unwrap()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {said}");
        String::from_utf8(output.stdout).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_index_and_library_commands_answer() {
    let upstream = upstream().await;
    let home = Home::new(&upstream);

    let found: Value =
        serde_json::from_str(&home.run(&["developer", "http retries", "--json"]).await).unwrap();
    assert_eq!(found["success"], true, "{found}");
    assert!(found.to_string().contains("acme/httpkit"), "{found}");
    assert!(
        home.run(&["developer", "http retries"])
            .await
            .contains("httpkit")
    );

    let gov = home.run(&["gov", "drone registration", "--json"]).await;
    let gov: Value = serde_json::from_str(&gov).unwrap();
    assert!(gov.to_string().contains("ecfr"), "{gov}");

    let papers = home
        .run(&["research", "search-papers", "diffusion models", "--json"])
        .await;
    let papers: Value = serde_json::from_str(&papers).unwrap();
    assert!(
        !papers["results"].as_array().unwrap().is_empty(),
        "{papers}"
    );
    let protein = home.run(&["research", "lookup-protein", "Q6P087"]).await;
    assert!(protein.contains("Q6P087"), "{protein}");

    // A provider call, and the same request ID answers with the same response.
    let args = [
        "scrape",
        "npm/package",
        "--options",
        "{\"name\":\"express\"}",
        "--request-id",
        "r-1",
        "--json",
    ];
    let first: Value = serde_json::from_str(&home.run(&args).await).unwrap();
    assert_eq!(
        first["data"]["alexandria"][0]["data"]["version"], "5.1.0",
        "{first}"
    );
    let again: Value = serde_json::from_str(&home.run(&args).await).unwrap();
    assert_eq!(again["scrape_id"], first["scrape_id"]);
    let tools = home
        .run(&["search", "alexandria", "npm packages", "--json"])
        .await;
    assert!(
        tools.contains("\"capability\":\"package\"")
            || tools.contains("\"capability\": \"package\""),
        "{tools}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_session_uses_the_indexes_and_the_library() {
    let upstream = upstream().await;
    let home = Home::new(&upstream);
    let mut child = home
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut id = 0;
    let mut call = async |method: &str, params: Value| -> Value {
        id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let answer: Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == id {
                return answer;
            }
        }
    };
    call(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
    )
    .await;
    let listed = call("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for served in [
        "firecrawl_research_search_papers",
        "firecrawl_research_inspect_paper",
        "firecrawl_research_related_papers",
        "firecrawl_research_read_paper",
        "firecrawl_research_lookup_protein",
        "firecrawl_developer_search",
        "firecrawl_gov_search",
        "alexandria_library_search",
        "alexandria_library_read",
        "firecrawl_save_skill",
        "people_company_search",
        "people_company_enrich",
        "jobs_search",
    ] {
        assert!(names.contains(&served), "{served}: {names:?}");
    }

    let mut tool = async |name: &str, arguments: Value| -> Value {
        let answer = call("tools/call", json!({"name": name, "arguments": arguments})).await;
        assert_ne!(answer["result"]["isError"], true, "{name}: {answer}");
        answer["result"].clone()
    };
    let found = tool(
        "firecrawl_developer_search",
        json!({"query": "http retries"}),
    )
    .await;
    assert!(found.to_string().contains("acme/httpkit"), "{found}");
    let gov = tool(
        "firecrawl_gov_search",
        json!({"query": "drone registration"}),
    )
    .await;
    assert!(gov.to_string().contains("ecfr"), "{gov}");
    let papers = tool(
        "firecrawl_research_search_papers",
        json!({"query": "diffusion models"}),
    )
    .await;
    assert!(papers.to_string().contains("Diffusion"), "{papers}");
    let protein = tool(
        "firecrawl_research_lookup_protein",
        json!({"protein": "Q6P087"}),
    )
    .await;
    assert!(protein.to_string().contains("Q6P087"), "{protein}");

    // The PDF is read by a `ferrocrawl parse-worker` process.
    let read = tool(
        "firecrawl_research_read_paper",
        json!({"paperId": "arxiv:2105.05233", "question": "quarterly report revenue"}),
    )
    .await;
    assert!(read.to_string().contains("Quarterly"), "{read}");

    let listing = tool(
        "alexandria_library_search",
        json!({"command": "ls /library/developer/npm"}),
    )
    .await;
    assert_eq!(
        listing["content"][0]["text"], "README.md\npackage.md\nsearch.md",
        "{listing}"
    );
    let read = tool(
        "alexandria_library_read",
        json!({"calls": [{"provider": "npm", "capability": "package", "options": {"name": "express"}}]}),
    )
    .await;
    assert!(read.to_string().contains("5.1.0"), "{read}");
    let saved = tool(
        "firecrawl_save_skill",
        json!({"name": "Check a package", "description": "Use for npm.", "body": "Run @npm/package."}),
    )
    .await;
    assert!(
        saved
            .to_string()
            .contains("/library/skills/team/check-a-package/SKILL.md"),
        "{saved}"
    );
    let skill = tool(
        "alexandria_library_search",
        json!({"command": "cat /library/skills/team/check-a-package/SKILL.md"}),
    )
    .await;
    assert!(skill.to_string().contains("Run @npm/package."), "{skill}");
}

/// Gated: needs `uv`, `node` and the installed pinned packages (`just test-compat`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires uv/node and pinned SDKs; run with `just test-compat`"]
async fn pinned_sdks_use_the_tool_registry_through_ferrocrawl() {
    let upstream = upstream().await;
    let page = "<html><body><main><p>Ferrets enjoy tunnels.</p></main></body></html>";
    let site = fc_testkit::FixtureServer::start(axum::Router::new().route(
        "/page",
        axum::routing::get(move || async move { axum::response::Html(page) }),
    ))
    .await;
    let free = || {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().port()
    };
    let (port, admin) = (free(), free());
    let mut config = test_config(&[site.port()]);
    config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
    config.server.admin_bind = format!("127.0.0.1:{admin}").parse().unwrap();
    config.server.public_base_url = format!("http://127.0.0.1:{port}");
    let home = Home::with(&upstream, config);
    let _server = home
        .command(&["serve"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let mut live = false;
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            live = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(live, "ferrocrawl serve did not start");

    let compat = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat");
    let target = site.url("/page").to_string();
    let mut py = Command::new("uv");
    py.current_dir(compat.join("python")).args([
        "run",
        "--locked",
        "python",
        "-I",
        "compat_tools.py",
    ]);
    let mut js = Command::new("node");
    js.current_dir(compat.join("node")).arg("compat_tools.mjs");
    for mut sdk in [py, js] {
        let output = sdk.arg(&base).arg(&target).output().await.unwrap();
        assert!(
            output.status.success(),
            "SDK compat script failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
