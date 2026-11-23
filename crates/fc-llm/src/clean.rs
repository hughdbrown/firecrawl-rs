//! `onlyCleanContent`: an LLM pass that removes residual boilerplate from Markdown.
//!
//! The model is not asked to rewrite the page. The Markdown is split into numbered blocks, the
//! model returns the numbers of the boilerplate blocks, and those blocks are deleted. So the
//! output is always a subsequence of the input: headings, lists, tables, code blocks, image
//! references and links are preserved byte for byte, and a page cannot make the model *add*
//! text to the result.
//!
//! The pass is skipped with a warning, and the original Markdown kept, when:
//!
//! - the Markdown does not fit the model's context in one request, or listing its blocks could
//!   exceed the model's output token limit (the documented skip condition);
//! - the model's reply is unusable after the allowed repairs;
//! - the reply would delete more than [`MAX_REMOVED_FRACTION`] of the page, which is treated as
//!   a malfunction (or an injected instruction) rather than cleaning.
//!
//! Upstream documents `onlyCleanContent` as **not supported on zero-data-retention requests**;
//! the integrator must reject that combination before calling [`clean_content`].

use serde_json::{Value, json};

use crate::chunk::estimate_tokens;
use crate::client::LlmClient;
use crate::error::LlmError;
use crate::outcome::{Outcome, with_deadline};
use crate::prompt::{DATA_RULES, system_message, user_message};
use crate::settings::LlmSettings;
use crate::structured::generate_structured;

/// Largest share of the page (by bytes) the pass may delete.
pub const MAX_REMOVED_FRACTION: f64 = 0.6;

/// Prefix of the warning used when the pass is skipped.
pub const CLEAN_SKIPPED_WARNING: &str = "onlyCleanContent was skipped";

const RULES: &str = "You clean web pages that were converted to Markdown. The content is split \
into numbered blocks, each introduced by a line of the form `[block N]`. Identify the blocks that \
are boilerplate rather than the page's own content: cookie and consent banners, advertisements, \
social-share widgets, breadcrumbs, newsletter sign-ups, comment sections, related-article lists, \
navigation menus and footers. Keep everything that belongs to the main content, including \
headings, lists, tables, code blocks, images and links. When unsure, keep the block.";

const INSTRUCTIONS: &str = "Reply with one JSON object {\"remove\": [N, ...]} listing the numbers \
of the boilerplate blocks, or {\"remove\": []} if there are none.";

/// Split Markdown into blocks at blank lines, keeping fenced code blocks whole. Blocks are
/// contiguous byte ranges covering the whole input.
fn blocks(markdown: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut offset = 0usize;
    let mut in_fence = false;
    let mut pending_break = false;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim();
        if pending_break && !trimmed.is_empty() {
            out.push((start, offset));
            start = offset;
            pending_break = false;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if trimmed.is_empty() && !in_fence && offset > start {
            pending_break = true;
        }
        offset += line.len();
    }
    if offset > start {
        out.push((start, offset));
    }
    out.retain(|(from, to)| !markdown[*from..*to].trim().is_empty());
    out
}

fn skipped(reason: &str, usage: crate::client::Usage) -> Outcome<Option<String>> {
    Outcome {
        value: None,
        warnings: vec![format!(
            "{CLEAN_SKIPPED_WARNING}: {reason}; the original markdown is returned"
        )],
        usage,
    }
}

