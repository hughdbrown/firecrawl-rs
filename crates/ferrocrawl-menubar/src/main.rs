//! `ferrocrawl-menubar`: the macOS menu bar app. Elsewhere it only says so.

#[cfg(target_os = "macos")]
mod shell;

use std::process::ExitCode;

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    shell::main()
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("ferrocrawl-menubar runs on macOS only; use `ferrocrawl service` here");
    ExitCode::FAILURE
}
