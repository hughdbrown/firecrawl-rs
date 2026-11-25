//! `ferrocrawl service` end to end: the real binary, with a temporary home and random ports.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::io::{BufRead as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use fc_testkit::test_config;
use serde_json::Value;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A home directory with a configuration on random ports. Stops the service when dropped.
struct Home {
    dir: tempfile::TempDir,
    port: u16,
    /// launchd knows one set of jobs per login session, whatever `HOME` says, so every test uses
    /// a label of its own and never touches the real service's job.
    label: String,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.run(&["service", "stop", "--force", "--timeout", "10"]);
    }
}

impl Home {
    fn new() -> Self {
        Self::with(|config| {
            // Relative on purpose: they resolve against the configuration file's directory.
            config.storage.database_url = "sqlite://./mine/ferrocrawl.db".into();
            config.storage.blob_dir = "./mine/blobs".into();
        })
    }

    fn with(change: impl FnOnce(&mut fc_core::config::Config)) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let mut config = test_config(&[]);
        config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
        config.server.admin_bind = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        config.server.public_base_url = format!("http://127.0.0.1:{port}");
        change(&mut config);
        let label = format!("dev.ferrocrawl.test-{}-{n}", std::process::id());
        let home = Self { dir, port, label };
        let path = home.config();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = toml::Table::try_from(&config).unwrap();
        // Storage the test didn't choose is left out, as in a file a user writes.
        if config.storage == fc_core::config::Config::default().storage {
            file.remove("storage");
            file.remove("browser");
        }
        std::fs::write(&path, toml::to_string(&file).unwrap()).unwrap();
        home
    }

    /// The per-user data directory, canonical, as the service reports it.
    fn state_dir(&self) -> PathBuf {
        let home = self.dir.path().canonicalize().unwrap();
        home.join(".local/share/ferrocrawl")
    }

    /// The per-user configuration file.
    fn config(&self) -> PathBuf {
        let home = self.dir.path().canonicalize().unwrap();
        home.join(".config/ferrocrawl/ferrocrawl.toml")
    }

    fn log(&self) -> PathBuf {
        self.state_dir().join("logs/ferrocrawl.log")
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"));
        // Run from a directory holding a tempting ./ferrocrawl.toml, which must be ignored.
        let cwd = self.dir.path().join("elsewhere");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("ferrocrawl.toml"), "not toml [").unwrap();
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.dir.path())
            .env_remove("FERROCRAWL_CONFIG")
            .env_remove("FERROCRAWL_LOG")
            .env_remove("FERROCRAWL_API_URL")
            .env_remove("FERROCRAWL_API_KEY")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null());
        if args.contains(&"service") {
            command.args(["--label", &self.label]);
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", text_of(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    fn status(&self) -> Value {
        serde_json::from_slice(&self.run(&["service", "status", "--json"]).stdout).unwrap()
    }

    fn pid(&self) -> u64 {
        self.status()["pid"].as_u64().unwrap()
    }

    fn answers(&self) -> bool {
        fc_service::get(
            format!("127.0.0.1:{}", self.port).parse().unwrap(),
            "/livez",
            Duration::from_secs(2),
        )
        .is_ok_and(|r| r.status == 200)
    }
}

