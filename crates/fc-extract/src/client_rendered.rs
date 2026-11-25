//! The "does this page need a browser?" signal, measured on the raw HTML.

use scraper::{ElementRef, Html, Node};

use crate::dom::{body_or_root, text_content, text_lengths, visible_chars};

/// Element ids that client-side frameworks mount into.
const APP_ROOT_IDS: &[&str] = &["root", "app", "__next", "__nuxt", "___gatsby", "svelte"];

/// Phrases in `<noscript>` that say the page is useless without JavaScript.
const NOSCRIPT_PHRASES: &[&str] = &[
    "enable javascript",
    "javascript enabled",
    "javascript is required",
    "javascript is disabled",
    "requires javascript",
    "turn on javascript",
    "need javascript",
    "javascript to run this app",
    "activate javascript",
];

/// 0.0..=1.0 likelihood that the page needs JavaScript rendering to show its content.
///
/// Measured on the **raw** HTML (before any cleaning). Signals:
///
/// - *little visible text*: under 50 visible (non-whitespace) characters counts fully, fading
///   out by 500;
/// - *script dominance*: the share of the document's bytes that are inline `<script>` text
///   (20% → 0, 70% → 1), or external scripts on a page with almost no text;
/// - an *empty app root*: `#root`, `#app`, `#__next`, `#__nuxt`, `#___gatsby`, `#svelte` or
///   `[data-reactroot]` with no element children and no text;
/// - `<noscript>` text such as "enable JavaScript".
///
/// The three page-structure signals are weighted (0.4 script, 0.35 empty root, 0.25
/// noscript), and the sum is scaled by the text signal (`0.25 + 0.75 * little_text`), so a
/// text-rich page never scores above 0.25. Callers treat `>= 0.5` as "render it".
#[must_use]
pub fn looks_client_rendered(html: &str) -> f32 {
    let doc = crate::parse::parse_whole(html);
    client_rendered_score(&doc, html.len())
}

pub(crate) fn client_rendered_score(doc: &Html, total_bytes: usize) -> f32 {
    let body = body_or_root(doc);
    let text_len = text_lengths(body, &Default::default())
        .get(&body.id())
        .copied()
        .unwrap_or_else(|| {
            // The root is not an element (no <body>): count its text directly.
            doc.tree
                .root()
                .children()
                .filter_map(|n| n.value().as_text().map(|t| visible_chars(t)))
                .sum()
        });

    let mut script_bytes = 0usize;
    let mut external_scripts = 0usize;
    let mut empty_root = false;
    let mut noscript_js = false;
    for el in doc.tree.root().descendants().filter_map(ElementRef::wrap) {
        let v = el.value();
        match v.name() {
            "script" => {
                if v.attr("src").is_some() {
                    external_scripts += 1;
                }
                script_bytes += text_content(*el).len();
            }
            "noscript" => {
                let text = text_content(*el).to_lowercase();
                if NOSCRIPT_PHRASES.iter().any(|p| text.contains(p)) {
                    noscript_js = true;
                }
            }
            _ => {}
        }
        let is_app_root = v.id().is_some_and(|id| APP_ROOT_IDS.contains(&id))
            || v.attr("data-reactroot").is_some();
        if is_app_root && is_empty(el) {
            empty_root = true;
        }
    }

    let little_text = match text_len {
        0..50 => 1.0,
        50..200 => 0.7,
        200..500 => 0.3,
        _ => 0.0,
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "byte counts only feed a heuristic ratio"
    )]
    let share = script_bytes as f32 / total_bytes.max(1) as f32;
    let mut script_signal = ((share - 0.2) / 0.5).clamp(0.0, 1.0);
    if external_scripts > 0 && text_len < 200 {
        script_signal = script_signal.max(0.6);
    }
    let structure = 0.4 * script_signal
        + 0.35 * f32::from(u8::from(empty_root))
        + 0.25 * f32::from(u8::from(noscript_js));
    (structure * (0.25 + 0.75 * little_text)).clamp(0.0, 1.0)
}

fn is_empty(el: ElementRef<'_>) -> bool {
    el.children().all(|c| match c.value() {
        Node::Text(t) => t.trim().is_empty(),
        Node::Element(_) => false,
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_shell_scores_high() {
        let script = "var x = 1;".repeat(500);
        let html = format!(
            "<html><body><div id=\"root\"></div><noscript>You need to enable JavaScript to run this app.</noscript><script>{script}</script></body></html>"
        );
        assert!(looks_client_rendered(&html) > 0.9);
        let external = r#"<body><div id="app"> </div><script src="/bundle.js"></script></body>"#;
        assert!(looks_client_rendered(external) >= 0.5);
    }

    #[test]
    fn text_pages_score_low() {
        let html = format!(
            "<body><article><p>{}</p></article><noscript>Please enable JavaScript for comments.</noscript><script>{}</script></body>",
            "Plenty of words here. ".repeat(60),
            "x".repeat(4000)
        );
        assert!(looks_client_rendered(&html) <= 0.25);
        assert!(looks_client_rendered("") < 0.01);
        assert!(looks_client_rendered("<p>short</p>") < 0.01);
    }

    #[test]
    fn server_rendered_app_root_is_not_empty() {
        let html = format!(
            "<body><div id=\"__next\"><main><p>{}</p></main></div><script src=\"/_next/app.js\"></script></body>",
            "Rendered on the server. ".repeat(40)
        );
        assert!(looks_client_rendered(&html) < 0.3);
    }
}
