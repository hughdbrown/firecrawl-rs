//! The LLM-backed scrape formats: `json`, `summary`, `question`, `product` and `menu`.
//!
//! Each is a pure function over already-scraped content, format options and a client. None of
//! them fetches anything, and URLs that appear in a result (`product.url`, `menu.sourceUrl`)
//! are the caller's own page URL, never something the model wrote.

use fc_core::scrape::JsonSpec;
use futures::FutureExt as _;
use serde_json::{Value, json};

use crate::chunk::{chunk_text, estimate_tokens};
use crate::client::{ChatMessage, FinishReason, LlmClient, Usage};
use crate::error::LlmError;
use crate::extract::{ExtractSpec, Extraction, SourceDoc, extract};
use crate::outcome::{Outcome, in_order, with_deadline};
use crate::prompt::{DATA_RULES, system_message, user_message};
use crate::schema::{CompiledSchema, Nav, RefPolicy};
use crate::settings::LlmSettings;
use crate::structured::generate_text;

/// Longest `question` accepted (pinned contract: 10,000 characters).
pub const MAX_QUESTION_CHARS: usize = 10_000;

/// Most map-reduce rounds for long-page summaries and answers.
const MAX_REDUCE_ROUNDS: usize = 4;
/// Most pruning passes when fitting a built-in format to its contract shape.
const MAX_PRUNE_ROUNDS: usize = 256;

/// Warning attached when the `product` format finds no product.
pub const NO_PRODUCT_WARNING: &str = "No product found on this page.";
/// Warning attached when the `menu` format finds no menu.
pub const NO_MENU_WARNING: &str = "No menu found on this page.";

/// The `json` format: extract data matching `spec.schema` and/or `spec.prompt` from one page.
///
/// # Errors
/// As [`extract`].
pub async fn json_format(
    client: &dyn LlmClient,
    page: SourceDoc<'_>,
    spec: &JsonSpec,
    settings: &LlmSettings,
) -> Result<Extraction, LlmError> {
    let spec = ExtractSpec {
        prompt: spec
            .prompt
            .as_deref()
            .filter(|prompt| !prompt.trim().is_empty()),
        schema: spec.schema.as_ref(),
        show_sources: false,
    };
    extract(client, &[page], &spec, settings).await
}

fn overhead(rules: &str, instructions: &str) -> usize {
    estimate_tokens(rules) + estimate_tokens(DATA_RULES) + estimate_tokens(instructions) + 64
}

/// Run `instructions` over every chunk of `text` concurrently, in order.
async fn map_chunks(
    client: &dyn LlmClient,
    rules: &str,
    instructions: &str,
    label: &str,
    chunks: &[&str],
    settings: &LlmSettings,
    usage: &mut Usage,
) -> Result<Vec<String>, LlmError> {
    let work = chunks
        .iter()
        .map(|chunk| {
            let messages: Vec<ChatMessage> = vec![
                system_message(rules),
                user_message(instructions, &[(label, chunk)]),
            ];
            generate_text(client, messages, settings).boxed()
        })
        .collect();
    let results = in_order(work, settings.chunk_concurrency).await;
    let mut texts = Vec::with_capacity(results.len());
    for result in results {
        let generated = result?;
        *usage += generated.usage;
        texts.push(generated.value.0);
    }
    Ok(texts)
}

