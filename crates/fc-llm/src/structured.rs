//! Structured output: JSON-schema `response_format` when the endpoint supports it, otherwise
//! prompt constraints → validate → up to `max_repair_attempts` repairs.
//!
//! The schema is always written into the prompt as well, so the two modes differ only in the
//! `response_format` field, and an endpoint that accepts the field but ignores it is still
//! caught by validation. Model output is parsed leniently ([`parse_json_output`]) and can never
//! cause a panic: anything unusable becomes a repair turn and, when repairs run out,
//! [`LlmError::NonConforming`].

use serde_json::Value;

use crate::client::{
    ChatMessage, ChatRequest, ChatResponse, FinishReason, LlmClient, ResponseFormat, Usage,
};
use crate::error::LlmError;
use crate::settings::{LlmSettings, StructuredMode};

/// Longest previous reply echoed back to the model in a repair turn.
const REPAIR_ECHO_CHARS: usize = 4000;
/// Most candidate start positions tried when digging JSON out of prose.
const MAX_JSON_CANDIDATES: usize = 64;

/// A validated structured result.
#[derive(Debug, Clone, PartialEq)]
pub struct Structured<T> {
    /// The accepted value.
    pub value: T,
    /// Tokens used, including failed attempts.
    pub usage: Usage,
    /// Repair turns that were needed.
    pub repairs: u32,
}

/// Remove `<think>…</think>` reasoning blocks that some local models put in their content.
#[must_use]
pub fn strip_reasoning(text: &str) -> &str {
    const CLOSE: &str = "</think>";
    match text.rfind(CLOSE) {
        Some(at) => text[at + CLOSE.len()..].trim(),
        None => text.trim(),
    }
}

/// Parse the first JSON value in `text`, ignoring whatever follows it.
fn first_json_value(text: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
}

/// Extract a JSON object or array from model output.
///
/// Accepts bare JSON, JSON in a Markdown code fence, and JSON surrounded by prose or reasoning
/// tags. Scalars are accepted only when the whole reply is the scalar.
///
/// # Errors
/// A short description when no JSON value can be found. Never panics, whatever the input
/// (deeply nested input fails with serde's recursion limit).
pub fn parse_json_output(text: &str) -> Result<Value, String> {
    let text = strip_reasoning(text);
    if text.is_empty() {
        return Err("the reply was empty".into());
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Ok(value);
    }
    let candidates = text
        .char_indices()
        .filter(|(_, c)| matches!(c, '{' | '['))
        .map(|(at, _)| at)
        .take(MAX_JSON_CANDIDATES);
    for at in candidates {
        if let Some(value) = first_json_value(&text[at..]) {
            return Ok(value);
        }
    }
    Err("the reply did not contain a JSON object or array".into())
}

fn schema_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "result".into()
    } else {
        cleaned
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push_str("\n[truncated]");
    }
    out
}

fn repair_message(problems: &[String]) -> ChatMessage {
    let mut text =
        String::from("Your previous reply was not acceptable. Problems found by the validator:\n");
    for problem in problems.iter().take(10) {
        text.push_str("- ");
        text.push_str(problem);
        text.push('\n');
    }
    text.push_str(
        "Reply again with only the corrected JSON value. No commentary, no code fences. Do not \
         invent values to satisfy the validator; leave out anything the source does not state.",
    );
    ChatMessage::user(text)
}

