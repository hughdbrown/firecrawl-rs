//! The real `ferrocrawl parse-worker` process behind the parser pool.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use fc_core::config::Config;
use fc_core::scrape::{Parsers, PdfMode, PdfParser};
use fc_docparse::{DocumentPool, DocumentSource, FailureKind, ParseRequest};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

fn config() -> Config {
    let mut config = Config::default();
    // Never pick up models from the developer's checkout.
    config.ocr.model_dir = "/nonexistent/ocr-models".into();
    config
}

fn worker(config: &Config) -> DocumentPool {
    DocumentPool::with_worker(
        config,
        assert_cmd::cargo::cargo_bin("ferrocrawl"),
        vec!["parse-worker".into()],
    )
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs")
}

fn request(name: &str) -> ParseRequest {
    ParseRequest {
        source: DocumentSource::File(corpus().join(name)),
        filename: Some(name.into()),
        content_type: None,
        parsers: Parsers::default(),
        max_input_bytes: 50 * 1024 * 1024,
        deadline: Instant::now() + Duration::from_secs(60),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_corpus_document_parses_the_same_in_the_worker_as_in_process() {
    let config = config();
    let (worker, local) = (worker(&config), DocumentPool::in_process(&config));
    let cancel = CancellationToken::new();
    let mut parsed = 0;
    let mut names: Vec<String> = std::fs::read_dir(corpus())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let (isolated, direct) = (
            worker.parse(request(&name), &cancel).await,
            local.parse(request(&name), &cancel).await,
        );
        assert_eq!(isolated, direct, "{name}");
        match isolated {
            Ok(_) => parsed += 1,
            // Scans and images need an OCR engine, and none is configured.
            Err(f) => assert_eq!(f.kind, FailureKind::OcrUnavailable, "{name}: {f}"),
        }
    }
    assert!(parsed >= 18, "only {parsed} documents parsed");
}

#[tokio::test(flavor = "multi_thread")]
async fn pdf_options_and_budgets_cross_the_process_boundary() {
    let mut config = config();
    config.budgets.max_pdf_pages = 1;
    let pool = worker(&config);
    let cancel = CancellationToken::new();
    let mut req = request("report.pdf");
    req.parsers.pdf = Some(PdfParser {
        mode: PdfMode::Fast,
        max_pages: None,
        pages: true,
        blocks: true,
        page_markers: true,
    });
    let out = pool.parse(req, &cancel).await.unwrap();
    assert_eq!(out.metadata.num_pages, Some(1));
    assert!(out.metadata.total_pages.unwrap() > 1);
    assert_eq!(out.pages.unwrap().len(), 1);
    assert!(
        !out.blocks.unwrap()[0]["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(out.warnings.iter().any(|w| w.contains("page budget")));

    let mut disabled = request("report.pdf");
    disabled.parsers.pdf = None;
    let failure = pool.parse(disabled, &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::Disabled);

    let mut big = request("report.pdf");
    big.max_input_bytes = 100;
    let failure = pool.parse(big, &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::TooLarge);

    let mut junk = request("report.pdf");
    junk.source = DocumentSource::Bytes(Bytes::from_static(b"\x7fELF nonsense"));
    junk.filename = None;
    let failure = pool.parse(junk, &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::Unsupported);
}

#[tokio::test(flavor = "multi_thread")]
async fn expansion_budgets_apply_in_the_worker() {
    let mut config = config();
    config.budgets.max_document_expanded_bytes = 64;
    let failure = worker(&config)
        .parse(request("report.docx"), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::TooLarge, "{failure}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_memory_limit_holds_for_a_document_no_other_budget_bounds() {
    // Two nested FlateDecode filters: 1.4 KB that expand to 512 MiB inside the PDF library.
    let bomb = || {
        let mut req = request("bomb.pdf");
        req.source = DocumentSource::Bytes(Bytes::from_static(include_bytes!("data/bomb.pdf")));
        req
    };
    let cancel = CancellationToken::new();
    let mut config = config();
    config.budgets.max_parser_memory_bytes = 256 * 1024 * 1024;
    let tight = worker(&config);
    let failure = tight.parse(bomb(), &cancel).await.unwrap_err();
    assert_eq!(failure.kind, FailureKind::Crashed, "{failure}");
    assert!(failure.message.contains("resource limits"), "{failure}");
    // On macOS the limit is on what parsing adds, so an ordinary document still fits.
    #[cfg(target_os = "macos")]
    tight.parse(request("report.pdf"), &cancel).await.unwrap();
    // With room for it, the same file is an ordinary (empty) document.
    config.budgets.max_parser_memory_bytes = 4 * 1024 * 1024 * 1024;
    worker(&config).parse(bomb(), &cancel).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_cannot_open_additional_descriptors_or_exceed_its_memory() {
    assert_eq!(
        worker(&config()).probe_worker().await.unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn the_worker_refuses_malformed_requests_and_is_hidden_from_help() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let bin = assert_cmd::cargo::cargo_bin("ferrocrawl");
    for input in [
        &b""[..],
        b"\xff\xff\xff\xff",
        b"\0\0\0\x02{}",
        b"\0\0\0\x09x",
    ] {
        let mut child = Command::new(&bin)
            .arg("parse-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["failed"]["kind"], "internal", "{body}");
    }
    let help = Command::new(&bin).arg("--help").output().unwrap();
    assert!(!String::from_utf8_lossy(&help.stdout).contains("parse-worker"));
}

#[test]
fn doctor_reports_the_parser_ocr_and_media() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config();
    // No container is started for this check, and the media image never exists.
    config.security.sandbox = "none".into();
    config.media.image = "ferrocrawl-media:absent-in-tests".into();
    config.storage.database_url = format!("sqlite://{}/db/ferrocrawl.db", dir.path().display());
    config.storage.blob_dir = dir.path().join("blobs").display().to_string();
    let file = dir.path().join("ferrocrawl.toml");
    std::fs::write(&file, toml::to_string(&config).unwrap()).unwrap();
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("ferrocrawl"))
        .arg("--config")
        .arg(&file)
        .arg("doctor")
        .env_remove("FERROCRAWL_CONFIG")
        .env("XDG_DATA_HOME", env!("CARGO_TARGET_TMPDIR"))
        .env("XDG_CONFIG_HOME", env!("CARGO_TARGET_TMPDIR"))
        .output()
        .unwrap();
    let report = String::from_utf8(output.stdout).unwrap();
    let line = |name: &str| {
        report
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("no `{name}` line in\n{report}"))
    };
    let parser = line("document parser");
    assert!(
        parser.starts_with("ok") && parser.contains("at most 4"),
        "{parser}"
    );
    let ocr = line(" ocr ");
    assert!(
        ocr.starts_with("FAILED") && ocr.contains("just ocr-models"),
        "{ocr}"
    );
    let media = line("media (yt-dlp + ffmpeg)");
    assert!(
        media.starts_with("FAILED") && media.contains("just images"),
        "{media}"
    );
}
