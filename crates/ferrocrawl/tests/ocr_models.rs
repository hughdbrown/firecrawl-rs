//! Real OCR through the resource-limited parser process.
//!
//! Gated: `just test-ocr` (FERROCRAWL_OCR_TESTS=1, with the models `just ocr-models` downloads in
//! FERROCRAWL_TEST_OCR_DIR).
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::path::Path;
use std::time::Duration;

use fc_core::config::{Config, OcrConfig};
use fc_core::scrape::{Parsers, PdfMode, PdfParser};
use fc_docparse::{DocumentPool, DocumentSource, ParseRequest};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

fn enabled() {
    assert_eq!(
        std::env::var("FERROCRAWL_OCR_TESTS").as_deref(),
        Ok("1"),
        "set FERROCRAWL_OCR_TESTS=1 to run the OCR suite"
    );
}

async fn read_all(ocr: OcrConfig) {
    let config = Config {
        ocr,
        ..Config::default()
    };
    let pool = DocumentPool::with_worker(
        &config,
        assert_cmd::cargo::cargo_bin("ferrocrawl"),
        vec!["parse-worker".into()],
    );
    pool.ocr_status().await.unwrap();
    assert!(pool.formats().await.iter().all(|f| f.available));
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs");
    for (name, mode) in [
        ("scanned.pdf", PdfMode::Auto),
        ("mixed.pdf", PdfMode::Auto),
        ("report.pdf", PdfMode::Ocr),
        ("text.png", PdfMode::Auto),
        ("text.jpg", PdfMode::Auto),
        ("text.jp2", PdfMode::Auto),
        ("text.tiff", PdfMode::Auto),
        ("text.gif", PdfMode::Auto),
        ("text.bmp", PdfMode::Auto),
        ("text.webp", PdfMode::Auto),
        ("text.avif", PdfMode::Auto),
    ] {
        let out = pool
            .parse(
                ParseRequest {
                    source: DocumentSource::File(dir.join(name)),
                    filename: Some(name.into()),
                    content_type: None,
                    parsers: Parsers {
                        pdf: Some(PdfParser {
                            mode,
                            blocks: true,
                            ..PdfParser::default()
                        }),
                        image: true,
                    },
                    max_input_bytes: 50 * 1024 * 1024,
                    deadline: Instant::now() + Duration::from_secs(120),
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        println!("{name}: {:?}", out.markdown);
        let expected = if name == "report.pdf" {
            "Revenue grew by 12 percent"
        } else {
            "Scanned invoice 4821"
        };
        assert!(
            out.markdown.contains(expected),
            "{name}: {:?}",
            out.markdown
        );
        if mode == PdfMode::Ocr {
            let blocks = out.blocks.unwrap().to_string();
            assert!(blocks.contains("full_page"), "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs OCR models: run with `just test-ocr`"]
async fn ocrs_reads_scans_and_images() {
    enabled();
    read_all(OcrConfig {
        model_dir: std::env::var("FERROCRAWL_TEST_OCR_DIR").unwrap(),
        ..OcrConfig::default()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tesseract: run with `just test-ocr`"]
async fn tesseract_reads_scans_and_images() {
    enabled();
    read_all(OcrConfig {
        engine: "tesseract".into(),
        ..OcrConfig::default()
    })
    .await;
}
