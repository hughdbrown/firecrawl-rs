//! Repository automation for ferrocrawl.
//!
//! Commands:
//! - `fetch-spec [--update]`: download the upstream Firecrawl OpenAPI specs and docs pages into
//!   the git-ignored `spec/raw/`, derive the committed stripped contracts, and report drift.
//! - `parity [--check]`: generate `docs/PARITY.md` from the pinned contracts and `parity.toml`.
//! - `deps`: enforce the internal crate dependency diagram.
//! - `doctor-build`: report optional build accelerators (clang, lld, sccache).
//! - `gen-doc-fixtures [--native-images]`: write the generated document corpus for
//!   `fc-docparse` into `fixtures/docs/`.

mod contract;
mod deps;
mod doc_fixtures;
mod parity;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = workspace_root()?;
    let flag = |name: &str| args.iter().any(|a| a == name);
    match args.first().map(String::as_str) {
        Some("fetch-spec") => contract::fetch_spec(&root, flag("--update")),
        Some("parity") => parity::run(&root, flag("--check")),
        Some("deps") => deps::run(&root),
        Some("doctor-build") => doctor_build(),
        Some("gen-doc-fixtures") => doc_fixtures::run(&root, flag("--native-images")),
        _ => bail!(
            "usage: cargo xtask <fetch-spec [--update] | parity [--check] | deps | doctor-build | gen-doc-fixtures [--native-images]>"
        ),
    }
}

fn workspace_root() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .context("xtask manifest has no parent directory")
}

fn doctor_build() -> Result<()> {
    for tool in [
        "clang",
        "lld",
        "ld64.lld",
        "mold",
        "sccache",
        "cargo-nextest",
        "cargo-deny",
    ] {
        let found = std::process::Command::new("which")
            .arg(tool)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        println!(
            "{tool:<14} {}",
            if found { "found" } else { "missing (optional)" }
        );
    }
    match std::env::var("RUSTC_WRAPPER") {
        Ok(w) => println!("RUSTC_WRAPPER  {w}"),
        Err(_) => println!("RUSTC_WRAPPER  unset (set RUSTC_WRAPPER=sccache to enable caching)"),
    }
    Ok(())
}
