//! `ferrocrawl doctor`: check each component and say how to fix what is missing.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use fc_browser::{AutoBackend, BrowserBackend as _};
use fc_core::config::Config;
use fc_search::SearchEngine;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    /// Optional and not configured: reported, never a failure.
    Disabled,
    Failed,
}

struct Check {
    name: &'static str,
    status: Status,
    detail: String,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
    }
}

async fn tool_version(bin: &str, arg: &str) -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(bin).arg(arg).output(),
    )
    .await
    .ok()?
    .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    })
}

/// Each configured search provider, in order of preference.
async fn search_checks(config: &Config) -> Vec<Check> {
    let engine = match fc_net::TargetFetcher::new(config, Arc::new(fc_net::SystemLookup))
        .and_then(|f| SearchEngine::from_config(config, &f, Arc::new(fc_core::SystemClock)))
    {
        Ok(engine) => engine,
        Err(e) => return vec![check("search", Status::Failed, e.message)],
    };
    if engine.providers().is_empty() {
        let hint = "set [search] provider = \"searxng\" and run `just searxng-up`";
        return vec![check("search", Status::Disabled, hint)];
    }
    let has_fallback = engine.providers().len() > 1;
    let mut checks = Vec::new();
    for (i, provider) in engine.providers().iter().enumerate() {
        let name = if i == 0 {
            "search"
        } else {
            "search (fallback)"
        };
        checks.push(match provider.health(&CancellationToken::new()).await {
            Ok(detail) => check(name, Status::Ok, format!("{}: {detail}", provider.name())),
            Err(e) => check(
                name,
                Status::Failed,
                format!(
                    "{} at {}: {}. Run `just searxng-up` or fix [search] searxng_url{}",
                    provider.name(),
                    config.search.searxng_url,
                    e.message,
                    if has_fallback {
                        "; until then only web results work, through the fallback"
                    } else {
                        ""
                    }
                ),
            ),
        });
    }
    checks
}

/// Ask each configured LLM endpoint which models it serves, and report its ZDR status. Nothing
/// is sent but the request for the model list, and no approval is recorded.
async fn llm_checks(config: &Config) -> Vec<Check> {
    if !config.llm.enabled {
        return vec![check(
            "llm",
            Status::Disabled,
            "set [llm] enabled = true and a model to use LLM formats",
        )];
    }
    let reports = match fc_store::Store::open(&config.storage.database_url).await {
        Ok(store) => fc_server::zdr_status(config, &store)
            .await
            .map(|load| load.approvals.reports().to_vec())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let mut checks = Vec::new();
    for endpoint in fc_llm::all_endpoints(&config.llm) {
        let zdr = reports
            .iter()
            .find(|r| r.endpoint.role == endpoint.role)
            .map_or_else(
                || "ZDR status unknown (the database did not open)".to_string(),
                fc_server::describe_zdr,
            );
        let name = match endpoint.role {
            fc_llm::EndpointRole::Default => "llm",
            fc_llm::EndpointRole::Agent(_) => "llm (agent model)",
            fc_llm::EndpointRole::Embeddings => "llm (embeddings)",
        };
        let models =
            fc_llm::list_models(&endpoint, &config.fetch.user_agent, Duration::from_secs(10)).await;
        checks.push(match models {
            // Ollama lists untagged names with their default tag.
            Ok(models)
                if models.iter().any(|m| {
                    m.strip_suffix(":latest").unwrap_or(m)
                        == endpoint
                            .model
                            .strip_suffix(":latest")
                            .unwrap_or(&endpoint.model)
                }) =>
            {
                check(name, Status::Ok, format!("serving. {zdr}"))
            }
            Ok(models) => check(
                name,
                Status::Failed,
                format!(
                    "model `{}` is not served; available: {}. {zdr}",
                    endpoint.model,
                    if models.is_empty() {
                        "none".into()
                    } else {
                        models.join(", ")
                    }
                ),
            ),
            Err(e) => check(name, Status::Failed, format!("{e}. {zdr}")),
        });
    }
    checks
}

/// Run every check, print a report and exit non-zero if a required component failed.
pub async fn run(config: Config) -> Result<ExitCode> {
    let config = Arc::new(config);
    let mut checks = Vec::new();

    checks.push(
        match fc_store::Store::open(&config.storage.database_url).await {
            Ok(store) if store.is_ready().await => {
                check("database", Status::Ok, &config.storage.database_url)
            }
            Ok(_) => check(
                "database",
                Status::Failed,
                "opened but does not answer queries",
            ),
            Err(e) => check(
                "database",
                Status::Failed,
                format!("{}: {e}", config.storage.database_url),
            ),
        },
    );

    let blob_dir = std::path::Path::new(&config.storage.blob_dir);
    let probe = blob_dir.join(".doctor-probe");
    let writable = std::fs::create_dir_all(blob_dir)
        .and_then(|()| std::fs::write(&probe, b"ok"))
        .and_then(|()| std::fs::remove_file(&probe));
    checks.push(match writable {
        Ok(()) => check("blob dir", Status::Ok, &config.storage.blob_dir),
        Err(e) => check(
            "blob dir",
            Status::Failed,
            format!("{}: {e}", config.storage.blob_dir),
        ),
    });

    // Chromium behind fc-egress: actually start the isolated stack and talk to the browser.
    let browser = AutoBackend::new(config.clone(), None);
    checks.push(match browser.availability().await {
        Ok(()) => check(
            "browser (Chromium behind fc-egress)",
            Status::Ok,
            format!("images {} + {}", config.browser.image, config.security.egress_image),
        ),
        Err(reason) => check(
            "browser (Chromium behind fc-egress)",
            Status::Failed,
            format!(
                "{reason}. Browser features (actions, screenshots, JS rendering) return \
                 BROWSER_EGRESS_UNAVAILABLE until fixed: start Docker/Podman/Colima and run `just images`"
            ),
        ),
    });
    browser.shutdown().await;

    for (name, bin, arg) in [
        ("yt-dlp", config.media.yt_dlp.as_str(), "--version"),
        ("ffmpeg", config.media.ffmpeg.as_str(), "-version"),
    ] {
        checks.push(match tool_version(bin, arg).await {
            Some(version) => check(name, Status::Ok, version),
            None => check(
                name,
                Status::Failed,
                format!("`{bin}` did not run; install it or set [media]"),
            ),
        });
    }

    checks.extend(search_checks(&config).await);

    checks.extend(llm_checks(&config).await);
    checks.push(if config.mail.smtp_url.is_empty() {
        check("smtp", Status::Disabled, "email notifications are off")
    } else {
        check("smtp", Status::Ok, "configured (not probed)")
    });

    let mut failed = false;
    for c in &checks {
        let label = match c.status {
            Status::Ok => "ok      ",
            Status::Disabled => "disabled",
            Status::Failed => {
                failed = true;
                "FAILED  "
            }
        };
        println!("{label}  {:<36} {}", c.name, c.detail);
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