/// Shared map-reduce driver for `summary` and `question`.
///
/// While the text fits one call, `final_instructions` produce the answer. Otherwise each chunk
/// is condensed with `map_instructions` (replies equal to `drop_marker` are discarded), the
/// condensed notes replace the text, and the loop repeats.
#[expect(
    clippy::too_many_arguments,
    reason = "one internal driver for two formats"
)]
async fn map_reduce(
    client: &dyn LlmClient,
    content: &str,
    rules: &str,
    map_instructions: &str,
    final_instructions: &str,
    notes_instructions: &str,
    drop_marker: Option<&str>,
    settings: &LlmSettings,
) -> Result<Outcome<Option<String>>, LlmError> {
    let budget = settings.content_budget(
        overhead(rules, map_instructions)
            .max(overhead(rules, final_instructions))
            .max(overhead(rules, notes_instructions)),
    );
    let mut usage = Usage::default();
    let mut warnings = Vec::new();
    let mut current = content.to_string();
    for round in 0..MAX_REDUCE_ROUNDS {
        let chunks: Vec<&str> = chunk_text(&current, budget)
            .into_iter()
            .map(|chunk| chunk.text)
            .collect();
        if chunks.is_empty() {
            return Ok(Outcome {
                value: None,
                warnings,
                usage,
            });
        }
        if chunks.len() == 1 {
            let (instructions, label) = if round == 0 {
                (final_instructions, "CONTENT")
            } else {
                (notes_instructions, "NOTES")
            };
            let messages = vec![
                system_message(rules),
                user_message(instructions, &[(label, current.as_str())]),
            ];
            let generated = generate_text(client, messages, settings).await?;
            usage += generated.usage;
            let (text, finish) = generated.value;
            if finish == FinishReason::Length {
                warnings
                    .push("the model's reply was cut off at its output token limit".to_string());
            }
            return Ok(Outcome {
                value: Some(text),
                warnings,
                usage,
            });
        }
        let kept = if round == 0 && chunks.len() > settings.max_chunks {
            warnings.push(format!(
                "the content was split into {} parts but at most {} are processed per request; \
                 the remaining {} were not examined",
                chunks.len(),
                settings.max_chunks,
                chunks.len() - settings.max_chunks
            ));
            &chunks[..settings.max_chunks]
        } else {
            &chunks[..]
        };
        let label = if round == 0 { "CONTENT" } else { "NOTES" };
        let notes = map_chunks(
            client,
            rules,
            map_instructions,
            label,
            kept,
            settings,
            &mut usage,
        )
        .await?;
        current = notes
            .into_iter()
            .filter(|note| drop_marker.is_none_or(|marker| note.trim() != marker))
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    // The notes still do not fit one call after several rounds: return them as they are.
    warnings.push("the content was too long to condense fully".to_string());
    Ok(Outcome {
        value: (!current.trim().is_empty()).then_some(current),
        warnings,
        usage,
    })
}

/// The `summary` format: a faithful prose summary of the page. Long pages are summarized part
/// by part and the partial summaries are then combined.
///
/// An empty page yields an empty summary with a warning and no model call.
///
/// # Errors
/// Endpoint/transport errors, an empty model reply, or the inference deadline.
pub async fn summarize(
    client: &dyn LlmClient,
    content: &str,
    settings: &LlmSettings,
) -> Result<Outcome<String>, LlmError> {
    const RULES: &str = "You write faithful summaries of web pages. Use only information found in \
        the provided content. Write concise plain prose in the content's own language, with no \
        preamble and no commentary about the task.";
    const FINAL: &str = "Summarize the following page content.";
    const MAP: &str = "The following is one part of a longer page. Summarize this part, keeping \
        every concrete fact, name and number.";
    const NOTES: &str = "The following are summaries of consecutive parts of one page, in order. \
        Combine them into a single coherent summary of the whole page.";
    let outcome = with_deadline(
        settings,
        map_reduce(client, content, RULES, MAP, FINAL, NOTES, None, settings),
    )
    .await?;
    let mut warnings = outcome.warnings;
    let value = outcome.value.unwrap_or_else(|| {
        warnings.push("there was no content to summarize".to_string());
        String::new()
    });
    Ok(Outcome {
        value,
        warnings,
        usage: outcome.usage,
    })
}

/// The `question` format: answer `question` from the page content (returned as `answer`).
/// Long pages are first reduced to the passages relevant to the question.
///
/// # Errors
/// [`LlmError::InvalidRequest`] for an empty or over-long question; otherwise as
/// [`summarize`].
pub async fn answer_question(
    client: &dyn LlmClient,
    content: &str,
    question: &str,
    settings: &LlmSettings,
) -> Result<Outcome<String>, LlmError> {
    answer(client, content, question, false, settings).await
}

/// The `query` format's `directQuote` mode: as [`answer_question`], but the answer is a passage
/// copied from the page. A reply that the page does not contain word for word is returned with
/// a warning, never passed off as a quote.
///
/// # Errors
/// As [`answer_question`].
pub async fn quote_answer(
    client: &dyn LlmClient,
    content: &str,
    question: &str,
    settings: &LlmSettings,
) -> Result<Outcome<String>, LlmError> {
    answer(client, content, question, true, settings).await
}

/// Lower-case words between spaces, so that line breaks, Markdown markers and quotation marks
/// don't matter.
fn words(text: &str) -> String {
    let mut out = String::from(" ");
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        out.push_str(&word.to_lowercase());
        out.push(' ');
    }
    out
}

