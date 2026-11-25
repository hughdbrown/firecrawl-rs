//! Enforce the internal crate dependency diagram documented in `docs/DESIGN.md`.
//!
//! Each crate lists the internal crates it may depend on (normal and dev dependencies alike,
//! except that any crate may dev-depend on `fc-testkit` and, to build requests and check wire
//! output in tests, on `fc-wire`). Any other internal edge fails.

use std::collections::BTreeMap;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// Allowed internal dependencies per crate. Layers flow downward only.
const ALLOWED: &[(&str, &[&str])] = &[
    ("fc-core", &[]),
    ("fc-wire", &["fc-core"]),
    ("fc-pii", &["fc-core"]),
    ("fc-policy", &["fc-core"]),
    ("fc-extract", &["fc-core"]),
    ("fc-adblock", &["fc-core"]),
    ("fc-docparse", &["fc-core", "fc-extract"]),
    ("fc-net", &["fc-core", "fc-policy"]),
    ("fc-egress", &["fc-core", "fc-policy", "fc-net"]),
    ("fc-media", &["fc-core", "fc-net"]),
    ("fc-store", &["fc-core"]),
    ("fc-llm", &["fc-core", "fc-net"]),
    (
        "fc-browser",
        &["fc-core", "fc-policy", "fc-adblock", "fc-extract"],
    ),
    (
        "fc-search",
        &["fc-core", "fc-net", "fc-policy", "fc-extract"],
    ),
    (
        "fc-scrape",
        &[
            "fc-core",
            "fc-policy",
            "fc-net",
            "fc-extract",
            "fc-docparse",
            "fc-pii",
            "fc-browser",
            "fc-adblock",
            "fc-media",
            "fc-llm",
            "fc-store",
        ],
    ),
    (
        "fc-crawl",
        &["fc-core", "fc-policy", "fc-net", "fc-extract", "fc-store"],
    ),
    ("fc-index", &["fc-core", "fc-net", "fc-docparse"]),
    ("fc-tools", &["fc-core", "fc-net"]),
    ("fc-jobs", &["fc-core", "fc-net", "fc-store"]),
    (
        "fc-interact",
        &["fc-core", "fc-policy", "fc-browser", "fc-llm", "fc-store"],
    ),
    ("fc-agent", &["fc-core", "fc-llm", "fc-store", "fc-jobs"]),
    ("fc-monitor", &["fc-core", "fc-llm", "fc-store", "fc-jobs"]),
    (
        "fc-server",
        &[
            "fc-core",
            "fc-wire",
            "fc-policy",
            "fc-net",
            "fc-egress",
            "fc-extract",
            "fc-scrape",
            "fc-crawl",
            "fc-search",
            "fc-llm",
            "fc-store",
            "fc-jobs",
            "fc-browser",
            "fc-docparse",
            "fc-index",
            "fc-tools",
            "fc-interact",
            "fc-agent",
            "fc-monitor",
            "fc-media",
            "fc-pii",
            "fc-adblock",
        ],
    ),
    ("fc-mcp", &["fc-core", "fc-wire"]),
    ("fc-service", &["fc-core"]),
    ("ferrocrawl-menubar", &["fc-core", "fc-service"]),
    ("fc-testkit", &["fc-core"]),
];

pub fn run(root: &std::path::Path) -> Result<()> {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed");
    }
    let meta: Value = serde_json::from_slice(&output.stdout)?;
    let allowed: BTreeMap<&str, &[&str]> = ALLOWED.iter().copied().collect();
    let internal: Vec<String> = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect();
    let mut violations = Vec::new();
    for package in meta["packages"].as_array().into_iter().flatten() {
        let Some(name) = package["name"].as_str() else {
            continue;
        };
        if name == "ferrocrawl" || name == "xtask" {
            continue; // the binary composes everything; xtask is tooling
        }
        let Some(permitted) = allowed.get(name) else {
            violations.push(format!("{name}: not listed in xtask deps diagram"));
            continue;
        };
        for dep in package["dependencies"].as_array().into_iter().flatten() {
            let Some(dep_name) = dep["name"].as_str() else {
                continue;
            };
            if !internal.iter().any(|i| i == dep_name) {
                continue;
            }
            let is_dev = dep["kind"].as_str() == Some("dev");
            if is_dev && matches!(dep_name, "fc-testkit" | "fc-wire") {
                continue;
            }
            if !permitted.contains(&dep_name) {
                violations.push(format!("{name} -> {dep_name} is not an allowed edge"));
            }
        }
    }
    if violations.is_empty() {
        println!("deps: dependency diagram OK ({} crates)", allowed.len());
        Ok(())
    } else {
        for v in &violations {
            eprintln!("  {v}");
        }
        bail!("{} dependency-diagram violations", violations.len());
    }
}
