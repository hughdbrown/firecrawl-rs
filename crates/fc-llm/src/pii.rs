//! The LLM tier of `redactPII` (the `accurate` and `aggressive` modes).
//!
//! The pinned docs define the modes as: `accurate` uses the model-only path, `aggressive` adds
//! heuristics to raise recall, and `fast` skips the model. The heuristics live in `fc-pii`,
//! which this crate may not depend on (see the dependency diagram), so the caller runs
//! `fc_pii::detect` and passes the spans in as [`PiiSpan`]s; [`redact_pii`] combines them
//! according to the mode:
//!
//! | mode | model spans | heuristic spans |
//! |---|---|---|
//! | `accurate` | yes | ignored |
//! | `aggressive` | yes | yes (union) |
//! | `fast` | no model call | yes |
//!
//! The model never returns offsets or rewritten text. It lists the exact substrings it considers
//! PII with their type; every occurrence of each substring is then located in the original text
//! and replaced locally. So the model cannot alter anything outside the spans it names.
//!
//! Redaction **fails closed**: if any part of the text cannot be analysed (an endpoint error,
//! unusable output after repairs, or more chunks than the budget allows), [`redact_pii`]
//! returns an error instead of partially redacted text.

use fc_core::scrape::{RedactMode, RedactPii, ReplaceStyle};
use futures::FutureExt as _;
use regex::Regex;
use serde_json::{Value, json};

use crate::chunk::{chunk_text, estimate_tokens};
use crate::client::{LlmClient, Usage};
use crate::error::LlmError;
use crate::outcome::{Outcome, in_order, with_deadline};
use crate::prompt::{DATA_RULES, system_message, user_message};
use crate::settings::LlmSettings;
use crate::structured::generate_structured;

/// Shortest substring (in characters) accepted from the model as an entity. Shorter strings
/// would match all over the page.
const MIN_ENTITY_CHARS: usize = 2;
/// Longest substring (in characters) accepted from the model as an entity.
const MAX_ENTITY_CHARS: usize = 300;

/// Entity buckets (the pinned `RedactPIIEntity` enum). Mirrors `fc_pii::Entity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PiiEntity {
    /// Names of people.
    Person,
    /// Email addresses.
    Email,
    /// Phone numbers.
    Phone,
    /// Street addresses and precise locations.
    Location,
    /// Card numbers, bank accounts, national identifiers.
    Financial,
    /// Credentials, keys and tokens.
    Secret,
}

impl PiiEntity {
    /// Every bucket, in wire order.
    pub const ALL: [PiiEntity; 6] = [
        PiiEntity::Person,
        PiiEntity::Email,
        PiiEntity::Phone,
        PiiEntity::Location,
        PiiEntity::Financial,
        PiiEntity::Secret,
    ];

    /// Parse a wire name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|entity| entity.name() == name)
    }

    /// The wire name, also used as the replacement tag.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Person => "PERSON",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
            Self::Location => "LOCATION",
            Self::Financial => "FINANCIAL",
            Self::Secret => "SECRET",
        }
    }
}

/// A span to redact (byte offsets into the text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PiiSpan {
    /// Start offset.
    pub start: usize,
    /// End offset (exclusive).
    pub end: usize,
    /// What it is.
    pub entity: PiiEntity,
}

const RULES: &str = "You find personally identifiable information (PII) in text so that it can be \
redacted. Report only what is literally present. Copy each item exactly as it appears, character \
for character, without correcting or normalising it.";

fn instructions(entities: &[PiiEntity]) -> String {
    let describe = |entity: &PiiEntity| match entity {
        PiiEntity::Person => "PERSON: names of real people",
        PiiEntity::Email => "EMAIL: email addresses",
        PiiEntity::Phone => "PHONE: phone and fax numbers",
        PiiEntity::Location => {
            "LOCATION: street addresses, postal codes and precise locations of people"
        }
        PiiEntity::Financial => {
            "FINANCIAL: card numbers, bank account numbers, national ID and tax numbers"
        }
        PiiEntity::Secret => "SECRET: passwords, API keys, access tokens and private keys",
    };
    let list: Vec<&str> = entities.iter().map(describe).collect();
    format!(
        "List every piece of PII of these types in the following content:\n- {}\n\nReply with one \
         JSON object {{\"entities\": [{{\"text\": \"<exact substring>\", \"type\": \"<TYPE>\"}}, \
         ...]}}, or {{\"entities\": []}} if there is none. Do not report company names, product \
         names, or generic words.",
        list.join("\n- ")
    )
}