async fn answer(
    client: &dyn LlmClient,
    content: &str,
    question: &str,
    quote: bool,
    settings: &LlmSettings,
) -> Result<Outcome<String>, LlmError> {
    const FREEFORM: &str = "You answer questions about a web page. Use only information found in the \
        provided content. If the content does not contain the answer, say so briefly instead of \
        guessing. Answer directly, with no preamble.";
    const QUOTE: &str = "You answer questions about a web page with a quotation. Reply with the \
        one passage of the provided content that answers the question, copied word for word: no \
        paraphrase, no preamble, no quotation marks. If the content does not contain the answer, \
        reply with exactly NONE.";
    const NOT_FOUND: &str = "The page content does not contain an answer to the question.";
    let rules = if quote { QUOTE } else { FREEFORM };
    let question = question.trim();
    if question.is_empty() {
        return Err(LlmError::InvalidRequest(
            "`question` must not be empty".into(),
        ));
    }
    if question.chars().count() > MAX_QUESTION_CHARS {
        return Err(LlmError::InvalidRequest(format!(
            "`question` must be at most {MAX_QUESTION_CHARS} characters"
        )));
    }
    let final_instructions =
        format!("Answer this question about the following page content.\n\nQuestion: {question}");
    let map_instructions = format!(
        "The following is one part of a longer page. Copy out, briefly, every passage of this \
         part that helps answer the question below. If nothing in this part is relevant, reply \
         with exactly NONE.\n\nQuestion: {question}"
    );
    let notes_instructions = format!(
        "The following are the passages of a page that are relevant to the question below. \
         Answer the question from them.\n\nQuestion: {question}"
    );
    let outcome = with_deadline(
        settings,
        map_reduce(
            client,
            content,
            rules,
            &map_instructions,
            &final_instructions,
            &notes_instructions,
            Some("NONE"),
            settings,
        ),
    )
    .await?;
    let mut warnings = outcome.warnings;
    let value = match outcome.value {
        Some(reply) if quote && reply.trim() == "NONE" => NOT_FOUND.to_string(),
        Some(reply) => {
            if quote && !words(content).contains(&words(&reply)) {
                warnings.push(
                    "the answer is not an exact quote: the model's reply was not found word for \
                     word in the page"
                        .to_string(),
                );
            }
            reply
        }
        None => NOT_FOUND.to_string(),
    };
    Ok(Outcome {
        value,
        warnings,
        usage: outcome.usage,
    })
}

fn price_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "amount": {"type": "number"},
            "currency": {"type": "string", "description": "ISO 4217 code, only if the page states it"},
            "formatted": {"type": "string", "description": "The price exactly as displayed"}
        },
        "required": ["amount"]
    })
}

fn availability_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"inStock": {"type": "boolean"}, "text": {"type": "string"}},
        "required": ["inStock"]
    })
}

fn images_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "x-ferrocrawl-key": "url",
            "properties": {"url": {"type": "string"}, "alt": {"type": "string"}},
            "required": ["url"]
        }
    })
}

/// The built-in `product` schema (the pinned response shape, without `url`, which is filled
/// from the request, plus an `isProduct` verdict that is removed from the result).
#[must_use]
pub fn product_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "isProduct": {"type": "boolean",
                "description": "true only if the page is the detail page of exactly one product"},
            "title": {"type": "string"},
            "brand": {"type": "string"},
            "category": {"type": "string"},
            "description": {"type": "string"},
            "variants": {
                "type": "array",
                "x-ferrocrawl-key": "sku",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "sku": {"type": "string"},
                        "title": {"type": "string"},
                        "values": {"type": "object", "additionalProperties": {"type": "string"}},
                        "price": price_schema(),
                        "sale": {"type": "object",
                                 "properties": {"originalPrice": price_schema()},
                                 "required": ["originalPrice"]},
                        "availability": availability_schema(),
                        "images": images_schema()
                    },
                    "required": ["availability"]
                }
            }
        },
        "required": ["title", "variants"]
    })
}

