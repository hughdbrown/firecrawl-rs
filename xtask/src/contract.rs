//! Spec pinning from an immutable, revision-addressed source (`PROMPT.md` §1.3, §2.0).
//!
//! The Firecrawl docs repository carries no license, so raw bytes are never committed. Instead
//! `spec/pins.toml` (committed) records the docs-repo commit SHA and the SHA-256 of every pinned
//! file. `fetch-spec` downloads each file from `raw.githubusercontent.com/<repo>/<sha>/<path>`
//! (immutable) into the git-ignored `spec/raw/` and verifies its hash. The mutable
//! `docs.firecrawl.dev` site is never used for pinned bytes; `--update` only *discovers* a newer
//! revision through the GitHub API, writes a drift report, and re-pins.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

const REPOSITORY: &str = "firecrawl/firecrawl-docs";

/// Files pinned from the docs repository: (local name, repository path).
const FILES: &[(&str, &str)] = &[
    ("v2-openapi.json", "api-reference/v2-openapi.json"),
    ("v1-openapi.json", "api-reference/v1-openapi.json"),
    (
        "webhooks-openapi.json",
        "api-reference/webhooks-openapi.json",
    ),
    ("errors.mdx", "api-reference/errors.mdx"),
    ("webhooks-overview.mdx", "webhooks/overview.mdx"),
    ("webhooks-events.mdx", "webhooks/events.mdx"),
    ("webhooks-security.mdx", "webhooks/security.mdx"),
    ("features-scrape.mdx", "features/scrape.mdx"),
    ("features-crawl.mdx", "features/crawl.mdx"),
    ("features-map.mdx", "features/map.mdx"),
    ("features-batch-scrape.mdx", "features/batch-scrape.mdx"),
    ("features-search.mdx", "features/search.mdx"),
    (
        "features-change-tracking.mdx",
        "features/change-tracking.mdx",
    ),
    ("features-interact.mdx", "features/interact.mdx"),
    ("features-agent.mdx", "features/agent.mdx"),
    ("features-monitoring.mdx", "features/monitoring.mdx"),
    ("features-parse.mdx", "features/parse.mdx"),
    ("features-proxies.mdx", "features/proxies.mdx"),
    ("features-pii-redaction.mdx", "features/pii-redaction.mdx"),
    ("features-lockdown.mdx", "features/lockdown.mdx"),
    (
        "features-threat-protection.mdx",
        "features/threat-protection.mdx",
    ),
];

/// Contract files whose operation sets are compared in drift reports.
const SPECS: &[&str] = &["v2-openapi.json", "v1-openapi.json"];

