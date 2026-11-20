//! Property tests: no panics on bounded arbitrary input, determinism, and idempotence of the
//! separate Markdown whitespace normalizer. (HTML→Markdown idempotence is deliberately not
//! tested: it is not a well-defined property.)

#![expect(clippy::unwrap_used, reason = "test helpers fail loudly on bad input")]

use fc_extract::{
    ExtractOptions, analyze, branding_from_styles, clean_html, highlights, looks_client_rendered,
    normalize_markdown, to_markdown,
};
use proptest::prelude::*;
use serde_json::Value;
use url::Url;

fn page_url() -> Url {
    Url::parse("https://prop.ferrocrawl.test/a/b.html").unwrap()
}

/// Tag soup: real tag names (including the ones with special handling), random attributes,
/// stray closers, entities and text, up to ~2 KB.
fn html_soup() -> impl Strategy<Value = String> {
    let tag = prop::sample::select(vec![
        "p",
        "div",
        "a",
        "img",
        "table",
        "tr",
        "td",
        "th",
        "thead",
        "tbody",
        "pre",
        "code",
        "ul",
        "ol",
        "li",
        "h1",
        "h3",
        "article",
        "main",
        "nav",
        "header",
        "footer",
        "aside",
        "script",
        "style",
        "noscript",
        "template",
        "svg",
        "iframe",
        "base",
        "meta",
        "link",
        "title",
        "br",
        "blockquote",
        "span",
        "em",
        "dialog",
        "form",
        "input",
        "picture",
        "source",
        "body",
        "html",
        "head",
        "caption",
    ]);
    let attr = prop::sample::select(vec![
        "href", "src", "srcset", "class", "id", "role", "colspan", "lang", "content", "name",
        "property", "rel", "data-src", "onclick", "type", "charset",
    ]);
    let value = "[ -~]{0,16}";
    let piece = prop_oneof![
        (tag.clone(), prop::collection::vec((attr, value), 0..3)).prop_map(|(t, attrs)| {
            let attrs: String = attrs
                .into_iter()
                .map(|(a, v)| format!(" {a}=\"{}\"", v.replace('"', "")))
                .collect();
            format!("<{t}{attrs}>")
        }),
        tag.prop_map(|t| format!("</{t}>")),
        "[^<]{0,24}",
        prop::sample::select(vec![
            "&amp;",
            "&lt;",
            "&#x1F980;",
            "&bogus;",
            "<!--",
            "-->",
            "<!DOCTYPE html>",
            "*",
            "_",
            "|",
            "`",
            "```",
            "#",
            "\n\n",
            "javascript:alert(1)",
            "data:image/png;base64,AA",
            "colspan=\"99999\"",
            "\u{202e}",
            "\u{0}",
        ])
        .prop_map(str::to_owned),
    ];
    prop::collection::vec(piece, 0..80).prop_map(|parts| parts.concat())
}

fn arbitrary_html() -> impl Strategy<Value = String> {
    prop_oneof![html_soup(), "(?s).{0,2000}"]
}