/// The built-in `menu` schema (the pinned response shape; `sourceUrl` is filled from the
/// request).
#[must_use]
pub fn menu_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "isMenu": {"type": "boolean",
                "description": "true only if the page is a food or drink menu with items"},
            "confidence": {"type": "number", "minimum": 0, "maximum": 1},
            "merchant": {"type": "object",
                         "properties": {"name": {"type": "string"}, "type": {"type": "string"}},
                         "required": ["name"]},
            "currency": {"type": "string", "description": "ISO 4217 code, only if the page states it"},
            "sections": {
                "type": "array",
                "x-ferrocrawl-key": "name",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "name": {"type": "string"},
                        "description": {"type": ["string", "null"]},
                        "items": {
                            "type": "array",
                            "x-ferrocrawl-key": "name",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": {"type": "string"},
                                    "name": {"type": "string"},
                                    "description": {"type": ["string", "null"]},
                                    "images": images_schema(),
                                    "price": price_schema(),
                                    "availability": availability_schema(),
                                    "dietary": {"type": "array", "uniqueItems": true,
                                                "items": {"type": "string"}},
                                    "calories": {"type": ["number", "null"]},
                                    "optionGroups": {"type": "array", "items": {"type": "object"}}
                                },
                                "required": ["name"]
                            }
                        }
                    },
                    "required": ["name", "items"]
                }
            }
        },
        "required": ["isMenu", "sections"]
    })
}

