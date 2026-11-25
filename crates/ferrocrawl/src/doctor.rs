//! `ferrocrawl doctor`: check each component and say how to fix what is missing.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use fc_browser::{AutoBackend, BrowserBackend as _};
use fc_core::config::Config;
use fc_core::sandbox::Sandbox as _;
use fc_search::SearchEngine;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Optional and not configured: reported, never a failure.
    Disabled,
    /// Works, and should be seen to.
    Warning,
    Failed,
}

pub struct Check {
    name: &'static str,
    status: Status,
    detail: String,
}

pub fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
    }
}

/// Browser images older than this miss security updates of Chromium.
const IMAGE_MAX_AGE: time::Duration = time::Duration::days(14);

/// The Chromium that runs, and whether its image is too old.
async fn browser_check(config: &Config) -> Check {
    let name = "browser (Chromium behind fc-egress)";
    let images = format!(
        "images {} + {}",
        config.browser.image, config.security.egress_image
    );
    let image = match fc_browser::detect_runtime(&config.security.sandbox).await {
        Some(runtime) => fc_browser::browser_image(&runtime, &config.browser.image).await,
        None => Err("no container runtime".into()),
    };
    match image {
        Ok(image) => {
            let now = fc_core::Clock::now_utc(&fc_core::SystemClock);
            let (status, age) = image_age(&image.created, now);
            check(
                name,
                status,
                format!("Chromium {}, {age}; {images}", image.chromium),
            )
        }
        Err(e) => check(
            name,
            Status::Warning,
            format!("works, but its Chromium version is unknown ({e}); {images}"),
        ),
    }
}

fn image_age(created: &str, now: time::OffsetDateTime) -> (Status, String) {
    let format = &time::format_description::well_known::Rfc3339;
    match time::OffsetDateTime::parse(created, format) {
        Ok(built) if now - built <= IMAGE_MAX_AGE => {
            (Status::Ok, format!("image built {}", built.date()))
        }
        Ok(built) => (
            Status::Warning,
            format!(
                "image built {}, more than two weeks ago: run `just images` for Chromium's \
                 security updates",
                built.date()
            ),
        ),
        Err(_) => (
            Status::Warning,
            format!("image built at an unknown time ({created:?})"),
        ),
    }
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
        Ok(()) => browser_check(&config).await,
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

    checks.push(
        match fc_interact::sandbox::ContainerSandbox::new(&config)
            .availability()
            .await
        {
            Ok(()) => check(
                "code sandbox (interact)",
                Status::Ok,
                format!("image {}", config.interact.sandbox_image),
            ),
            Err(reason) => check(
                "code sandbox (interact)",
                Status::Failed,
                format!(
                    "{reason}. Interact code (node, python, bash) returns SANDBOX_UNAVAILABLE until \
                     fixed: start Docker/Podman/Colima and run `just images-sandbox`"
                ),
            ),
        },
    );

    checks.extend(crate::media_docs::checks(&config).await);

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
            Status::Warning => "warning ",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_or_undated_browser_image_is_a_warning() {
        let now = time::macros::datetime!(2026-11-25 12:00 UTC);
        for (created, status, says) in [
            (
                "2026-11-23T03:33:12.447216296Z",
                Status::Ok,
                "built 2026-11-23",
            ),
            ("2026-11-11T12:00:00Z", Status::Ok, "built 2026-11-11"),
            ("2026-11-11T11:59:59Z", Status::Warning, "just images"),
            (
                "2025-01-01T00:00:00-07:00",
                Status::Warning,
                "built 2025-01-01",
            ),
            // Built later than this clock says is not old.
            ("2026-12-01T00:00:00Z", Status::Ok, "built 2026-12-01"),
            ("", Status::Warning, "unknown time"),
            ("yesterday", Status::Warning, "unknown time"),
        ] {
            let (got, text) = image_age(created, now);
            assert_eq!(got, status, "{created}");
            assert!(text.contains(says), "{created}: {text}");
        }
    }
}
