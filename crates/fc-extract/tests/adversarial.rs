//! Hostile shapes beyond proptest's 2 KB budget: very deep nesting must neither overflow the
//! stack (the test thread has a small one) nor add quadratic work of our own.

#![expect(clippy::unwrap_used, reason = "test helpers fail loudly on bad input")]

use std::time::{Duration, Instant};

use fc_extract::{
    ExtractOptions, analyze, clean_html, highlights, looks_client_rendered, to_markdown,
};
use url::Url;

/// Generous for unoptimized builds.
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

/// Far past the parser's limits. Without them each of these takes far longer than this allows.
fn bounded(html: &str) -> String {
    let started = Instant::now();
    let md = run_all(html);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "took {took:?}");
    md
}

#[test]
fn nesting_past_the_limit_is_flattened_and_keeps_its_text() {
    let html = "<div>".repeat(30_000) + "bottom text" + &"</div>".repeat(30_000) + "<p>after</p>";
    let md = bounded(&html);
    assert!(md.contains("bottom text") && md.contains("after"), "{md}");
    let html = "<ul><li>".repeat(20_000) + "bottom text";
    assert!(bounded(&html).contains("bottom text"));
}

#[test]
fn attributes_past_the_limit_are_dropped_and_the_page_goes_on() {
    let many = |before: &str, after: &str| {
        (0..100_000)
            .map(|i| format!("{before}a{i}{after}"))
            .collect::<String>()
    };
    // Quoted values that always span two pieces, and names the parser reports errors about.
    for (before, after) in [(" ", "='x y <b'"), ("/", ""), ("\n\"", "")] {
        let attrs = many(before, after);
        let html = format!("<p>before</p><div{attrs}>inside</div><p>after</p>");
        let md = bounded(&html);
        for text in ["before", "inside", "after"] {
            assert!(md.contains(text), "{before:?}: {md}");
        }
    }
    let html = format!("<p>x</p></div{}><p>after</p>", many(" ", ""));
    assert!(bounded(&html).contains("after"));
    let html: String = (0..60_000)
        .map(|i| format!("<html a{i}><body b{i}>"))
        .collect();
    assert!(bounded(&(html + "<p>after</p>")).contains("after"));
}

#[test]
fn a_sparse_table_is_not_padded_to_its_widest_row() {
    // 100 KB that would be 60 million cells, and 2.5 million from `colspan`.
    let html = format!(
        "<table><tr>{}{}</table>",
        "<th>h".repeat(4_000),
        "<tr><td>a".repeat(15_000)
    );
    let md = bounded(&html);
    assert!(md.contains('h') && md.contains('a') && md.len() < 400_000);
    let html = format!("<table>{}</table>", "<tr><td colspan=999>a".repeat(5_000));
    assert!(bounded(&html).len() < 100_000);
    // Uneven rows alone do not make a table sparse.
    let html = format!(
        "<table><tr><th>h<th>i<th>j{}</table>",
        "<tr><td>a".repeat(500)
    );
    assert!(to_markdown(&html).starts_with("| h"));
}