/// Remove boilerplate blocks from `markdown`.
///
/// Returns `Some(cleaned)` when the pass ran, or `None` plus a warning starting with
/// [`CLEAN_SKIPPED_WARNING`] when it was skipped and the caller must keep the original.
///
/// # Errors
/// Endpoint/transport errors and the inference deadline. An unusable model reply is a skip, not
/// an error.
pub async fn clean_content(
    client: &dyn LlmClient,
    markdown: &str,
    settings: &LlmSettings,
) -> Result<Outcome<Option<String>>, LlmError> {
    let none = crate::client::Usage::default();
    let ranges = blocks(markdown);
    if ranges.is_empty() {
        return Ok(Outcome {
            value: Some(String::new()),
            warnings: Vec::new(),
            usage: none,
        });
    }
    let mut numbered = String::with_capacity(markdown.len() + ranges.len() * 12);
    for (index, (from, to)) in ranges.iter().enumerate() {
        numbered.push_str(&format!("[block {}]\n", index + 1));
        numbered.push_str(markdown[*from..*to].trim_end());
        numbered.push_str("\n\n");
    }
    let overhead =
        estimate_tokens(RULES) + estimate_tokens(DATA_RULES) + estimate_tokens(INSTRUCTIONS) + 64;
    if estimate_tokens(&numbered) > settings.content_budget(overhead) {
        return Ok(skipped(
            "the markdown exceeds what the cleaning model can process in one request",
            none,
        ));
    }
    // Worst case the reply lists every block: about two tokens per number, plus the wrapper.
    if ranges.len() * 2 + 16 > settings.reserved_output_tokens() {
        return Ok(skipped(
            "the markdown exceeds the cleaning model's output token limit",
            none,
        ));
    }

    let schema = json!({
        "type": "object",
        "properties": {"remove": {"type": "array", "items": {"type": "integer", "minimum": 1}}},
        "required": ["remove"]
    });
    let count = ranges.len();
    let validate = move |value: Value| -> Result<Vec<usize>, Vec<String>> {
        let Some(list) = value.get("remove").and_then(Value::as_array) else {
            return Err(vec![
                "/remove: an array of block numbers is required".into(),
            ]);
        };
        let mut remove = Vec::with_capacity(list.len());
        for entry in list {
            match entry.as_u64().and_then(|n| usize::try_from(n).ok()) {
                Some(n) if (1..=count).contains(&n) => remove.push(n - 1),
                _ => {
                    return Err(vec![format!(
                        "/remove: every entry must be a block number from 1 to {count}"
                    )]);
                }
            }
        }
        Ok(remove)
    };
    let messages = vec![
        system_message(RULES),
        user_message(INSTRUCTIONS, &[("CONTENT", numbered.trim_end())]),
    ];
    let result = with_deadline(
        settings,
        generate_structured(
            client,
            messages,
            "boilerplate_blocks",
            &schema,
            settings,
            &validate,
        ),
    )
    .await;
    let structured = match result {
        Ok(structured) => structured,
        Err(LlmError::NonConforming { .. }) => {
            return Ok(skipped(
                "the cleaning model returned an unusable reply",
                none,
            ));
        }
        Err(error) => return Err(error),
    };
    let remove = structured.value;
    let removed_bytes: usize = ranges
        .iter()
        .enumerate()
        .filter(|(index, _)| remove.contains(index))
        .map(|(_, (from, to))| to - from)
        .sum();
    let total_bytes: usize = ranges.iter().map(|(from, to)| to - from).sum();
    if removed_bytes as f64 > total_bytes as f64 * MAX_REMOVED_FRACTION {
        return Ok(skipped(
            "the cleaning model marked most of the page as boilerplate",
            structured.usage,
        ));
    }
    let cleaned: String = ranges
        .iter()
        .enumerate()
        .filter(|(index, _)| !remove.contains(index))
        .map(|(_, (from, to))| &markdown[*from..*to])
        .collect();
    Ok(Outcome {
        value: Some(cleaned.trim_end().to_string()),
        warnings: Vec::new(),
        usage: structured.usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ScriptedLlm;

    const PAGE: &str = "We use cookies. [Accept](#)\n\n# Real Title\n\nFirst paragraph with a \
        [link](https://a.example/x).\n\n```rust\nfn main() {}\n\n// blank line above stays in the block\n```\n\n\
        | a | b |\n|---|---|\n| 1 | 2 |\n\n![chart](https://a.example/c.png)\n\nShare on: Twitter Facebook\n\n\
        Subscribe to our newsletter!\n";

    #[test]
    fn blocks_split_on_blank_lines_and_keep_code_fences_whole() {
        let ranges = blocks(PAGE);
        let texts: Vec<&str> = ranges
            .iter()
            .map(|(a, b)| PAGE[*a..*b].trim_end())
            .collect();
        assert_eq!(texts.len(), 8);
        assert_eq!(texts[0], "We use cookies. [Accept](#)");
        assert!(texts[3].starts_with("```rust") && texts[3].ends_with("```"));
        assert_eq!(texts[7], "Subscribe to our newsletter!");
        let rejoined: String = ranges.iter().map(|(a, b)| &PAGE[*a..*b]).collect();
        assert_eq!(rejoined, PAGE);
        assert!(blocks("\n\n  \n").is_empty());
    }

    #[tokio::test]
    async fn removes_only_the_blocks_the_model_names() {
        let llm = ScriptedLlm::new().reply(r#"{"remove": [1, 7, 8]}"#);
        let out = clean_content(&llm, PAGE, &LlmSettings::default())
            .await
            .unwrap();
        let cleaned = out.value.unwrap();
        assert!(out.warnings.is_empty());
        assert_eq!(out.usage.calls, 1);
        assert!(!cleaned.contains("cookies"));
        assert!(!cleaned.contains("Share on"));
        assert!(!cleaned.contains("newsletter"));
        // Everything else is preserved byte for byte, in order.
        for kept in [
            "# Real Title\n\n",
            "[link](https://a.example/x)",
            "```rust\nfn main() {}\n\n// blank line above stays in the block\n```",
            "| a | b |\n|---|---|\n| 1 | 2 |",
            "![chart](https://a.example/c.png)",
        ] {
            assert!(cleaned.contains(kept), "missing {kept:?} in {cleaned:?}");
        }
        assert!(
            PAGE.contains(&cleaned),
            "the result is a contiguous-or-shorter subsequence"
        );
        let user = &llm.requests()[0].messages[1].content;
        assert!(user.contains("<<<UNTRUSTED_CONTENT_BEGIN "));
        assert!(user.contains("[block 8]\nSubscribe to our newsletter!"));
    }

    #[tokio::test]
    async fn nothing_to_remove_returns_the_page_unchanged() {
        let llm = ScriptedLlm::new().reply(r#"{"remove": []}"#);
        let out = clean_content(&llm, PAGE, &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value.unwrap(), PAGE.trim_end());
    }

    #[tokio::test]
    async fn skips_with_a_warning_when_the_page_exceeds_the_model_limits() {
        let llm = ScriptedLlm::new();
        // Too long for one request.
        let long = "A paragraph of real content.\n\n".repeat(400);
        let small_context = LlmSettings {
            max_context_tokens: 1000,
            ..LlmSettings::default()
        };
        let out = clean_content(&llm, &long, &small_context).await.unwrap();
        assert_eq!(out.value, None, "the caller keeps the original markdown");
        assert!(out.warnings[0].starts_with(CLEAN_SKIPPED_WARNING));
        assert!(out.warnings[0].contains("original markdown"));

        // Fits the context, but the reply could exceed the output token limit.
        let many_blocks = "x\n\n".repeat(200);
        let small_output = LlmSettings {
            max_output_tokens: 64,
            ..LlmSettings::default()
        };
        let out = clean_content(&llm, &many_blocks, &small_output)
            .await
            .unwrap();
        assert_eq!(out.value, None);
        assert!(out.warnings[0].contains("output token limit"));
        assert!(
            llm.requests().is_empty(),
            "a skipped pass makes no model call"
        );
    }

    #[tokio::test]
    async fn skips_when_the_reply_is_unusable_or_destructive() {
        // Out-of-range block numbers, twice (one repair allowed by default).
        let llm = ScriptedLlm::new()
            .reply(r#"{"remove": [99]}"#)
            .reply(r#"{"remove": "all"}"#);
        let out = clean_content(&llm, PAGE, &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value, None);
        assert!(out.warnings[0].contains("unusable reply"));

        // A reply that would delete nearly everything is not applied.
        let llm = ScriptedLlm::new().reply(r#"{"remove": [1, 2, 3, 4, 5, 6, 7]}"#);
        let out = clean_content(&llm, PAGE, &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value, None);
        assert!(out.warnings[0].contains("most of the page"));
        assert_eq!(out.usage.calls, 1);
    }

    #[tokio::test]
    async fn endpoint_errors_propagate_and_empty_input_is_a_no_op() {
        let llm = ScriptedLlm::new().fail(LlmError::Timeout("60s".into()));
        assert!(matches!(
            clean_content(&llm, PAGE, &LlmSettings::default()).await,
            Err(LlmError::Timeout(_))
        ));
        let llm = ScriptedLlm::new();
        let out = clean_content(&llm, " \n", &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value.as_deref(), Some(""));
        assert!(llm.requests().is_empty());
    }
}
