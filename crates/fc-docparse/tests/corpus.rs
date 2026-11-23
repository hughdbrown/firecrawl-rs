//! Fixture corpus (`fixtures/docs/`): every generated format is detected and parsed, and the
//! sample document's content survives its round trip through each format's vocabulary
//! (semantic assertions; `DUMP_DIR=<dir> cargo test -p fc-docparse --test dump` prints the
//! parses for eyeballing). OCR-dependent fixtures (image-only PDFs and raster images) are
//! asserted to fail with `OcrUnavailable` when no engine is attached.

use std::path::{Path, PathBuf};

use fc_docparse::{DocParser, ParseError, ParseOptions, SourceHint};

/// Fewer fixtures than this means the corpus failed to load, not that it passed.
const MIN_FIXTURES: usize = 28;

/// What one fixture must produce: its detected format, an optional title, content that must
/// appear in the Markdown, warnings that must be present, and (for OCR-dependent files) the
/// expectation that parsing fails without an engine.
struct Expect {
    format: &'static str,
    title: Option<&'static str>,
    must_contain: &'static [&'static str],
    warnings: &'static [&'static str],
    /// The parse must fail with `OcrUnavailable` (no OCR engine is attached).
    needs_ocr: bool,
}

const fn text_document(
    format: &'static str,
    title: Option<&'static str>,
    must_contain: &'static [&'static str],
) -> Expect {
    Expect {
        format,
        title,
        must_contain,
        warnings: &[],
        needs_ocr: false,
    }
}

const OCR: Expect = Expect {
    format: "",
    title: None,
    must_contain: &[],
    warnings: &[],
    needs_ocr: true,
};

fn expects() -> Vec<(&'static str, Expect)> {
    vec![
        ("book.epub", {
            let mut e = text_document(
                "epub",
                Some("Quarterly Report"),
                &[
                    "[full dataset](https://example.test/data)",
                    "1. Review the numbers",
                    "South",
                    "950",
                    "15%",
                    "## Notes",
                ],
            );
            e.warnings = &["1 spine item(s) of the EPUB were missing from the archive and skipped"];
            e
        }),
        (
            "deck.odp",
            text_document(
                "odp",
                Some("Quarterly Report"),
                &["## Quarterly Report", "| Region | Revenue | Growth |"],
            ),
        ),
        (
            "deck.ppt",
            text_document(
                "ppt",
                Some("Quarterly Report"),
                &["Source: finance team", "Range 1–9", "Free", "form box"],
            ),
        ),
        (
            "deck.pptx",
            text_document(
                "pptx",
                Some("Quarterly Report"),
                &["Mention the churn numbers.", "Source: finance team"],
            ),
        ),
        (
            "notes.md",
            text_document(
                "md",
                Some("Quarterly Report"),
                &["## Highlights", "| North", "1200"],
            ),
        ),
        // Plain text is not reinterpreted: the markers stay literal.
        (
            "notes.txt",
            text_document(
                "txt",
                None,
                &[
                    "Revenue grew by 12%",
                    "* not a list in plain text",
                    "Café & naïve <markup> stay *literal*.",
                ],
            ),
        ),
        (
            "page.html",
            text_document("html", Some("Quarterly Report"), &["[Home](/)", "## Notes"]),
        ),
        (
            "report.doc",
            text_document(
                "doc",
                Some("Quarterly Report"),
                &["See the full dataset.", "snowman ☃", "Second line."],
            ),
        ),
        (
            "report.docm",
            text_document("docx", Some("Quarterly Report"), DOCX_WITH_BOX),
        ),
        (
            "report.docx",
            text_document("docx", Some("Quarterly Report"), DOCX_WITH_BOX),
        ),
        (
            "report.odt",
            text_document("odt", Some("Quarterly Report"), DOCX_STORY),
        ),
        ("report.pdf", {
            text_document(
                "pdf",
                Some("Quarterly Report"),
                &[
                    "# Quarterly Report",
                    "Subscriptions up",
                    "Enterprise tier doubled",
                    "| South | 950 | 15% |",
                    "Table 1. Revenue by region",
                    "$$ E = mc^{2} $$",
                    "Figure 1. A gray gradient",
                    "## Method",
                    "Amounts are in thousands of dollars.",
                ],
            )
        }),
        (
            "report.rtf",
            text_document(
                "rtf",
                Some("Quarterly Report"),
                &["## Highlights", "Café – naïve again."],
            ),
        ),
        (
            "sales.csv",
            text_document(
                "csv",
                None,
                &[
                    "| Region | Revenue | Growth |",
                    "| North | 1200 | 8% |",
                    "| East, coastal | 1,050 | said \"flat\" |",
                    "two<br>lines",
                ],
            ),
        ),
        (
            "sales.ods",
            text_document(
                "ods",
                Some("Quarterly Report"),
                &["## Sales", "| South | 950 | 15% |"],
            ),
        ),
        (
            "sales.xls",
            text_document(
                "xls",
                Some("Quarterly Report"),
                &["## Sales", "| North | 1200 | 0.08 | TRUE |"],
            ),
        ),
        (
            "sales.xlsb",
            text_document(
                "xlsb",
                None,
                &["## Sales", "| North | 1200 | 0.08 | TRUE |", "inline text"],
            ),
        ),
        (
            "sales.xlsx",
            text_document(
                "xlsx",
                Some("Quarterly Report"),
                &[
                    "## Sales",
                    "| North | 1200 | 0.08 | 2023-10-01 | TRUE |",
                    "| South | 950 | 0.15 | 2023-10-02 12:00:00 | FALSE |",
                    "| Total | 2150 |",
                    "*(empty sheet)*",
                ],
            ),
        ),
        // Image-only pages and raster images need an engine; none is attached.
        ("mixed.pdf", {
            let mut e = text_document(
                "pdf",
                Some("Cover page"),
                &["The next page is a scan with no text layer."],
            );
            e.warnings = &["1 image-only page(s) were skipped because no OCR engine is configured"];
            e
        }),
        ("scanned.pdf", OCR),
        ("text.avif", OCR),
        ("text.bmp", OCR),
        ("text.gif", OCR),
        ("text.jp2", OCR),
        ("text.jpg", OCR),
        ("text.png", OCR),
        ("text.tiff", OCR),
        ("text.webp", OCR),
    ]
}