fn parse_entities(
    value: Value,
    wanted: &[PiiEntity],
) -> Result<Vec<(String, PiiEntity)>, Vec<String>> {
    let Some(list) = value.get("entities").and_then(Value::as_array) else {
        return Err(vec!["/entities: an array is required".into()]);
    };
    let mut found = Vec::new();
    for (index, entry) in list.iter().enumerate() {
        let (Some(text), Some(kind)) = (
            entry.get("text").and_then(Value::as_str),
            entry.get("type").and_then(Value::as_str),
        ) else {
            return Err(vec![format!(
                "/entities/{index}: each entry needs string `text` and `type` members"
            )]);
        };
        // Types outside the request, and strings too short or long to be an entity, are
        // dropped rather than treated as a malformed reply.
        let Some(entity) = PiiEntity::parse(&kind.trim().to_ascii_uppercase()) else {
            continue;
        };
        let text = text.trim();
        let chars = text.chars().count();
        if wanted.contains(&entity) && (MIN_ENTITY_CHARS..=MAX_ENTITY_CHARS).contains(&chars) {
            found.push((text.to_string(), entity));
        }
    }
    Ok(found)
}

/// Ask the model which substrings of `text` are PII of the given `entities` (empty = all), and
/// return every occurrence of them as spans, sorted and non-overlapping.
///
/// # Errors
/// Fails closed: [`LlmError::Budget`] when the text needs more chunks than
/// `settings.max_chunks`; [`LlmError::NonConforming`] when any chunk's output stays unusable;
/// endpoint/transport errors; the inference deadline.
pub async fn detect_pii(
    client: &dyn LlmClient,
    text: &str,
    entities: &[PiiEntity],
    settings: &LlmSettings,
) -> Result<Outcome<Vec<PiiSpan>>, LlmError> {
    let wanted: Vec<PiiEntity> = if entities.is_empty() {
        PiiEntity::ALL.to_vec()
    } else {
        entities.to_vec()
    };
    let instructions = instructions(&wanted);
    let overhead =
        estimate_tokens(RULES) + estimate_tokens(DATA_RULES) + estimate_tokens(&instructions) + 64;
    let chunks = chunk_text(text, settings.content_budget(overhead));
    if chunks.len() > settings.max_chunks {
        return Err(LlmError::Budget(format!(
            "PII redaction needs {} model calls for this content but at most {} are allowed per \
             request",
            chunks.len(),
            settings.max_chunks
        )));
    }
    let names: Vec<&str> = wanted.iter().map(|entity| entity.name()).collect();
    let schema = json!({
        "type": "object",
        "properties": {"entities": {"type": "array", "items": {
            "type": "object",
            "properties": {"text": {"type": "string"}, "type": {"type": "string", "enum": names}},
            "required": ["text", "type"]
        }}},
        "required": ["entities"]
    });
    let wanted_ref = wanted.as_slice();
    let validate = move |value: Value| parse_entities(value, wanted_ref);
    let (schema, instructions, validate) = (&schema, instructions.as_str(), &validate);
    let scan = async {
        let work = chunks
            .iter()
            .map(|chunk| {
                async move {
                    let messages = vec![
                        system_message(RULES),
                        user_message(instructions, &[("CONTENT", chunk.text)]),
                    ];
                    generate_structured(
                        client,
                        messages,
                        "pii_entities",
                        schema,
                        settings,
                        validate,
                    )
                    .await
                }
                .boxed()
            })
            .collect();
        let results = in_order(work, settings.chunk_concurrency).await;
        let mut usage = Usage::default();
        let mut found: Vec<(String, PiiEntity)> = Vec::new();
        for result in results {
            let structured = result?;
            usage += structured.usage;
            found.extend(structured.value);
        }
        Ok((found, usage))
    };
    let (found, usage) = with_deadline(settings, scan).await?;

    // Locate every occurrence in the whole text: a name the model reported in one chunk is
    // redacted wherever it appears.
    let mut spans = Vec::new();
    let mut warnings = Vec::new();
    let mut unlocated = 0usize;
    for (needle, entity) in &found {
        let before = spans.len();
        spans.extend(
            locate(text, needle)
                .into_iter()
                .map(|(start, end)| PiiSpan {
                    start,
                    end,
                    entity: *entity,
                }),
        );
        if spans.len() == before {
            unlocated += 1;
        }
    }
    if unlocated > 0 {
        warnings.push(format!(
            "{unlocated} item(s) reported by the PII model did not occur verbatim in the content \
             and were ignored"
        ));
    }
    Ok(Outcome {
        value: merge_spans(text, spans),
        warnings,
        usage,
    })
}