/// Ask `client` for JSON matching `schema`, and accept the first reply that `validate` passes.
///
/// `messages` must already describe the task and the schema. `validate` receives the parsed
/// reply, may normalise it in place, and returns the accepted value or a list of problems to
/// show the model. On problems, the conversation is extended with the model's reply and a
/// repair request, at most `settings.max_repair_attempts` times.
///
/// # Errors
/// - [`LlmError::NonConforming`] when no reply is acceptable within the repair budget;
/// - any transport/endpoint error from the client. An endpoint that rejects `response_format`
///   is retried without it and is not an error.
pub async fn generate_structured<T>(
    client: &dyn LlmClient,
    mut messages: Vec<ChatMessage>,
    name: &str,
    schema: &Value,
    settings: &LlmSettings,
    validate: &(dyn Fn(Value) -> Result<T, Vec<String>> + Sync),
) -> Result<Structured<T>, LlmError> {
    let mut use_format =
        settings.structured_mode == StructuredMode::Auto && client.supports_json_schema();
    let mut usage = Usage::default();
    let mut repairs = 0u32;
    let max_attempts = settings.max_repair_attempts.saturating_add(1);
    let mut attempts = 0u32;
    let mut last_problem = String::from("no reply");

    while attempts < max_attempts {
        let request = ChatRequest {
            messages: messages.clone(),
            response_format: if use_format {
                ResponseFormat::JsonSchema {
                    name: schema_name(name),
                    schema: schema.clone(),
                }
            } else {
                ResponseFormat::Text
            },
            max_output_tokens: Some(settings.max_output_tokens),
            temperature: Some(settings.temperature),
        };
        let response: ChatResponse = match client.chat(request).await {
            Ok(response) => response,
            Err(LlmError::ResponseFormatUnsupported { .. }) if use_format => {
                // Fall back to prompt constraints. This does not consume a repair attempt: the
                // model has not produced anything yet.
                tracing::debug!(
                    model = client.model(),
                    "endpoint rejected response_format; using prompt constraints"
                );
                use_format = false;
                continue;
            }
            Err(error) => return Err(error),
        };
        attempts += 1;
        usage += response.usage;

        let problems = match parse_json_output(&response.content) {
            Ok(value) => match validate(value) {
                Ok(value) => {
                    return Ok(Structured {
                        value,
                        usage,
                        repairs,
                    });
                }
                Err(problems) => problems,
            },
            Err(problem) if response.finish_reason == FinishReason::Length => vec![format!(
                "{problem} (the reply was cut off at the output token limit; answer more briefly)"
            )],
            Err(problem) => vec![problem],
        };
        last_problem = problems
            .first()
            .cloned()
            .unwrap_or_else(|| "the reply was rejected".into());
        if attempts < max_attempts {
            repairs += 1;
            messages.push(ChatMessage::assistant(truncate_chars(
                strip_reasoning(&response.content),
                REPAIR_ECHO_CHARS,
            )));
            messages.push(repair_message(&problems));
        }
    }
    Err(LlmError::NonConforming {
        attempts,
        reason: last_problem,
    })
}