fn text_of(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn signal(pid: u64, name: &str) {
    assert!(
        Command::new("kill")
            .args([name, &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn start_status_restart_stop() {
    let home = Home::new();
    let output = home.run(&["service", "status"]);
    assert_eq!(output.status.code(), Some(3), "{}", text_of(&output));
    assert!(text_of(&output).contains("ferrocrawl is stopped"));
    assert!(!home.answers());

    assert!(home.ok(&["service", "start"]).contains("started (pid"));
    assert!(home.answers());
    let status = home.status();
    assert_eq!(status["state"], "running", "{status}");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["url"], home.url());
    assert_eq!(status["config"], home.config().display().to_string());
    assert_eq!(status["jobs"]["running"], 0);
    assert_eq!(status["jobs"]["queued"], 0);
    assert_eq!(status["checks"]["readyz"], true);
    assert_eq!(status["auth"], false);
    assert_eq!(status["restartNeeded"], false);
    // Relative storage paths resolve next to the configuration, not in the caller's directory.
    assert!(
        home.config()
            .with_file_name("mine")
            .join("ferrocrawl.db")
            .exists()
    );
    assert!(!home.state_dir().join("ferrocrawl.db").exists());
    for (path, mode) in [(home.state_dir(), 0o700), (home.log(), 0o600)] {
        let actual = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual, mode, "{}", path.display());
    }

    // Starting again changes nothing.
    let pid = home.pid();
    assert!(home.ok(&["service", "start"]).contains("already running"));
    assert_eq!(home.pid(), pid);

    assert!(home.ok(&["service", "restart"]).contains("started"));
    assert_ne!(home.pid(), pid);
    assert!(home.answers());

    assert!(home.ok(&["service", "stop"]).contains("stopped (pid"));
    assert!(!home.answers());
    assert_eq!(home.status()["state"], "stopped");
    assert_eq!(home.status()["stale"], false);
    assert!(!home.state_dir().join("service.json").exists());
    assert!(home.ok(&["service", "stop"]).contains("not running"));
    assert!(
        home.ok(&["service", "logs"])
            .contains("listening on http://127.0.0.1:")
    );
}

#[test]
fn sigterm_and_sigint_both_stop_serve_gracefully() {
    for name in ["-TERM", "-INT"] {
        let home = Home::new();
        let mut child = home
            .command(&["--config", home.config().to_str().unwrap(), "serve"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        eventually("serve answers", || home.answers());
        signal(u64::from(child.id()), name);
        let mut status = None;
        eventually("serve exits", || {
            status = child.try_wait().unwrap();
            status.is_some()
        });
        assert!(status.unwrap().success(), "{name}: {status:?}");
    }
}

#[test]
fn a_crash_is_detected_and_the_next_start_recovers() {
    let home = Home::new();
    home.ok(&["service", "start"]);
    let pid = home.pid();
    signal(pid, "-KILL");
    eventually("the crash is noticed", || {
        home.status()["state"] == "stopped"
    });
    let status = home.status();
    assert_eq!(status["stale"], true);
    assert!(
        status["problem"]
            .as_str()
            .unwrap()
            .contains("did not stop cleanly")
    );
    home.ok(&["service", "start"]);
    assert_eq!(home.status()["state"], "running");
    assert_eq!(home.status()["stale"], false);
    assert_ne!(home.pid(), pid);
}

#[test]
fn a_taken_port_is_explained_and_its_owner_is_left_alone() {
    let home = Home::new();
    let _other = std::net::TcpListener::bind(("127.0.0.1", home.port)).unwrap();
    let output = home.run(&["service", "start"]);
    assert!(!output.status.success());
    let message = text_of(&output);
    assert!(
        message.contains("already in use by another program") && message.contains("server.bind"),
        "{message}"
    );
    assert_eq!(home.status()["state"], "stopped");
}

#[test]
fn concurrent_starts_make_one_instance() {
    let home = Home::new();
    // macOS marks a new pipe close-on-exec in a second step. A command forked by another thread
    // in between inherits the pipe and hands it to the service it starts, so the pipe never
    // closes and its reader waits forever. Forking takes turns; the commands still run together.
    let forking = std::sync::Mutex::new(());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut command = home.command(&["service", "start"]);
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                let child = {
                    let _turn = forking.lock().unwrap();
                    command.spawn().unwrap()
                };
                let output = child.wait_with_output().unwrap();
                let message = text_of(&output);
                // A loser that checks the ports while the winner holds them may say so instead.
                assert!(
                    output.status.success() || message.contains("already in use"),
                    "{message}"
                );
            });
        }
    });
    assert_eq!(home.status()["state"], "running");
    let pid = home.pid();
    assert!(home.ok(&["service", "stop"]).contains(&pid.to_string()));
    assert!(!home.answers(), "a second instance survived");
}

#[test]
fn a_broken_configuration_blocks_start_and_restart_but_never_status_or_stop() {
    let home = Home::new();
    home.ok(&["service", "start"]);
    let pid = home.pid();
    std::fs::write(home.config(), "[server]\nbind = \"0.0.0.0:80\"\n").unwrap();
    assert_eq!(home.status()["state"], "running");
    assert_eq!(home.status()["restartNeeded"], true);
    let output = home.run(&["service", "restart"]);
    assert!(!output.status.success());
    assert!(
        text_of(&output).contains("security.profile"),
        "{}",
        text_of(&output)
    );
    assert_eq!(
        home.pid(),
        pid,
        "a refused restart must not stop the service"
    );
    home.ok(&["service", "stop"]);
    assert!(!home.run(&["service", "start"]).status.success());
}