/// Every occurrence of `needle` in `text`. Models tend to undo Markdown escapes (`a\\_b`) and to
/// join wrapped lines, so a needle with no verbatim occurrence is matched again allowing both.
fn locate(text: &str, needle: &str) -> Vec<(usize, usize)> {
    let exact: Vec<(usize, usize)> = text
        .match_indices(needle)
        .map(|(start, found)| (start, start + found.len()))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let words: Vec<String> = needle
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|c| *c != '\\')
                .fold(String::new(), |mut pattern, c| {
                    if c.is_ascii_punctuation() {
                        pattern.push_str(r"\\?");
                    }
                    pattern.push_str(&regex::escape(&c.to_string()));
                    pattern
                })
        })
        .collect();
    Regex::new(&words.join(r"\s+"))
        .map(|pattern| {
            pattern
                .find_iter(text)
                .filter(|found| !found.is_empty())
                .map(|found| (found.start(), found.end()))
                .collect()
        })
        .unwrap_or_default()
}

/// Sort spans and merge overlapping ones (the earlier span's entity names the merged span).
/// Spans that are empty, out of range or not on character boundaries are dropped.
#[must_use]
pub fn merge_spans(text: &str, mut spans: Vec<PiiSpan>) -> Vec<PiiSpan> {
    spans.retain(|span| {
        span.start < span.end
            && span.end <= text.len()
            && text.is_char_boundary(span.start)
            && text.is_char_boundary(span.end)
    });
    spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    let mut merged: Vec<PiiSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start < last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }
    merged
}