/// Ask `client` for free text. Reasoning blocks are stripped; an empty reply is an error.
///
/// # Errors
/// Transport/endpoint errors, or [`LlmError::NonConforming`] for an empty reply.
pub async fn generate_text(
    client: &dyn LlmClient,
    messages: Vec<ChatMessage>,
    settings: &LlmSettings,
) -> Result<Structured<(String, FinishReason)>, LlmError> {
    let response = client
        .chat(ChatRequest {
            messages,
            response_format: ResponseFormat::Text,
            max_output_tokens: Some(settings.max_output_tokens),
            temperature: Some(settings.temperature),
        })
        .await?;
    let text = strip_reasoning(&response.content);
    if text.is_empty() {
        return Err(LlmError::NonConforming {
            attempts: 1,
            reason: "the reply was empty".into(),
        });
    }
    Ok(Structured {
        value: (text.to_string(), response.finish_reason),
        usage: response.usage,
        repairs: 0,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::ScriptedLlm;

    fn object_only(value: Value) -> Result<Value, Vec<String>> {
        if value.get("ok").is_some_and(Value::is_boolean) {
            Ok(value)
        } else {
            Err(vec!["/ok: a boolean is required".into()])
        }
    }

    fn settings(repairs: u32) -> LlmSettings {
        LlmSettings {
            max_repair_attempts: repairs,
            ..LlmSettings::default()
        }
    }

    #[test]
    fn parses_json_in_the_shapes_models_produce() {
        let expected = json!({"a": [1, 2]});
        for reply in [
            r#"{"a": [1, 2]}"#,
            "```json\n{\"a\": [1, 2]}\n```",
            "Here you go:\n{\"a\": [1, 2]}\nHope that helps!",
            "<think>maybe {\"a\": 0}?</think>\n{\"a\": [1, 2]}",
            "Sure {not json} but then {\"a\": [1, 2]} trailing }",
        ] {
            assert_eq!(parse_json_output(reply).unwrap(), expected, "{reply}");
        }
        assert_eq!(parse_json_output("[1]").unwrap(), json!([1]));
        assert_eq!(parse_json_output("true").unwrap(), json!(true));
    }

    #[test]
    fn malformed_output_is_an_error_never_a_panic() {
        let deep = "[".repeat(100_000);
        let many_braces = "{ ".repeat(10_000);
        for reply in [
            "",
            "   ",
            "<think>only thoughts</think>",
            "I cannot help with that.",
            "{\"a\": ",
            "{'single': 'quotes'}",
            "\u{0}\u{1}\u{feff}",
            "}{",
            deep.as_str(),
            many_braces.as_str(),
            "{\"a\": \"\\ud800\"}",
        ] {
            assert!(parse_json_output(reply).is_err(), "{:.40}", reply);
        }
    }

    #[tokio::test]
    async fn accepts_a_valid_first_reply() {
        let llm = ScriptedLlm::new().reply(r#"{"ok": true}"#);
        let out = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe result!",
            &json!({"type": "object"}),
            &settings(1),
            &object_only,
        )
        .await
        .unwrap();
        assert_eq!(out.value, json!({"ok": true}));
        assert_eq!(out.repairs, 0);
        assert_eq!(out.usage.calls, 1);
        let request = &llm.requests()[0];
        assert!(matches!(&request.response_format,
            ResponseFormat::JsonSchema { name, .. } if name == "proberesult"));
        assert_eq!(request.temperature, Some(0.0));
    }

    #[tokio::test]
    async fn repairs_malformed_then_invalid_output() {
        let llm = ScriptedLlm::new()
            .reply("not json at all")
            .reply(r#"{"ok": "yes"}"#)
            .reply(r#"{"ok": false}"#);
        let out = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(2),
            &object_only,
        )
        .await
        .unwrap();
        assert_eq!(out.value, json!({"ok": false}));
        assert_eq!(out.repairs, 2);
        assert_eq!(out.usage.calls, 3);
        let requests = llm.requests();
        // Each repair turn appends the model's reply and the validator's complaint.
        assert_eq!(requests[1].messages.len(), 3);
        assert_eq!(requests[2].messages.len(), 5);
        assert_eq!(requests[1].messages[1].content, "not json at all");
        assert!(
            requests[1].messages[2]
                .content
                .contains("did not contain a JSON")
        );
        assert!(
            requests[2].messages[4]
                .content
                .contains("/ok: a boolean is required")
        );
    }

    #[tokio::test]
    async fn gives_up_after_the_repair_budget() {
        let llm = ScriptedLlm::new()
            .reply("nope")
            .reply("still nope")
            .reply("{\"ok\": true}");
        let err = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(1),
            &object_only,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            LlmError::NonConforming {
                attempts: 2,
                reason: "the reply did not contain a JSON object or array".into()
            }
        );
        assert_eq!(llm.requests().len(), 2, "exactly one repair was allowed");

        let llm = ScriptedLlm::new().reply("nope");
        let err = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(0),
            &object_only,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LlmError::NonConforming { attempts: 1, .. }));
    }

    #[tokio::test]
    async fn falls_back_to_prompt_constraints_without_spending_a_repair() {
        let llm = ScriptedLlm::new()
            .fail(LlmError::ResponseFormatUnsupported {
                status: 400,
                message: "unknown field response_format".into(),
            })
            .reply(r#"{"ok": true}"#);
        let out = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(0),
            &object_only,
        )
        .await
        .unwrap();
        assert_eq!(out.repairs, 0);
        let requests = llm.requests();
        assert!(matches!(
            requests[0].response_format,
            ResponseFormat::JsonSchema { .. }
        ));
        assert_eq!(requests[1].response_format, ResponseFormat::Text);
    }

    #[tokio::test]
    async fn prompt_only_mode_never_sends_a_response_format() {
        let llm = ScriptedLlm::new().reply(r#"{"ok": true}"#);
        let settings = LlmSettings {
            structured_mode: StructuredMode::PromptOnly,
            ..LlmSettings::default()
        };
        generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings,
            &object_only,
        )
        .await
        .unwrap();
        assert_eq!(llm.requests()[0].response_format, ResponseFormat::Text);
    }

    #[tokio::test]
    async fn truncated_output_tells_the_model_to_be_briefer() {
        let llm = ScriptedLlm::new()
            .reply_truncated(r#"{"ok": tr"#)
            .reply(r#"{"ok": true}"#);
        generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(1),
            &object_only,
        )
        .await
        .unwrap();
        assert!(llm.requests()[1].messages[2].content.contains("cut off"));
    }

    #[tokio::test]
    async fn transport_errors_are_not_repaired() {
        let llm = ScriptedLlm::new().fail(LlmError::Timeout("30s".into()));
        let err = generate_structured(
            &llm,
            vec![ChatMessage::user("go")],
            "probe",
            &json!({}),
            &settings(3),
            &object_only,
        )
        .await
        .unwrap_err();
        assert_eq!(err, LlmError::Timeout("30s".into()));
        assert_eq!(llm.requests().len(), 1);
    }

    #[tokio::test]
    async fn text_generation_strips_reasoning_and_rejects_empty_replies() {
        let llm = ScriptedLlm::new()
            .reply("<think>hmm</think>\n  The answer.  ")
            .reply("<think>nothing else</think>");
        let out = generate_text(&llm, vec![ChatMessage::user("q")], &LlmSettings::default())
            .await
            .unwrap();
        assert_eq!(out.value.0, "The answer.");
        let err = generate_text(&llm, vec![ChatMessage::user("q")], &LlmSettings::default())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NonConforming { .. }));
    }
}
