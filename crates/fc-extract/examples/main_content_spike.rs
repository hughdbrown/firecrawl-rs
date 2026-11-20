//! ADR 0003 spike: measure main-content strategies on the fixture corpus.
//!
//! ```text
//! cargo run -p fc-extract --example main_content_spike            # measurement table
//! cargo run -p fc-extract --example main_content_spike -- NAME    # markdown per strategy
//! ```
//!
//! For each fixture and strategy it reports the fraction of `must_contain` strings kept and
//! the fraction of `must_not_contain` strings removed (onlyMainContent = true).

#![expect(
    clippy::unwrap_used,
    reason = "a developer tool: fail loudly on bad fixtures"
)]

use std::path::Path;

use fc_extract::spike::{MainContentStrategy, clean_html_with_strategy};
use fc_extract::{ExtractOptions, decode_html, to_markdown};

const STRATEGIES: [(&str, MainContentStrategy); 3] = [
    ("heuristic", MainContentStrategy::Heuristic),
    ("readability", MainContentStrategy::Readability),
    ("combined", MainContentStrategy::HeuristicThenReadability),
];

fn strings(table: &toml::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn main() {
    let only = std::env::args().nth(1);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/html");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "html"))
        .collect();
    paths.sort();

    // Totals per strategy: (kept, must_contain total, removed, must_not_contain total).
    let mut totals = [(0usize, 0usize, 0usize, 0usize); 3];
    if only.is_none() {
        println!(
            "| fixture | heuristic kept | heuristic removed | readability kept | readability removed | combined kept | combined removed |"
        );
        println!("|---|---|---|---|---|---|---|");
    }
    for path in paths {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if only.as_ref().is_some_and(|o| *o != name) {
            continue;
        }
        let html = decode_html(&std::fs::read(&path).unwrap(), None);
        let expect: toml::Table =
            toml::from_str(&std::fs::read_to_string(path.with_extension("expect.toml")).unwrap())
                .unwrap();
        let url = url::Url::parse(expect["url"].as_str().unwrap()).unwrap();
        let must = strings(&expect, "must_contain");
        let must_not = strings(&expect, "must_not_contain");

        let mut row = format!("| {name} |");
        for (i, (label, strategy)) in STRATEGIES.iter().enumerate() {
            let cleaned =
                clean_html_with_strategy(&html, &url, &ExtractOptions::default(), *strategy)
                    .unwrap();
            let md = to_markdown(&cleaned);
            if only.is_some() {
                println!("===== {label} =====\n{md}\n");
            }
            let kept = must.iter().filter(|s| md.contains(s.as_str())).count();
            let removed = must_not.iter().filter(|s| !md.contains(s.as_str())).count();
            totals[i].0 += kept;
            totals[i].1 += must.len();
            totals[i].2 += removed;
            totals[i].3 += must_not.len();
            row.push_str(&format!(
                " {kept}/{} | {removed}/{} |",
                must.len(),
                must_not.len()
            ));
        }
        if only.is_none() {
            println!("{row}");
        }
    }
    if only.is_none() {
        let mut row = "| **total** |".to_owned();
        for (kept, must, removed, must_not) in totals {
            row.push_str(&format!(
                " **{kept}/{must} ({:.1}%)** | **{removed}/{must_not} ({:.1}%)** |",
                100.0 * kept as f64 / must.max(1) as f64,
                100.0 * removed as f64 / must_not.max(1) as f64
            ));
        }
        println!("{row}");
    }
}