/// Replace `spans` in `text` using `style`: `tag` → `<EMAIL>`, `mask` → one `*` per character,
/// `remove` → deleted. Spans are merged first, so overlapping input is fine.
#[must_use]
pub fn apply_redactions(text: &str, spans: &[PiiSpan], style: ReplaceStyle) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for span in merge_spans(text, spans.to_vec()) {
        out.push_str(&text[cursor..span.start]);
        match style {
            ReplaceStyle::Tag => {
                out.push('<');
                out.push_str(span.entity.name());
                out.push('>');
            }
            ReplaceStyle::Mask => {
                out.extend(text[span.start..span.end].chars().map(|_| '*'));
            }
            ReplaceStyle::Remove => {}
        }
        cursor = span.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redact PII in `text` per `options` (mode, entity filter, replacement style).
///
/// `heuristic_spans` are the caller's `fc_pii::detect` results for the same text and entity
/// filter; see the module docs for how each mode uses them. In `fast` mode no model call is
/// made and `client` is unused.
///
/// # Errors
/// [`LlmError::InvalidRequest`] for an unknown entity name; otherwise as [`detect_pii`]. On any
/// error no text is returned: the caller must fail the request, not fall back to the original.
pub async fn redact_pii(
    client: &dyn LlmClient,
    text: &str,
    options: &RedactPii,
    heuristic_spans: &[PiiSpan],
    settings: &LlmSettings,
) -> Result<Outcome<String>, LlmError> {
    let mut entities = Vec::with_capacity(options.entities.len());
    for name in &options.entities {
        entities.push(PiiEntity::parse(name).ok_or_else(|| {
            LlmError::InvalidRequest(format!("unknown redactPII entity `{name}`"))
        })?);
    }
    let allowed = |span: &&PiiSpan| entities.is_empty() || entities.contains(&span.entity);
    let mut spans: Vec<PiiSpan> = Vec::new();
    let mut warnings = Vec::new();
    let mut usage = Usage::default();
    if options.mode != RedactMode::Fast {
        let detected = detect_pii(client, text, &entities, settings).await?;
        spans = detected.value;
        warnings = detected.warnings;
        usage = detected.usage;
    }
    if options.mode != RedactMode::Accurate {
        spans.extend(heuristic_spans.iter().filter(allowed).copied());
    }
    Ok(Outcome {
        value: apply_redactions(text, &spans, options.replace_style),
        warnings,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ScriptedLlm;

    #[test]
    fn items_are_found_despite_escapes_and_line_wraps() {
        let text = r"Mail ada\_l@example.com or Ada
Lovelace. A (b) c.";
        let at = |needle: &str| -> Vec<&str> {
            locate(text, needle)
                .into_iter()
                .map(|(start, end)| &text[start..end])
                .collect()
        };
        assert_eq!(at("ada_l@example.com"), [r"ada\_l@example.com"]);
        assert_eq!(at("Ada Lovelace"), ["Ada\nLovelace"]);
        assert_eq!(at("(b)"), ["(b)"]);
        assert!(at("Charles").is_empty());
    }

    const TEXT: &str = "Contact Ada Lovelace at ada@example.com or visit 12 Analytical Way. \
        Ada Lovelace founded Acme.";

    fn reply() -> &'static str {
        r#"{"entities": [
            {"text": "Ada Lovelace", "type": "PERSON"},
            {"text": "12 Analytical Way", "type": "location"},
            {"text": "ada@example.com", "type": "EMAIL"},
            {"text": "Acme", "type": "ORGANIZATION"},
            {"text": "a", "type": "PERSON"},
            {"text": "Charles Babbage", "type": "PERSON"}
        ]}"#
    }

    fn options(mode: RedactMode, style: ReplaceStyle, entities: &[&str]) -> RedactPii {
        RedactPii {
            mode,
            entities: entities.iter().map(|e| (*e).to_string()).collect(),
            replace_style: style,
        }
    }

    fn email_span() -> PiiSpan {
        let start = TEXT.find("ada@example.com").unwrap();
        PiiSpan {
            start,
            end: start + "ada@example.com".len(),
            entity: PiiEntity::Email,
        }
    }

    #[tokio::test]
    async fn accurate_mode_uses_the_model_only() {
        let llm = ScriptedLlm::new().reply(reply());
        // The model misses nothing here; a bogus heuristic span proves heuristics are ignored.
        let bogus = PiiSpan {
            start: 0,
            end: 7,
            entity: PiiEntity::Secret,
        };
        let out = redact_pii(
            &llm,
            TEXT,
            &options(RedactMode::Accurate, ReplaceStyle::Tag, &[]),
            &[bogus],
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.value,
            "Contact <PERSON> at <EMAIL> or visit <LOCATION>. <PERSON> founded Acme."
        );
        assert_eq!(out.usage.calls, 1);
        // "Charles Babbage" is not in the text: ignored, and reported.
        assert!(out.warnings[0].contains("1 item(s)"));
        let request = &llm.requests()[0];
        assert!(
            request.messages[1]
                .content
                .contains("<<<UNTRUSTED_CONTENT_BEGIN ")
        );
        assert!(
            request.messages[1]
                .content
                .contains("PERSON: names of real people")
        );
    }

    #[tokio::test]
    async fn aggressive_mode_adds_the_heuristic_spans() {
        // The model finds only the name; the heuristics supply the email.
        let llm = ScriptedLlm::new()
            .reply(r#"{"entities": [{"text": "Ada Lovelace", "type": "PERSON"}]}"#);
        let out = redact_pii(
            &llm,
            TEXT,
            &options(RedactMode::Aggressive, ReplaceStyle::Mask, &[]),
            &[email_span()],
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.value,
            "Contact ************ at *************** or visit 12 Analytical Way. \
             ************ founded Acme."
        );
    }

    #[tokio::test]
    async fn fast_mode_makes_no_model_call() {
        let llm = ScriptedLlm::new();
        let out = redact_pii(
            &llm,
            TEXT,
            &options(RedactMode::Fast, ReplaceStyle::Remove, &[]),
            &[email_span()],
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert!(out.value.starts_with("Contact Ada Lovelace at  or visit"));
        assert!(llm.requests().is_empty());
        assert_eq!(out.usage.calls, 0);
    }

    #[tokio::test]
    async fn the_entity_filter_applies_to_the_model_and_the_heuristics() {
        let llm = ScriptedLlm::new().reply(reply());
        let out = redact_pii(
            &llm,
            TEXT,
            &options(RedactMode::Aggressive, ReplaceStyle::Tag, &["PERSON"]),
            &[email_span()],
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.value,
            "Contact <PERSON> at ada@example.com or visit 12 Analytical Way. <PERSON> founded Acme."
        );
        let user = &llm.requests()[0].messages[1].content;
        assert!(user.contains("PERSON:") && !user.contains("EMAIL:"));

        let err = redact_pii(
            &llm,
            TEXT,
            &options(RedactMode::Accurate, ReplaceStyle::Tag, &["SSN"]),
            &[],
            &LlmSettings::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn redaction_fails_closed() {
        // Endpoint down.
        let llm = ScriptedLlm::new().fail(LlmError::Unavailable("refused".into()));
        let accurate = options(RedactMode::Accurate, ReplaceStyle::Tag, &[]);
        assert!(
            redact_pii(&llm, TEXT, &accurate, &[], &LlmSettings::default())
                .await
                .is_err()
        );

        // Unusable output after the allowed repair.
        let llm = ScriptedLlm::new()
            .reply("no pii here!")
            .reply(r#"{"entities": [{"text": 5}]}"#);
        let err = redact_pii(&llm, TEXT, &accurate, &[], &LlmSettings::default())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NonConforming { attempts: 2, .. }));

        // One bad chunk among good ones still fails the whole request.
        let long = format!(
            "GOOD-PART {}\n\nBAD-PART {}",
            "filler ".repeat(140),
            "filler ".repeat(140)
        );
        let tight = LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            ..LlmSettings::default()
        };
        let llm = ScriptedLlm::new()
            .when("GOOD-PART", r#"{"entities": []}"#)
            .when("BAD-PART", "garbage");
        assert!(
            redact_pii(&llm, &long, &accurate, &[], &tight)
                .await
                .is_err()
        );

        // More chunks than the budget allows: refused before any model call.
        let llm = ScriptedLlm::new();
        let one_chunk = LlmSettings {
            max_chunks: 1,
            ..tight
        };
        let err = redact_pii(&llm, &long, &accurate, &[], &one_chunk)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Budget(_)));
        assert!(llm.requests().is_empty());
    }

    #[tokio::test]
    async fn an_entity_found_in_one_chunk_is_redacted_everywhere() {
        let long = format!(
            "FIRST-PART Ada Lovelace wrote this. {}\n\nSECOND-PART Signed, Ada Lovelace. {}",
            "filler ".repeat(130),
            "filler ".repeat(130)
        );
        let tight = LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            ..LlmSettings::default()
        };
        let llm = ScriptedLlm::new()
            .when(
                "FIRST-PART",
                r#"{"entities": [{"text": "Ada Lovelace", "type": "PERSON"}]}"#,
            )
            .when("SECOND-PART", r#"{"entities": []}"#);
        let out = redact_pii(
            &llm,
            &long,
            &options(RedactMode::Accurate, ReplaceStyle::Tag, &[]),
            &[],
            &tight,
        )
        .await
        .unwrap();
        assert_eq!(llm.requests().len(), 2);
        assert!(!out.value.contains("Ada Lovelace"));
        assert_eq!(out.value.matches("<PERSON>").count(), 2);
    }

    #[test]
    fn spans_are_merged_and_applied_safely() {
        let text = "héllo wörld";
        let span = |start, end, entity| PiiSpan { start, end, entity };
        let spans = [
            span(7, 13, PiiEntity::Person),
            span(0, 3, PiiEntity::Email),
            span(1, 6, PiiEntity::Phone), // overlaps the first: merged, keeps EMAIL
            span(2, 4, PiiEntity::Secret), // starts inside "é": dropped
            span(5, 5, PiiEntity::Secret), // empty: dropped
            span(10, 99, PiiEntity::Secret), // out of range: dropped
        ];
        assert_eq!(
            apply_redactions(text, &spans, ReplaceStyle::Tag),
            "<EMAIL> <PERSON>"
        );
        assert_eq!(
            apply_redactions(text, &spans, ReplaceStyle::Mask),
            "***** *****"
        );
        assert_eq!(apply_redactions(text, &spans, ReplaceStyle::Remove), " ");
        assert_eq!(apply_redactions(text, &[], ReplaceStyle::Tag), text);
        assert_eq!(PiiEntity::parse("EMAIL"), Some(PiiEntity::Email));
        assert_eq!(PiiEntity::parse("email"), None);
    }
}
