//! Wiring for document parsing (the resource-limited worker process) and media extraction.

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use fc_core::config::Config;
use fc_docparse::DocumentPool;
use fc_media::{ContainerMedia, MediaExtractor as _, Ownership};
use fc_scrape::Scraper;

use crate::doctor::{Check, Status, check};

/// The child side of document parsing (`ferrocrawl parse-worker`).
pub fn parse_worker() -> ExitCode {
    if fc_docparse::worker::run() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A pool that parses each document in a fresh, resource-limited `ferrocrawl parse-worker` process.
pub fn documents(config: &Config) -> Result<DocumentPool> {
    let program = std::env::current_exe().context("finding the ferrocrawl binary")?;
    Ok(DocumentPool::with_worker(
        config,
        program,
        vec!["parse-worker".into()],
    ))
}

/// Media containers belong to this process as the browser's do, and are swept with them.
#[derive(Debug)]
struct Instance;

#[async_trait::async_trait]
impl Ownership for Instance {
    fn labels(&self) -> Vec<String> {
        let args = fc_browser::instance::label_args("media");
        let labels = args.into_iter().filter(|a| a.contains('='));
        // An extraction has an instance of its own.
        labels
            .filter(|l| !l.starts_with("ferrocrawl.instance="))
            .collect()
    }

    async fn sweep(&self, runtime: &str) {
        fc_browser::instance::sweep_stale(runtime).await;
    }
}

/// Give a scraper process-isolated document parsing and container-isolated media extraction.
pub fn wire(scraper: Scraper, config: &Arc<Config>) -> Result<Scraper> {
    Ok(scraper
        .with_documents(documents(config)?)
        .with_media(Arc::new(
            ContainerMedia::from_config(config).with_owner(Arc::new(Instance)),
        )))
}

/// `ferrocrawl doctor` checks for this module's components.
pub async fn checks(config: &Config) -> Vec<Check> {
    let mut checks = Vec::new();
    match documents(config) {
        Ok(pool) => {
            checks.push(match pool.probe_worker().await {
                Ok(possible) if possible.is_empty() => check(
                    "document parser",
                    Status::Ok,
                    format!(
                        "resource-limited worker process, at most {}",
                        config.budgets.max_parser_processes
                    ),
                ),
                Ok(possible) => check(
                    "document parser",
                    Status::Failed,
                    format!(
                        "the parser process can still use more than its limits allow: {}",
                        possible.join(", ")
                    ),
                ),
                Err(reason) => check("document parser", Status::Failed, reason),
            });
            checks.push(match pool.ocr_status().await {
                Ok(()) => check("ocr", Status::Ok, config.ocr.engine.clone()),
                Err(reason) => check(
                    "ocr",
                    Status::Failed,
                    format!(
                        "{reason}. Images and scanned PDFs return SERVICE_UNAVAILABLE until fixed: \
                         run `just ocr-models {}`, or install tesseract and set [ocr] engine",
                        config.ocr.model_dir
                    ),
                ),
            });
        }
        Err(e) => checks.push(check("document parser", Status::Failed, e.to_string())),
    }
    checks.push(
        match ContainerMedia::from_config(config).availability().await {
            Ok(versions) => check("media (yt-dlp + ffmpeg)", Status::Ok, versions),
            Err(reason) => check(
                "media (yt-dlp + ffmpeg)",
                Status::Failed,
                format!(
                    "{reason}. Audio and video formats return BROWSER_EGRESS_UNAVAILABLE until \
                     fixed: start Docker or Podman and run `just images`"
                ),
            ),
        },
    );
    checks
}
