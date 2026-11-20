//! Fuzz the whole extraction pipeline on arbitrary bytes.
//!
//! ```text
//! cd crates/fc-extract/fuzz && cargo +nightly fuzz run clean_and_markdown
//! ```
//!
//! The first input byte selects the options, so both main-content and whole-body paths (and
//! the base64-image switch) are exercised; the rest is the page body.

#![no_main]

use fc_extract::{
    ExtractOptions, analyze, clean_html, decode_html, highlights, looks_client_rendered,
    normalize_markdown, to_markdown,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&flags, body)) = data.split_first() else {
        return;
    };
    let Ok(url) = url::Url::parse("https://fuzz.ferrocrawl.test/dir/page.html") else {
        return;
    };
    let html = decode_html(body, None);
    let opts = ExtractOptions {
        only_main_content: flags & 1 == 0,
        remove_base64_images: flags & 2 == 0,
        exclude_tags: if flags & 4 == 0 {
            Vec::new()
        } else {
            vec!["div > p".to_owned()]
        },
        include_tags: if flags & 8 == 0 {
            Vec::new()
        } else {
            vec!["main, article".to_owned()]
        },
    };

    let analysis = analyze(&html, &url);
    assert!((0.0..=1.0).contains(&analysis.client_rendered_score));
    let _ = looks_client_rendered(&html);

    let Ok(cleaned) = clean_html(&html, &url, &opts) else {
        return;
    };
    let markdown = to_markdown(&cleaned);
    assert_eq!(normalize_markdown(&markdown), markdown);
    assert!(highlights(&markdown, "the page", 200).chars().count() <= 200);
});