#[test]
fn an_explicit_configuration_is_used_and_remembered_by_restart() {
    let home = Home::new();
    let other = home.dir.path().join("other.toml");
    let port = free_port();
    let mut config: fc_core::config::Config =
        toml::from_str(&std::fs::read_to_string(home.config()).unwrap()).unwrap();
    config.server.bind = format!("127.0.0.1:{port}").parse().unwrap();
    std::fs::write(&other, toml::to_string(&config).unwrap()).unwrap();
    let other = other.canonicalize().unwrap();
    home.ok(&["--config", other.to_str().unwrap(), "service", "start"]);
    assert_eq!(home.status()["config"], other.display().to_string());
    let output = home.run(&[
        "service",
        "start",
        "--config",
        home.config().to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(
        text_of(&output).contains("already running with"),
        "{}",
        text_of(&output)
    );
    home.ok(&["service", "restart"]);
    assert_eq!(home.status()["config"], other.display().to_string());
    home.ok(&[
        "service",
        "restart",
        "--config",
        home.config().to_str().unwrap(),
    ]);
    assert_eq!(home.status()["config"], home.config().display().to_string());
}

#[test]
fn the_log_rotates_while_the_service_runs() {
    let home = Home::with(|config| {
        config.log.max_bytes = 10;
        config.log.max_files = 2;
    });
    home.ok(&["service", "start"]);
    // "listening on ..." already exceeds the limit, so the next check rotates.
    let mut rotated = home.log().into_os_string();
    rotated.push(".1");
    let rotated = Path::new(&rotated);
    eventually("the log is rotated", || {
        rotated.exists() && home.log().exists()
    });
    assert!(
        std::fs::read_to_string(rotated)
            .unwrap()
            .contains("listening on")
    );
    assert!(home.answers());
}

#[test]
fn a_first_start_without_a_configuration_creates_one() {
    let home = Home::new();
    std::fs::remove_file(home.config()).unwrap();
    // Not started for real: the generated configuration uses the default ports.
    let output = home
        .command(&["service", "start"])
        .env("FERROCRAWL_SERVER__BIND", "127.0.0.1:0")
        .output()
        .unwrap();
    assert!(
        text_of(&output).contains("fixed port"),
        "{}",
        text_of(&output)
    );
    let config: fc_core::config::Config =
        toml::from_str(&std::fs::read_to_string(home.config()).unwrap()).unwrap();
    config.validate().unwrap();
    let mode = std::fs::metadata(home.config())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// What the user wants it for: an agent's MCP server and the command line, as clients of the one
/// running service, sharing the per-user database the service uses by default.
#[test]
fn agents_and_the_command_line_use_the_running_service() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let site = runtime.block_on(fc_testkit::FixtureServer::start(axum::Router::new().route(
        "/a",
        axum::routing::get(|| async {
            axum::response::Html("<html><body><main><h1>Ferrets</h1><p>Ferrets enjoy tunnels.</p></main></body></html>")
        }),
    )));
    let home = Home::with(|config| {
        config.fetch.allowed_ports.push(site.port());
    });
    home.ok(&["service", "start"]);
    // Nothing said where to keep data, so it is where the CLI and `ferrocrawl mcp` keep theirs.
    assert!(home.state_dir().join("ferrocrawl.db").exists());
    assert!(!home.config().with_file_name("data").exists());

    let page = site.url("/a").to_string();
    let scraped = home.ok(&["--api-url", &home.url(), "scrape", &page]);
    assert!(scraped.contains("Ferrets enjoy tunnels"), "{scraped}");
    assert_eq!(site.hits("/a"), 1);

    // The command the menu bar app hands to agents: `ferrocrawl mcp --api-url <service>`.
    let mut mcp = home
        .command(&["mcp", "--api-url", &home.url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = std::io::BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut call = |id: u64, method: &str, params: Value| -> Value {
        let message =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{message}").unwrap();
        loop {
            let line = lines.next().expect("the MCP server closed stdout").unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    };
    let hello = call(
        1,
        "initialize",
        serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
    );
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18", "{hello}");
    let scraped = call(
        2,
        "tools/call",
        serde_json::json!({"name": "firecrawl_scrape",
            "arguments": {"url": page, "formats": ["markdown"]}}),
    );
    assert!(
        scraped.to_string().contains("Ferrets enjoy tunnels"),
        "{scraped}"
    );
    assert_ne!(scraped["result"]["isError"], true, "{scraped}");
    drop(stdin);
    assert!(mcp.wait().unwrap().success());

    // With the service stopped, the same client says that nothing answers.
    home.ok(&["service", "stop"]);
    let output = home.run(&["--api-url", &home.url(), "scrape", &page]);
    assert!(!output.status.success(), "{}", text_of(&output));
}

#[cfg(target_os = "macos")]
#[test]
fn enable_and_disable_write_and_remove_the_login_item_only() {
    let home = Home::new();
    let plist = home
        .dir
        .path()
        .join(format!("Library/LaunchAgents/{}.plist", home.label));
    home.ok(&["service", "enable"]);
    let text = std::fs::read_to_string(&plist).unwrap();
    assert!(text.contains(&home.label) && text.contains("--launchd"));
    assert!(!home.answers(), "enable must not start the service");
    assert_eq!(home.status()["startAtLogin"], true);
    assert!(home.ok(&["service", "disable"]).contains("no longer"));
    assert!(!plist.exists());
    assert_eq!(home.status()["startAtLogin"], false);
    let mut home = home;
    home.label = "../x.y".into();
    let bad = home.run(&["service", "enable"]);
    assert!(!bad.status.success() && text_of(&bad).contains("not a valid launchd label"));
}

/// Unloads a test job from this login session's launchd, whatever the test did.
#[cfg(target_os = "macos")]
struct Loaded(String);

#[cfg(target_os = "macos")]
impl Loaded {
    fn target(&self) -> String {
        let uid = Command::new("id").arg("-u").output().unwrap().stdout;
        format!("gui/{}/{}", String::from_utf8_lossy(&uid).trim(), self.0)
    }

    fn is_loaded(&self) -> bool {
        let print = Command::new("/bin/launchctl")
            .args(["print", &self.target()])
            .output()
            .unwrap();
        print.status.success()
    }
}

#[cfg(target_os = "macos")]
impl Drop for Loaded {
    fn drop(&mut self) {
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &self.target()])
            .output();
    }
}

/// The real launchd. Gated, because it loads a job into this login session:
/// `FERROCRAWL_LAUNCHD_TESTS=1 cargo nextest run -p ferrocrawl --run-ignored only -E 'test(launchd)'`.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "loads a launchd job: set FERROCRAWL_LAUNCHD_TESTS=1 and pass --run-ignored"]
fn launchd_runs_the_enabled_service_and_restarts_it_after_a_crash() {
    assert!(
        std::env::var_os("FERROCRAWL_LAUNCHD_TESTS").is_some(),
        "set FERROCRAWL_LAUNCHD_TESTS=1 to run the launchd tests"
    );
    let home = Home::new();
    let job = Loaded(home.label.clone());
    home.ok(&["service", "enable"]);
    assert!(!job.is_loaded(), "enable must not load the job");
    home.ok(&["service", "start"]);
    let status = home.status();
    assert_eq!(status["state"], "running", "{status}");
    assert_eq!(status["launchd"], true, "{status}");
    assert!(job.is_loaded() && home.answers());

    // launchd waits out its throttle interval (30 s since the start) before it restarts a job.
    let pid = home.pid();
    signal(pid, "-KILL");
    let deadline = Instant::now() + Duration::from_secs(90);
    while !(home.answers() && home.status()["pid"].as_u64().is_some_and(|p| p != pid)) {
        assert!(Instant::now() < deadline, "launchd did not restart it");
        std::thread::sleep(Duration::from_millis(500));
    }

    // A clean stop is not a crash: it stays stopped, and loaded for the next login.
    home.ok(&["service", "stop"]);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(home.status()["state"], "stopped");
    assert!(job.is_loaded() && !home.answers());
    // Started again by launchd, then disabled while running: it runs on, unloaded once stopped.
    home.ok(&["service", "start"]);
    assert_eq!(home.status()["launchd"], true);
    home.ok(&["service", "disable"]);
    assert!(home.answers(), "disable must not stop the service");
    home.ok(&["service", "stop"]);
    assert!(!job.is_loaded() && !home.answers());
}

#[cfg(not(target_os = "macos"))]
#[test]
fn login_items_are_macos_only() {
    let home = Home::new();
    let output = home.run(&["service", "enable"]);
    assert!(!output.status.success());
    assert!(
        text_of(&output).contains("macOS only"),
        "{}",
        text_of(&output)
    );
}
