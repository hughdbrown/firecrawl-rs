//! ferrocrawl binary.

use std::process::ExitCode;

fn main() -> ExitCode {
    // Placeholder until the CLI lands (M4: `ferrocrawl scrape`; M5: `serve`). Every
    // subcommand is unknown for now, so fail clearly with a usage error instead of
    // silently exiting 0: `just serve` and `just run <args>` must never report a
    // false success. Real argument dispatch replaces this main entirely.
    let subcommand = std::env::args().nth(1);
    match subcommand.as_deref() {
        Some(cmd) => eprintln!("ferrocrawl: unknown subcommand `{cmd}`: no CLI is implemented yet"),
        None => eprintln!("ferrocrawl: no subcommand given: no CLI is implemented yet"),
    }
    eprintln!("usage: ferrocrawl <SUBCOMMAND> [OPTIONS] (CLI lands in M4, `serve` in M5)");
    ExitCode::FAILURE
}