#[derive(Debug, Serialize, Deserialize)]
struct Pins {
    repository: String,
    revision: String,
    retrieved: String,
    #[serde(rename = "file")]
    files: Vec<PinnedFile>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PinnedFile {
    name: String,
    path: String,
    sha256: String,
}

fn raw_url(repository: &str, revision: &str, path: &str) -> String {
    format!("https://raw.githubusercontent.com/{repository}/{revision}/{path}")
}

pub fn fetch_spec(root: &Path, update: bool) -> Result<()> {
    let spec_dir = root.join("spec");
    let raw_dir = spec_dir.join("raw");
    fs::create_dir_all(&raw_dir).context("creating spec/raw")?;
    let pins_path = spec_dir.join("pins.toml");
    if update {
        return update_pins(root, &pins_path, &raw_dir);
    }
    let text = fs::read_to_string(&pins_path).with_context(|| {
        format!(
            "reading {} (bootstrap with `cargo xtask fetch-spec --update`)",
            pins_path.display()
        )
    })?;
    let pins: Pins = toml::from_str(&text).context("parsing spec/pins.toml")?;
    for file in &pins.files {
        let dest = raw_dir.join(&file.name);
        if dest.exists() && sha256_hex(&fs::read(&dest)?) == file.sha256 {
            continue;
        }
        let url = raw_url(&pins.repository, &pins.revision, &file.path);
        download(&url, &dest)
            .with_context(|| format!("immutable source unreachable for {}: {url}", file.name))?;
        let actual = sha256_hex(&fs::read(&dest)?);
        if actual != file.sha256 {
            bail!(
                "{} from {url} has SHA-256 {actual}, but spec/pins.toml pins {}",
                file.name,
                file.sha256
            );
        }
    }
    println!(
        "fetch-spec: {} files verified at {}@{}",
        pins.files.len(),
        pins.repository,
        &pins.revision[..12.min(pins.revision.len())]
    );
    Ok(())
}

fn update_pins(root: &Path, pins_path: &Path, raw_dir: &Path) -> Result<()> {
    let revision = latest_revision()?;
    let tmp = raw_dir.join(".incoming");
    fs::create_dir_all(&tmp)?;
    let mut files = Vec::new();
    for (name, path) in FILES {
        let dest = tmp.join(name);
        download(&raw_url(REPOSITORY, &revision, path), &dest)?;
        files.push(PinnedFile {
            name: (*name).to_string(),
            path: (*path).to_string(),
            sha256: sha256_hex(&fs::read(&dest)?),
        });
    }
    let date = today()?;
    let mut drift =
        format!("# Drift report ({date})\n\nNew revision: `{REPOSITORY}@{revision}`\n\n");
    for spec in SPECS {
        let fresh: Value = serde_json::from_slice(&fs::read(tmp.join(spec))?)?;
        let previous = raw_dir.join(spec);
        if previous.exists() {
            let old: Value = serde_json::from_slice(&fs::read(&previous)?)?;
            let diff = operation_diff(&old, &fresh);
            if diff.is_empty() {
                let _ = writeln!(drift, "- `{spec}`: no operation-level changes");
            } else {
                let _ = writeln!(drift, "- `{spec}`:");
                for line in diff {
                    let _ = writeln!(drift, "  - {line}");
                }
            }
        } else {
            let _ = writeln!(
                drift,
                "- `{spec}`: first pin ({} operations)",
                operations(&fresh).len()
            );
        }
    }
    for file in &files {
        fs::rename(tmp.join(&file.name), raw_dir.join(&file.name))?;
    }
    fs::remove_dir_all(&tmp).ok();
    let pins = Pins {
        repository: REPOSITORY.into(),
        revision,
        retrieved: date,
        files,
    };
    let header = "# Pinned upstream contract sources (PROMPT.md §2.0).\n\
                  # Bytes are fetched from raw.githubusercontent.com/<repository>/<revision>/<path>\n\
                  # and verified against sha256. Re-pin only with `cargo xtask fetch-spec --update`.\n\n";
    fs::write(
        pins_path,
        format!("{header}{}", toml::to_string_pretty(&pins)?),
    )?;
    fs::write(root.join("spec/SOURCES.md"), sources_markdown(&pins))?;
    fs::write(root.join("spec/DRIFT.md"), drift.clone())?;
    print!("{drift}");
    Ok(())
}

fn sources_markdown(pins: &Pins) -> String {
    let mut md = format!(
        "# Pinned upstream sources\n\n\
         Generated by `cargo xtask fetch-spec --update`; the machine-readable pin is\n\
         `spec/pins.toml`.\n\n\
         - Repository: `{}` (no license, so raw files are **not** committed)\n\
         - Revision: `{}` (immutable; bytes are fetched from raw.githubusercontent.com at this SHA)\n\
         - Retrieved: {}\n\
         - Raw files land in the git-ignored `spec/raw/`. Run `cargo xtask fetch-spec` (or\n\
           `just spec`) to download and verify them.\n\n\
         | Local file | Repository path | SHA-256 |\n|---|---|---|\n",
        pins.repository, pins.revision, pins.retrieved
    );
    for f in &pins.files {
        let _ = writeln!(md, "| `{}` | `{}` | `{}` |", f.name, f.path, f.sha256);
    }
    md
}

fn latest_revision() -> Result<String> {
    let output = Command::new("curl")
        .args(["-sSfL", "-m", "30", "-A", "ferrocrawl-xtask/0.1"])
        .arg(format!(
            "https://api.github.com/repos/{REPOSITORY}/commits?per_page=1"
        ))
        .output()
        .context("running curl for the GitHub commits API")?;
    if !output.status.success() {
        // curl's stderr names the cause (HTTP status vs timeout vs DNS failure), so a failed
        // --update is diagnosable from CI logs; unauthenticated API calls are rate-limited.
        bail!(
            "could not query the latest {REPOSITORY} revision ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let commits: Value = serde_json::from_slice(&output.stdout)?;
    commits
        .get(0)
        .and_then(|c| c.get("sha"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .context("GitHub commits API returned no SHA")
}

fn download(url: &str, dest: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args(["-sSfL", "-m", "60", "-A", "ferrocrawl-xtask/0.1", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .context("running curl")?;
    if !status.success() {
        bail!("download failed for {url}");
    }
    Ok(())
}

/// Operation-level differences between two specs (added/removed `METHOD path`).
fn operation_diff(old: &Value, fresh: &Value) -> Vec<String> {
    let a = operations(old);
    let b = operations(fresh);
    let mut out: Vec<String> = b.difference(&a).map(|op| format!("added: {op}")).collect();
    out.extend(a.difference(&b).map(|op| format!("removed: {op}")));
    out
}

fn operations(spec: &Value) -> BTreeSet<String> {
    let mut ops = BTreeSet::new();
    if let Some(paths) = spec.get("paths").and_then(Value::as_object) {
        for (path, item) in paths {
            if let Some(methods) = item.as_object() {
                for method in methods.keys() {
                    if matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                        ops.insert(format!("{} {path}", method.to_uppercase()));
                    }
                }
            }
        }
    }
    ops
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn today() -> Result<String> {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    time::OffsetDateTime::now_utc()
        .format(&format)
        .context("formatting date")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn operation_diff_reports_added_and_removed() {
        let old = json!({"paths": {"/a": {"get": {}}, "/b": {"post": {}}}});
        let new = json!({"paths": {"/a": {"get": {}, "delete": {}}}});
        let diff = operation_diff(&old, &new);
        assert_eq!(
            diff,
            vec![
                "added: DELETE /a".to_string(),
                "removed: POST /b".to_string()
            ]
        );
    }

    #[test]
    fn raw_url_is_revision_addressed() {
        assert_eq!(
            raw_url("o/r", "abc123", "api-reference/v2-openapi.json"),
            "https://raw.githubusercontent.com/o/r/abc123/api-reference/v2-openapi.json"
        );
    }
}