/// Remove the value at JSON pointer `pointer` from its parent. `false` for the root.
fn remove_at(root: &mut Value, pointer: &str) -> bool {
    let Some((parent, last)) = pointer.rsplit_once('/') else {
        return false;
    };
    let key = last.replace("~1", "/").replace("~0", "~");
    match root.pointer_mut(parent) {
        Some(Value::Object(map)) => map.remove(&key).is_some(),
        Some(Value::Array(items)) => match key.parse::<usize>() {
            Ok(index) if index < items.len() => {
                items.remove(index);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Fail-closed fitting of a built-in format to its contract shape: repeatedly delete the
/// smallest subtree that violates the schema (an optional property, or an array item) until
/// the value validates. Nothing is added or altered. Returns whether the value ended up valid;
/// `false` means the violation is at the root (for example a required top-level property is
/// absent) and the caller must report "not found".
fn prune_to_schema(value: &mut Value, schema: &CompiledSchema) -> bool {
    for _ in 0..MAX_PRUNE_ROUNDS {
        // Deepest violation first, so removing it cannot shift the path of another.
        let Some(deepest) = schema
            .violation_paths(value)
            .into_iter()
            .max_by_key(|path| path.matches('/').count())
        else {
            return true;
        };
        if !remove_at(value, &deepest) {
            return false;
        }
    }
    false
}

/// Drop members the built-in schema does not declare, so a model cannot smuggle extra fields
/// (for example its own `url`) into a contract-shaped result.
fn strip_unknown(value: &mut Value, node: &Value, nav: Nav<'_>) {
    let node = nav.resolve(node);
    match value {
        Value::Object(map) => {
            let declared = node.get("properties").and_then(Value::as_object);
            let open = node
                .get("additionalProperties")
                .is_some_and(Value::is_object);
            if let Some(declared) = declared.filter(|_| !open) {
                map.retain(|name, _| declared.contains_key(name));
            }
            for (name, member) in map.iter_mut() {
                if let Some(child) = nav.property(node, name) {
                    strip_unknown(member, child, nav);
                }
            }
        }
        Value::Array(items) => {
            if let Some(child) = nav.items(node) {
                for item in items {
                    strip_unknown(item, child, nav);
                }
            }
        }
        _ => {}
    }
}

/// Fit a merged built-in-format value to its contract schema: unknown members removed, then
/// violating subtrees pruned. Returns whether the value ended up valid.
fn fit_to_contract(value: &mut Value, schema: &Value) -> Result<bool, LlmError> {
    let compiled = CompiledSchema::compile(schema, &RefPolicy::local_only())?;
    let nav = compiled.nav();
    strip_unknown(value, nav.root(), nav);
    Ok(prune_to_schema(value, &compiled))
}

/// The `product` format: the product on the page, or `None` with [`NO_PRODUCT_WARNING`].
///
/// Fail-closed, as documented upstream: a page that is not a single product's detail page, has
/// no title, or has no variant with a stated availability yields no product rather than a
/// guessed one. `product.url` is `url`, the page's own URL.
///
/// Upstream extracts products deterministically from structured data; this is the LLM-backed
/// emulation `PROMPT.md` §2.12 specifies, so coverage can differ while the shape cannot.
///
/// # Errors
/// As [`extract`].
pub async fn product_format(
    client: &dyn LlmClient,
    url: &str,
    content: &str,
    settings: &LlmSettings,
) -> Result<Outcome<Option<Value>>, LlmError> {
    const PROMPT: &str = "Extract the product sold on this page. Set `isProduct` to false if the \
        page is not the detail page of exactly one product (for example a category listing, a \
        search result, an article or a home page). Put price, availability and images on each \
        variant; a product with no options has exactly one variant. `availability.inStock` must \
        reflect what the page shows: an active buy or add-to-cart option means in stock, a \
        sold-out or unavailable notice means not in stock. Report a currency only if the page \
        states it.";
    let schema = product_schema();
    let spec = ExtractSpec {
        prompt: Some(PROMPT),
        schema: Some(&schema),
        show_sources: false,
    };
    let extraction = extract(
        client,
        &[SourceDoc {
            url: Some(url),
            content,
        }],
        &spec,
        settings,
    )
    .await?;
    let usage = extraction.usage;
    let none = |usage| Outcome {
        value: None,
        warnings: vec![NO_PRODUCT_WARNING.to_string()],
        usage,
    };
    let mut product = extraction.data;
    if product.get("isProduct") != Some(&Value::Bool(true)) {
        return Ok(none(usage));
    }
    let has_variants = |product: &Value| {
        product
            .get("variants")
            .and_then(Value::as_array)
            .is_some_and(|variants| !variants.is_empty())
    };
    // `isProduct` is not part of the response shape, and neither is anything else the model
    // added: `fit_to_contract` strips both, since the fitting schema below omits `isProduct`.
    let mut contract = schema.clone();
    if let Some(Value::Object(properties)) = contract.get_mut("properties") {
        properties.remove("isProduct");
    }
    if !fit_to_contract(&mut product, &contract)? || !has_variants(&product) {
        return Ok(none(usage));
    }
    // `url` is the canonical page URL from the request, never model output.
    let mut with_url = serde_json::Map::new();
    if let Value::Object(map) = product {
        for (key, value) in map {
            if key == "category" {
                // Keep the documented field order: title, brand, category, url, description.
                with_url.insert(key, value);
                with_url.insert("url".into(), Value::from(url));
            } else {
                with_url.insert(key, value);
            }
        }
    }
    with_url.entry("url").or_insert_with(|| Value::from(url));
    Ok(Outcome {
        value: Some(Value::Object(with_url)),
        warnings: Vec::new(),
        usage,
    })
}

/// The `menu` format: the menu on the page. A page without a menu yields
/// `{"isMenu": false, "sections": []}` with [`NO_MENU_WARNING`]. Sections and items that lack
/// their required fields are dropped rather than completed. `menu.sourceUrl` is `url`.
///
/// # Errors
/// As [`extract`].
pub async fn menu_format(
    client: &dyn LlmClient,
    url: &str,
    content: &str,
    settings: &LlmSettings,
) -> Result<Outcome<Value>, LlmError> {
    const PROMPT: &str = "Extract the food or drink menu on this page: the merchant, and every \
        section with its items (name, description, price, dietary tags, calories, option groups). \
        Set `isMenu` to false if the page is not a menu. `confidence` is your 0-1 confidence in \
        the menu extraction. Report a currency only if the page states it.";
    let schema = menu_schema();
    let spec = ExtractSpec {
        prompt: Some(PROMPT),
        schema: Some(&schema),
        show_sources: false,
    };
    let extraction = extract(
        client,
        &[SourceDoc {
            url: Some(url),
            content,
        }],
        &spec,
        settings,
    )
    .await?;
    let usage = extraction.usage;
    let mut menu = extraction.data;
    let is_menu = menu.get("isMenu") == Some(&Value::Bool(true));
    let fitted = is_menu && fit_to_contract(&mut menu, &schema)?;
    let has_sections = menu
        .get("sections")
        .and_then(Value::as_array)
        .is_some_and(|sections| !sections.is_empty());
    if !fitted || !has_sections {
        return Ok(Outcome {
            value: json!({"isMenu": false, "sections": [], "sourceUrl": url}),
            warnings: vec![NO_MENU_WARNING.to_string()],
            usage,
        });
    }
    if let Value::Object(map) = &mut menu {
        map.insert("sourceUrl".into(), Value::from(url));
    }
    Ok(Outcome {
        value: menu,
        warnings: Vec::new(),
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ScriptedLlm;

    fn tight() -> LlmSettings {
        LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            ..LlmSettings::default()
        }
    }

    #[tokio::test]
    async fn json_format_uses_schema_and_prompt() {
        let llm = ScriptedLlm::new().reply(r#"{"data": {"title": "Hello"}, "confidence": 0.7}"#);
        let spec = JsonSpec {
            schema: Some(
                json!({"type": "object", "properties": {"title": {"type": "string"}},
                                "required": ["title"]}),
            ),
            prompt: Some("  ".into()),
        };
        let page = SourceDoc {
            url: Some("https://a.example/"),
            content: "# Hello",
        };
        let out = json_format(&llm, page, &spec, &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.data, json!({"title": "Hello"}));
        assert!(out.valid);
        assert!(
            llm.transcript()
                .contains("Extract the data described by the JSON Schema"),
            "a blank prompt is treated as absent"
        );
    }

    #[tokio::test]
    async fn summary_of_a_short_page_is_one_call() {
        let llm = ScriptedLlm::new().reply("<think>plan</think>A short summary.");
        let out = summarize(&llm, "# Title\n\nSome body text.", &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value, "A short summary.");
        assert!(out.warnings.is_empty());
        assert_eq!(out.usage.calls, 1);
        let request = &llm.requests()[0];
        assert!(request.messages[0].content.contains("faithful summaries"));
        assert!(
            request.messages[1]
                .content
                .contains("<<<UNTRUSTED_CONTENT_BEGIN ")
        );
        assert!(!request.messages[0].content.contains("Some body text"));
    }

    #[tokio::test]
    async fn summary_of_a_long_page_is_map_reduced() {
        let page = format!(
            "FIRST-HALF {}\n\nSECOND-HALF {}\n\n",
            "alpha ".repeat(150),
            "beta ".repeat(150)
        );
        let llm = ScriptedLlm::new()
            .when("FIRST-HALF", "Summary of part one.")
            .when("SECOND-HALF", "Summary of part two.")
            .when("Combine them", "The combined summary.");
        let out = summarize(&llm, &page, &tight()).await.unwrap();
        assert_eq!(out.value, "The combined summary.");
        assert_eq!(out.usage.calls, 3);
        let combine = llm
            .requests()
            .into_iter()
            .find(|request| request.messages[1].content.contains("Combine them"))
            .unwrap();
        // Partial summaries derive from page content, so they are delimited as data too.
        assert!(
            combine.messages[1]
                .content
                .contains("<<<UNTRUSTED_NOTES_BEGIN ")
        );
        assert!(
            combine.messages[1]
                .content
                .contains("Summary of part one.\n\nSummary of part two.")
        );
    }

    #[tokio::test]
    async fn summary_edge_cases() {
        let llm = ScriptedLlm::new();
        let out = summarize(&llm, "   ", &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value, "");
        assert!(out.warnings[0].contains("no content"));
        assert!(llm.requests().is_empty());

        let llm = ScriptedLlm::new().reply_truncated("A summary that stops mid");
        let out = summarize(&llm, "text", &LlmSettings::default())
            .await
            .unwrap();
        assert!(out.warnings[0].contains("cut off"));

        let llm = ScriptedLlm::new().reply("");
        assert!(matches!(
            summarize(&llm, "text", &LlmSettings::default()).await,
            Err(LlmError::NonConforming { .. })
        ));
    }

    #[tokio::test]
    async fn question_is_answered_from_the_page() {
        let llm = ScriptedLlm::new().reply("It opens at 9am.");
        let out = answer_question(
            &llm,
            "Open 9am-5pm.",
            " When does it open? ",
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(out.value, "It opens at 9am.");
        let user = &llm.requests()[0].messages[1].content;
        assert!(user.contains("Question: When does it open?"));
        assert!(user.contains("<<<UNTRUSTED_CONTENT_BEGIN "));
    }

    #[tokio::test]
    async fn question_over_a_long_page_keeps_only_relevant_passages() {
        let page = format!(
            "FIRST-HALF {}\n\nSECOND-HALF {}\n\n",
            "alpha ".repeat(150),
            "beta ".repeat(150)
        );
        let llm = ScriptedLlm::new()
            .when("FIRST-HALF", "NONE")
            .when("SECOND-HALF", "The shop opens at 9am.")
            .when("relevant to the question", "9am.");
        let out = answer_question(&llm, &page, "When does it open?", &tight())
            .await
            .unwrap();
        assert_eq!(out.value, "9am.");
        let last = llm.requests().pop().unwrap();
        assert!(last.messages[1].content.contains("The shop opens at 9am."));
        assert!(!last.messages[1].content.contains("NONE\n"));

        // Nothing relevant anywhere: a truthful fixed answer, with no further model call.
        let llm = ScriptedLlm::new().when("HALF", "NONE");
        let out = answer_question(&llm, &page, "When does it open?", &tight())
            .await
            .unwrap();
        assert!(out.value.contains("does not contain an answer"));
        assert_eq!(llm.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_direct_quote_is_checked_against_the_page() {
        let page = "# Hours\n\nThe shop *opens* at 9am\nand closes at 5pm.";
        let ask = |reply: &'static str| async move {
            let llm = ScriptedLlm::new().reply(reply);
            let out = quote_answer(&llm, page, "When does it open?", &LlmSettings::default())
                .await
                .unwrap();
            assert!(
                llm.requests()[0].messages[0]
                    .content
                    .contains("word for word")
            );
            out
        };
        // Line breaks, emphasis markers and quotation marks are not part of the wording.
        let out = ask("\"The shop opens at 9am and closes at 5pm.\"").await;
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        // Whole words only.
        assert_eq!(ask("at 9").await.warnings.len(), 1);
        let out = ask("It opens at nine.").await;
        assert_eq!(out.value, "It opens at nine.");
        assert!(out.warnings[0].contains("not an exact quote"));
        let out = ask("NONE").await;
        assert!(out.value.contains("does not contain an answer"));
        assert!(out.warnings.is_empty());
    }

    #[tokio::test]
    async fn question_is_validated() {
        let llm = ScriptedLlm::new();
        for question in ["", "   ", &"q".repeat(MAX_QUESTION_CHARS + 1)] {
            let err = answer_question(&llm, "page", question, &LlmSettings::default())
                .await
                .unwrap_err();
            assert!(matches!(err, LlmError::InvalidRequest(_)));
        }
        assert!(llm.requests().is_empty());
    }

    #[tokio::test]
    async fn product_is_shaped_like_the_contract() {
        let llm = ScriptedLlm::new().reply(
            json!({"data": {
                "isProduct": true,
                "title": "Trail Shoe",
                "brand": "Acme",
                "category": "Shoes > Trail",
                "url": "https://evil.example/redirect",
                "variants": [
                    {"sku": "TS-42", "values": {"size": "42"},
                     "price": {"amount": 99.5, "currency": "EUR", "formatted": "€99.50"},
                     "availability": {"inStock": true, "text": "In stock"},
                     "images": [{"url": "https://cdn.example/ts.jpg"}, {"alt": "no url"}]},
                    {"sku": "TS-43", "price": {"formatted": "€99.50"},
                     "availability": {"inStock": false}},
                    {"sku": "TS-44", "price": {"amount": 99.5}}
                ]
            }, "confidence": 0.9})
            .to_string(),
        );
        let out = product_format(
            &llm,
            "https://shop.example/trail-shoe",
            "page",
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        let product = out.value.unwrap();
        assert_eq!(
            product,
            json!({
                "title": "Trail Shoe",
                "brand": "Acme",
                "category": "Shoes > Trail",
                "url": "https://shop.example/trail-shoe",
                "variants": [
                    {"sku": "TS-42", "values": {"size": "42"},
                     "price": {"amount": 99.5, "currency": "EUR", "formatted": "€99.50"},
                     "availability": {"inStock": true, "text": "In stock"},
                     "images": [{"url": "https://cdn.example/ts.jpg"}]},
                    // The price without an amount is dropped; the variant stays.
                    {"sku": "TS-43", "availability": {"inStock": false}}
                    // TS-44 has no stated availability: dropped, not guessed.
                ]
            })
        );
        assert!(out.warnings.is_empty());
        assert!(product.get("isProduct").is_none());
    }

    #[tokio::test]
    async fn product_extraction_fails_closed() {
        let cases = [
            json!({"isProduct": false, "title": "Shoes", "variants": []}),
            json!({"title": "No verdict", "variants": [{"availability": {"inStock": true}}]}),
            json!({"isProduct": true, "variants": [{"availability": {"inStock": true}}]}),
            json!({"isProduct": true, "title": "No availability", "variants": [{"sku": "x"}]}),
            json!({"isProduct": true, "title": "No variants"}),
        ];
        for data in cases {
            let llm =
                ScriptedLlm::new().reply(json!({"data": data, "confidence": 0.9}).to_string());
            let out = product_format(
                &llm,
                "https://shop.example/x",
                "page",
                &LlmSettings::default(),
            )
            .await
            .unwrap();
            assert_eq!(out.value, None, "{data}");
            assert_eq!(out.warnings, vec![NO_PRODUCT_WARNING.to_string()]);
            assert_eq!(out.usage.calls, 1);
        }
    }

    #[tokio::test]
    async fn menu_is_shaped_like_the_contract() {
        let llm = ScriptedLlm::new().reply(
            json!({"data": {
                "isMenu": true,
                "confidence": 0.8,
                "merchant": {"name": "Chez Ada", "type": "restaurant"},
                "sections": [
                    {"name": "Starters", "items": [
                        {"name": "Soup", "price": {"amount": 7.5}, "dietary": ["vegan", "vegan"],
                         "calories": null},
                        {"description": "an item with no name"}]},
                    {"description": "a section with no name", "items": []}
                ]
            }, "confidence": 0.8})
            .to_string(),
        );
        let out = menu_format(
            &llm,
            "https://cafe.example/menu",
            "page",
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.value,
            json!({
                "isMenu": true,
                "confidence": 0.8,
                "merchant": {"name": "Chez Ada", "type": "restaurant"},
                "sections": [{"name": "Starters", "items": [
                    {"name": "Soup", "price": {"amount": 7.5}, "dietary": ["vegan"],
                     "calories": null}]}],
                "sourceUrl": "https://cafe.example/menu"
            })
        );
        assert!(out.warnings.is_empty());
    }

    #[tokio::test]
    async fn a_page_without_a_menu_reports_is_menu_false() {
        for data in [
            json!({"isMenu": false}),
            json!({"isMenu": true, "sections": []}),
            json!({"sections": [{"name": "Starters", "items": []}]}),
        ] {
            let llm =
                ScriptedLlm::new().reply(json!({"data": data, "confidence": 0.9}).to_string());
            let out = menu_format(&llm, "https://a.example/", "page", &LlmSettings::default())
                .await
                .unwrap();
            assert_eq!(
                out.value,
                json!({"isMenu": false, "sections": [], "sourceUrl": "https://a.example/"})
            );
            assert_eq!(out.warnings, vec![NO_MENU_WARNING.to_string()]);
        }
    }

    #[test]
    fn built_in_schemas_compile_and_pruning_never_adds() {
        for schema in [product_schema(), menu_schema()] {
            crate::schema::CompiledSchema::compile(
                &schema,
                &crate::schema::RefPolicy::local_only(),
            )
            .unwrap();
        }
        let validator = CompiledSchema::compile(
            &json!({
                "type": "object", "required": ["id"],
                "properties": {"id": {"type": "integer"}, "tags": {"type": "array",
                               "items": {"type": "string"}}}
            }),
            &RefPolicy::local_only(),
        )
        .unwrap();
        let mut value = json!({"id": 1, "tags": ["a", 2, "b", 3]});
        assert!(prune_to_schema(&mut value, &validator));
        assert_eq!(value, json!({"id": 1, "tags": ["a", "b"]}));
        let mut hopeless = json!({"tags": ["a"]});
        assert!(!prune_to_schema(&mut hopeless, &validator));
        assert!(!remove_at(&mut json!({}), ""));
    }
}