/// The DOCX-family story: the shared narrative, a trailing second line, and (for DOCX/DOCM)
/// the boxed aside.
const DOCX_STORY: &[&str] = &[
    "Quarterly Report",
    "Highlights",
    "Subscriptions up",
    "Enterprise tier",
    "Review the numbers",
    "Publish the report",
    "North",
    "South",
    "1200",
    "950",
    "Café",
    "naïve",
    "Second line.",
];

const DOCX_WITH_BOX: &[&str] = &[
    "Quarterly Report",
    "Highlights",
    "Subscriptions up",
    "Enterprise tier",
    "Review the numbers",
    "Publish the report",
    "North",
    "South",
    "1200",
    "950",
    "Café",
    "naïve",
    "Second line.",
    "Boxed aside.",
];

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/docs")
}

#[test]
fn every_fixture_is_detected_and_parsed() {
    let dir = fixtures_dir();
    let expects = expects();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("fixtures/docs exists")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert!(
        names.len() >= MIN_FIXTURES,
        "only {} fixtures in {} (expected at least {MIN_FIXTURES})",
        names.len(),
        dir.display()
    );
    let parser = DocParser::new();
    let opts = ParseOptions::default();
    for name in &names {
        let (_, expect) = expects
            .iter()
            .find(|(fixture, _)| fixture == name)
            .unwrap_or_else(|| panic!("no expectation recorded for fixture {name}"));
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let result = parser.parse_bytes(&bytes, SourceHint::filename(name), &opts);
        if expect.needs_ocr {
            assert!(
                matches!(result, Err(ParseError::OcrUnavailable(_))),
                "{name}: expected OcrUnavailable without an engine, got {result:?}"
            );
            continue;
        }
        let doc = result.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(doc.format.name(), expect.format, "{name}: wrong format");
        assert_eq!(doc.metadata.title.as_deref(), expect.title, "{name}: title");
        for warning in expect.warnings {
            assert!(
                doc.warnings.iter().any(|w| w.contains(warning)),
                "{name}: missing warning `{warning}` (warnings: {:?})",
                doc.warnings
            );
        }
        for needle in expect.must_contain {
            assert!(
                doc.markdown.contains(needle),
                "{name}: markdown is missing `{needle}`:\n{}",
                doc.markdown
            );
        }
    }
    // Every expectation was used: no dead entries for fixtures that no longer exist.
    assert_eq!(expects.len(), names.len());
}
