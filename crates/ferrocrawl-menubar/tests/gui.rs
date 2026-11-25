//! The real app, without a person looking at it: `--self-test` creates the status item, opens
//! the settings window and reports what the menu and the page show.
//!
//! Gated, because it needs a macOS login session with a window server:
//! `FERROCRAWL_GUI_TESTS=1 cargo nextest run -p ferrocrawl-menubar --run-ignored only`.
#![cfg(target_os = "macos")]
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::process::{Command, Stdio};

use serde_json::Value;

/// Run the app's self-test in a home of its own, with `config` as the per-user configuration.
fn self_test(config: &str) -> Value {
    assert!(
        std::env::var_os("FERROCRAWL_GUI_TESTS").is_some(),
        "set FERROCRAWL_GUI_TESTS=1 to run the menu bar app's GUI tests"
    );
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".config/ferrocrawl/ferrocrawl.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, config).unwrap();
    let output = Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl-menubar"))
        .args(["--self-test", "--ferrocrawl", "/nonexistent/ferrocrawl"])
        // launchd knows one set of jobs per login session: never the real service's label.
        .args(["--label", "dev.ferrocrawl.test-gui"])
        .env("HOME", home.path())
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("FERROCRAWL_CONFIG")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    let report = serde_json::from_slice(&output.stdout);
    assert!(report.is_ok(), "{report:?}: {said}");
    report.unwrap()
}

fn menu(report: &Value) -> Vec<&str> {
    report["menu"]
        .as_array()
        .unwrap()
        .iter()
        .map(|text| text.as_str().unwrap())
        .collect()
}

#[test]
#[ignore = "needs a window server: set FERROCRAWL_GUI_TESTS=1 and pass --run-ignored"]
fn the_status_item_and_the_settings_window_show_the_service() {
    let report = self_test(
        "[server]\nbind = \"127.0.0.1:4802\"\npublic_base_url = \"http://127.0.0.1:4802\"\n\
         api_keys = [{ principal = \"me\", key_sha256 = \"00\" }]\n",
    );
    assert_eq!(report["statusItem"], true, "{report}");
    let menu = menu(&report);
    for text in [
        "Ferrocrawl: stopped",
        "http://127.0.0.1:4802 (API key required)",
        "Start",
        "Copy “claude mcp add” Command",
        "Settings…",
        "Config: ~/.config/ferrocrawl/ferrocrawl.toml",
        "Start Service at Login",
        "Quit Menu",
    ] {
        assert!(menu.contains(&text), "{text}: {menu:?}");
    }
    // The page was served, its script ran under the content security policy, asked for the
    // settings and rendered them.
    let page = &report["settings"];
    assert_eq!(page["bind"], "127.0.0.1:4802", "{report}");
    assert_eq!(page["settingsShown"], true);
    assert_eq!(page["saveEnabled"], true);
    // One box per group of options, and one for the API keys.
    let groups = ferrocrawl_menubar::fields::GROUPS.len() + 1;
    assert_eq!(page["groups"], groups, "{report}");
    assert!(
        page["path"]
            .as_str()
            .unwrap()
            .ends_with("/.config/ferrocrawl/ferrocrawl.toml")
    );
}

#[test]
#[ignore = "needs a window server: set FERROCRAWL_GUI_TESTS=1 and pass --run-ignored"]
fn a_broken_configuration_is_shown_and_cannot_be_saved_over() {
    let report = self_test("[server\n");
    assert_eq!(report["statusItem"], true, "{report}");
    let menu = menu(&report);
    for text in [
        "The config file has a mistake: open Settings…",
        "API URL unknown",
    ] {
        assert!(menu.contains(&text), "{text}: {menu:?}");
    }
    assert_eq!(report["settings"]["saveEnabled"], false, "{report}");
    assert_eq!(report["settings"]["groups"], 0, "{report}");
}
