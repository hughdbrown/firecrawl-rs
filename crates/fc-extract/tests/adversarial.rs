//! Hostile shapes beyond proptest's 2 KB budget: very deep nesting must neither overflow the
//! stack (the test thread has a small one) nor add quadratic work of our own.

#![expect(clippy::unwrap_used, reason = "test helpers fail loudly on bad input")]

use std::time::{Duration, Instant};

use fc_extract::{
    ExtractOptions, analyze, clean_html, highlights, looks_client_rendered, to_markdown,
};
use url::Url;

/// Generous for unoptimized builds. Note: html5ever tree building is itself O(depth^2) (each
/// start tag scans the open-element stack; browsers cap depth, html5ever does not), so depth
/// here is kept to 10k levels: about 0.35 s per parse in a dev build, ~1.7 s at 20k.
const BUDGET: Duration = Duration::from_secs(30);

fn run_all(html: &str) -> String {
    let url = Url::parse("https://deep.ferrocrawl.test/").unwrap();
    let started = Instant::now();
    let _ = analyze(html, &url);
    let _ = looks_client_rendered(html);
    let mut md = String::new();
    for only_main_content in [true, false] {
        let opts = ExtractOptions {
            only_main_content,
            ..ExtractOptions::default()
        };
        md = to_markdown(&clean_html(html, &url, &opts).unwrap());
        let _ = highlights(&md, "bottom", 100);
    }
    let _ = to_markdown(html);
    assert!(started.elapsed() < BUDGET, "took {:?}", started.elapsed());
    md
}

#[test]
fn deep_divs() {
    let html = "<div>".repeat(10_000) + "bottom text";
    assert!(run_all(&html).contains("bottom text"));
}

#[test]
fn deep_tables() {
    let html = "<table><tr><td>cell ".repeat(5_000) + "bottom text";
    assert!(run_all(&html).contains("bottom text"));
}

#[test]
fn deep_lists_and_quotes() {
    let html = "<ul><li><blockquote>".repeat(5_000) + "bottom text";
    assert!(run_all(&html).contains("bottom text"));
}

#[test]
fn deep_inline_markup() {
    let html = "<span><em><b>".repeat(10_000) + "bottom text";
    assert!(run_all(&html).contains("bottom text"));
}

#[test]
fn deep_content_containers_and_boilerplate() {
    let html = "<article><div class=\"comment\"><main>".repeat(5_000) + "bottom text";
    run_all(&html);
}

#[test]
fn many_siblings() {
    let html = "<p class=\"ad\">x</p><nav>n</nav><a href=\"/l\">link</a>".repeat(20_000);
    run_all(&html);
}