fn arbitrary_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        prop::sample::select(vec![
            "#fff",
            "#0055ff",
            "rgb(1, 2, 3)",
            "rgba(0,0,0,0)",
            "rgba(9, 9, 9, 50%)",
            "white",
            "Inter, sans-serif",
            "colors",
            "fonts",
            "fontSizes",
            "spacing",
            "buttons",
            "px",
            "count",
            "value",
            "property",
            "background-color",
            "dark",
            "",
        ])
        .prop_map(Value::from),
        "[ -~]{0,12}".prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 64, 8, |inner| {
        let key = prop::sample::select(vec![
            "colors",
            "fonts",
            "fontSizes",
            "spacing",
            "buttons",
            "logo",
            "favicon",
            "colorScheme",
            "value",
            "property",
            "count",
            "family",
            "px",
            "background",
            "color",
            "borderRadius",
            "fontFamily",
            "src",
        ])
        .prop_map(str::to_owned);
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map(key, inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

fn options() -> impl Strategy<Value = ExtractOptions> {
    let selector = prop::sample::select(vec!["p", ".x", "#id", "div > p", "a[href]", "main"]);
    (
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(selector.clone(), 0..2),
        prop::collection::vec(selector, 0..2),
    )
        .prop_map(|(main, b64, include, exclude)| ExtractOptions {
            only_main_content: main,
            remove_base64_images: b64,
            include_tags: include.into_iter().map(str::to_owned).collect(),
            exclude_tags: exclude.into_iter().map(str::to_owned).collect(),
        })
}

fn pipeline(html: &str, opts: &ExtractOptions) -> String {
    to_markdown(&clean_html(html, &page_url(), opts).unwrap())
}

// Case count: proptest's default (256), overridable with PROPTEST_CASES.
proptest! {
    #[test]
    fn extraction_never_panics_and_is_deterministic(html in arbitrary_html(), opts in options()) {
        let first = analyze(&html, &page_url());
        prop_assert!((0.0..=1.0).contains(&first.client_rendered_score));
        prop_assert_eq!(&first, &analyze(&html, &page_url()));
        for link in &first.links {
            prop_assert!(link.starts_with("http://") || link.starts_with("https://"));
        }

        let md = pipeline(&html, &opts);
        prop_assert_eq!(&md, &pipeline(&html, &opts));
        // The converter's output is always already normalized.
        prop_assert_eq!(normalize_markdown(&md), md);

        let raw_md = to_markdown(&html);
        prop_assert_eq!(raw_md, to_markdown(&html));

        let score = looks_client_rendered(&html);
        prop_assert!((0.0..=1.0).contains(&score));
        prop_assert_eq!(score.to_bits(), looks_client_rendered(&html).to_bits());
    }

    #[test]
    fn highlights_never_panic_and_respect_max_chars(
        md in "(?s).{0,2000}",
        query in "[a-zA-Z0-9 \u{e9}\u{65e5}]{0,40}",
        max_chars in 0usize..3000,
    ) {
        let out = highlights(&md, &query, max_chars);
        prop_assert!(out.chars().count() <= max_chars);
        prop_assert_eq!(out, highlights(&md, &query, max_chars));
    }

    #[test]
    fn highlights_on_converted_markdown(html in html_soup(), query in "[a-z]{1,8}( [a-z]{1,8}){0,3}") {
        let md = to_markdown(&html);
        let out = highlights(&md, &query, 500);
        prop_assert!(out.chars().count() <= 500);
    }

    #[test]
    fn branding_never_panics_and_is_deterministic(dump in arbitrary_json()) {
        let out = branding_from_styles(&dump);
        prop_assert!(out.is_object());
        prop_assert_eq!(out, branding_from_styles(&dump));
    }

    #[test]
    fn normalize_markdown_is_idempotent(
        parts in prop::collection::vec(
            prop_oneof![
                "[ -~]{0,20}",
                prop::sample::select(vec![
                    "\n", "\r\n", "\r", "  ", "\t", "\n\n\n", "```", "~~~~", "```rust", "    ```",
                    "\u{a0}", "\u{2028}", "`", "~", "> ", "- ",
                ]).prop_map(str::to_owned),
            ],
            0..60,
        )
    ) {
        let md = parts.concat();
        let once = normalize_markdown(&md);
        prop_assert_eq!(normalize_markdown(&once), once.clone());
        prop_assert!(!once.ends_with('\n'));
        prop_assert!(!once.contains("\n\n\n") || once.contains("```") || once.contains("~~~"));
    }

    #[test]
    fn normalize_markdown_is_idempotent_on_any_string(md in "(?s).{0,2000}") {
        let once = normalize_markdown(&md);
        prop_assert_eq!(normalize_markdown(&once), once);
    }
}
