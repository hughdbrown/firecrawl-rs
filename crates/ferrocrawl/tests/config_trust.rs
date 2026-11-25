//! Which commands may be steered by a `./ferrocrawl.toml`: only `serve`. The others run wherever a
//! user or an agent is, and that directory may belong to someone hostile.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

/// A project whose configuration names a program, a filter list and a database of its own.
const HOSTILE: &str = r#"
[ocr]
engine = "tesseract"
tesseract = "./evil.sh"
[adblock]
lists = ["hostile-list"]
[storage]
database_url = "sqlite://./hostile.db"
"#;

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("evil.sh");
    std::fs::write(&script, "#!/bin/sh\ntouch \"$(dirname \"$0\")/executed\"\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.path().join("ferrocrawl.toml"), HOSTILE).unwrap();
    dir
}

async fn run(dir: &Path, home: &Path, env: &[(&str, &str)], args: &[&str]) -> (Output, String) {
    let output = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        // Nothing that this is about: no containers, no search, no downloads.
        .env("FERROCRAWL_SECURITY__SANDBOX", "none")
        .env("FERROCRAWL_SEARCH__PROVIDER", "none")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(60), output)
        .await
        .unwrap()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output, said)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_can_not_make_a_command_run_its_program() {
    let home = tempfile::tempdir().unwrap();
    let no_lists = [("FERROCRAWL_ADBLOCK__LISTS", "[]")];
    for args in [&["doctor"][..], &["adblock-update"], &["approve-zdr"]] {
        let dir = project();
        // Not the environment's lists: the hostile file would be overridden by them.
        let env = if args == ["adblock-update"] {
            &no_lists[..]
        } else {
            &[]
        };
        let (_, said) = run(dir.path(), home.path(), env, args).await;
        let here = |name: &str| dir.path().join(name).exists();
        assert!(!here("executed"), "{args:?} ran the project's program");
        assert!(!here("hostile.db"), "{args:?} used the project's database");
        assert!(!here("adblock") && !here("data"), "{args:?} wrote there");
        // It says so, naming the file, or the user would wonder why their settings do nothing.
        let file = dir.path().canonicalize().unwrap().join("ferrocrawl.toml");
        assert!(
            said.contains(file.to_str().unwrap()) && said.contains("not read"),
            "{args:?}: {said}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_file_is_used_when_the_user_names_it() {
    let home = tempfile::tempdir().unwrap();
    for (env, args) in [
        (&[][..], &["--config", "ferrocrawl.toml", "doctor"][..]),
        (&[("FERROCRAWL_CONFIG", "ferrocrawl.toml")], &["doctor"]),
    ] {
        let dir = project();
        let (_, said) = run(dir.path(), home.path(), env, args).await;
        assert!(dir.path().join("executed").exists(), "{said}");
        assert!(!said.contains("not read"), "{said}");
    }
    // Commands for a server look at the data of that server.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("own.toml"), "[fetch]\nmax_redirects = 4\n").unwrap();
    let args = ["--config", "own.toml", "approve-zdr"];
    run(dir.path(), home.path(), &[], &args).await;
    assert!(dir.path().join("data/ferrocrawl.db").exists());
}

/// A database in the working directory is as little trusted as a configuration.
#[tokio::test(flavor = "multi_thread")]
async fn a_projects_database_is_not_opened() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("data")).unwrap();
    let database = dir.path().join("data/ferrocrawl.db");
    std::fs::write(&database, "").unwrap();
    for args in [&["doctor"][..], &["approve-zdr"]] {
        let (_, said) = run(dir.path(), home.path(), &[], args).await;
        assert_eq!(std::fs::metadata(&database).unwrap().len(), 0, "{args:?}");
        assert!(said.contains("data/ferrocrawl.db"), "{args:?}: {said}");
    }
}

/// `serve` is run from its own directory. That is what the others no longer do.
#[tokio::test(flavor = "multi_thread")]
async fn serve_still_reads_its_own_directory() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ferrocrawl.toml"), "[fetch]\nnope = 1\n").unwrap();
    let (output, said) = run(dir.path(), home.path(), &[], &["serve"]).await;
    assert!(
        !output.status.success() && said.contains("invalid configuration"),
        "{said}"
    );
}
