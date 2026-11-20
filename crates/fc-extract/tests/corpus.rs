//! Fixture corpus (`fixtures/html/`): semantic assertions (the quality criterion) and insta
//! snapshots (a regression net only).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers fail loudly on bad fixtures"
)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use fc_extract::{ExtractOptions, analyze, clean_html, decode_html, to_markdown};
use serde::Deserialize;
use url::Url;

/// Fewer fixtures than this means the corpus failed to load, not that it passed.
const MIN_FIXTURES: usize = 30;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    url: String,
    #[serde(default)]
    must_contain: Vec<String>,
    #[serde(default)]
    must_not_contain: Vec<String>,
    title: Option<String>,
    language: Option<String>,
    #[serde(default)]
    links_include: Vec<String>,
    client_rendered: Option<bool>,
}

#[derive(Debug)]
struct Fixture {
    name: String,
    html: String,
    expect: Expect,
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/html")
}

fn load_fixtures() -> Vec<Fixture> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures/html exists")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "html"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).unwrap();
            let expect_path = path.with_extension("expect.toml");
            let expect_text = std::fs::read_to_string(&expect_path)
                .unwrap_or_else(|e| panic!("{}: {e}", expect_path.display()));
            let expect: Expect = toml::from_str(&expect_text)
                .unwrap_or_else(|e| panic!("{}: {e}", expect_path.display()));
            Fixture {
                name,
                html: decode_html(&bytes, None),
                expect,
            }
        })
        .collect()
}

fn markdown_for(f: &Fixture) -> String {
    let url = Url::parse(&f.expect.url).unwrap();
    let cleaned = clean_html(&f.html, &url, &ExtractOptions::default()).unwrap();
    to_markdown(&cleaned)
}

#[test]
fn corpus_semantic_assertions() {
    let fixtures = load_fixtures();
    assert!(
        fixtures.len() >= MIN_FIXTURES,
        "only {} fixtures loaded from {}",
        fixtures.len(),
        fixtures_dir().display()
    );

    let mut failures = Vec::new();
    for f in &fixtures {
        let url = Url::parse(&f.expect.url).unwrap();
        let analysis = analyze(&f.html, &url);
        let md = markdown_for(f);
        let mut fail = |msg: String| failures.push(format!("[{}] {msg}", f.name));

        for s in &f.expect.must_contain {
            if !md.contains(s.as_str()) {
                fail(format!("missing {s:?}"));
            }
        }
        for s in &f.expect.must_not_contain {
            if md.contains(s.as_str()) {
                fail(format!("boilerplate survived: {s:?}"));
            }
        }
        if let Some(title) = &f.expect.title
            && analysis.metadata.title.as_ref() != Some(title)
        {
            fail(format!("title {:?} != {title:?}", analysis.metadata.title));
        }
        if let Some(language) = &f.expect.language
            && analysis.metadata.language.as_ref() != Some(language)
        {
            fail(format!(
                "language {:?} != {language:?}",
                analysis.metadata.language
            ));
        }
        for link in &f.expect.links_include {
            if !analysis.links.contains(link) {
                fail(format!("link {link:?} not in {:?}", analysis.links));
            }
        }
        for link in &analysis.links {
            if !link.starts_with("http://") && !link.starts_with("https://") {
                fail(format!("non-http link {link:?}"));
            }
        }
        if let Some(expected) = f.expect.client_rendered {
            let score = analysis.client_rendered_score;
            if (score >= 0.5) != expected {
                fail(format!(
                    "client_rendered_score {score} but expected {expected}"
                ));
            }
        }
        if md.contains("<script") || md.contains("<style") {
            fail("markup leaked into markdown".into());
        }
    }
    assert!(
        failures.is_empty(),
        "{} corpus failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn corpus_snapshots() {
    let fixtures = load_fixtures();
    assert!(fixtures.len() >= MIN_FIXTURES);
    for f in &fixtures {
        insta::assert_snapshot!(f.name.as_str(), markdown_for(f));
    }
}

#[test]
fn whole_body_mode_keeps_boilerplate() {
    let f = load_fixtures()
        .into_iter()
        .find(|f| f.name == "news-boilerplate")
        .unwrap();
    let url = Url::parse(&f.expect.url).unwrap();
    let opts = ExtractOptions {
        only_main_content: false,
        ..ExtractOptions::default()
    };
    let md = to_markdown(&clean_html(&f.html, &url, &opts).unwrap());
    assert!(md.contains("Reader comments"));
    assert!(md.contains("Councillors voted nine to two"));
    assert!(!md.contains("<script"));
}

/// A > 1 MB page, generated by repetition rather than committed.
#[test]
fn large_page() {
    let f = load_fixtures()
        .into_iter()
        .find(|f| f.name == "blog-article")
        .unwrap();
    let section = "<section><h2>Repeated section</h2><p>Paragraph with <a href=\"/x\">a link</a> \
        and <em>emphasis</em> repeated to build a very large page.</p>\
        <ul><li>one</li><li>two</li></ul><table><tr><th>k</th><th>v</th></tr><tr><td>a</td><td>b</td></tr></table></section>\n";
    let filler = section.repeat(1_100_000 / section.len() + 1);
    let html = f.html.replace(
        "<h2>What finally worked</h2>",
        &format!("{filler}<h2>What finally worked</h2>"),
    );
    assert!(html.len() > 1_000_000);

    let url = Url::parse(&f.expect.url).unwrap();
    let started = Instant::now();
    let analysis = analyze(&html, &url);
    let md = to_markdown(&clean_html(&html, &url, &ExtractOptions::default()).unwrap());
    let elapsed = started.elapsed();

    assert!(analysis.client_rendered_score < 0.5);
    assert!(md.contains("Our kitchen sits at a stubborn fifteen degrees"));
    assert!(md.contains("By the third week the starter doubled reliably"));
    assert!(md.matches("## Repeated section").count() > 1000);
    assert!(!md.contains("Popular this month"));
    // Generous bound for unoptimized test builds; catches accidental quadratic behaviour.
    assert!(elapsed.as_secs() < 60, "took {elapsed:?}");
}
