//! The extraction core behind the `json` format and `/v2/extract`: chunk every source under
//! the context budget, extract a partial result per chunk, and merge the fragments
//! ([`crate::merge`]).
//!
//! This module never fetches anything. Callers resolve and scrape URLs first (with their own
//! egress policy) and pass the resulting text in as [`SourceDoc`]s; what comes back is data.

use futures::FutureExt as _;
use serde_json::{Value, json};

use crate::chunk::{Chunk, chunk_text, estimate_tokens};
use crate::client::{LlmClient, Usage};
use crate::error::LlmError;
use crate::merge::{Conflict, Fragment, Provenance, SourceRef, merge_fragments};
use crate::outcome::{in_order, with_deadline};
use crate::prompt::{system_message, user_message};
use crate::schema::{CompiledSchema, prune_nulls, rebase_local_refs};
use crate::settings::LlmSettings;
use crate::structured::generate_structured;

/// Confidence assumed when the model does not state one.
const DEFAULT_CONFIDENCE: f64 = 0.5;

const SYSTEM_RULES: &str = "You are a precise information-extraction engine. Extract only facts \
that are explicitly present in the provided content. Never invent, guess or infer a missing \
value: leave out any field the content does not state. Reply with JSON only.";

/// One already-fetched source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceDoc<'a> {
    /// Where the content came from; recorded as provenance.
    pub url: Option<&'a str>,
    /// The page content (normally Markdown). Untrusted.
    pub content: &'a str,
}

/// What to extract.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExtractSpec<'a> {
    /// The caller's natural-language request.
    pub prompt: Option<&'a str>,
    /// The JSON Schema the result must satisfy. Without one the result is a free-form object.
    pub schema: Option<&'a Value>,
    /// Build [`Extraction::sources`] (`showSources`).
    pub show_sources: bool,
}

/// The merged extraction result.
#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    /// The extracted data.
    pub data: Value,
    /// Whether `data` validates against the full schema (always true without one).
    pub valid: bool,
    /// Whether something the schema asks for is missing, or part of the content could not be
    /// processed.
    pub partial: bool,
    /// Caller-facing warnings.
    pub warnings: Vec<String>,
    /// The `sources` object, when `show_sources` was set.
    pub sources: Option<Value>,
    /// Scalar disagreements between sources.
    pub conflicts: Vec<Conflict>,
    /// Per-record provenance (URL + chunk).
    pub provenance: Vec<Provenance>,
    /// Tokens used by the successful model calls.
    pub usage: Usage,
}

/// The schema sent to the model: the caller's (relaxed) schema wrapped with a confidence.
fn envelope_schema(data_schema: Option<&Value>) -> Value {
    let data = data_schema.map_or_else(
        || json!({"type": "object"}),
        |schema| rebase_local_refs(schema, "/properties/data"),
    );
    json!({
        "type": "object",
        "properties": {
            "data": data,
            "confidence": {"type": "number", "minimum": 0, "maximum": 1}
        },
        "required": ["data", "confidence"]
    })
}

/// Split a reply into `(data, confidence)`. A bare value (no envelope) is accepted as data.
fn split_envelope(value: Value) -> (Value, f64) {
    match value {
        Value::Object(mut map)
            if map.contains_key("data")
                && map.keys().all(|key| key == "data" || key == "confidence") =>
        {
            let confidence = map
                .get("confidence")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite())
                .map_or(DEFAULT_CONFIDENCE, |c| c.clamp(0.0, 1.0));
            (map.remove("data").unwrap_or(Value::Null), confidence)
        }
        other => (other, DEFAULT_CONFIDENCE),
    }
}

fn instructions(
    spec: &ExtractSpec<'_>,
    schema: Option<&CompiledSchema>,
    part: usize,
    parts: usize,
) -> String {
    let task = match (spec.prompt, schema.is_some()) {
        (Some(prompt), _) => format!("Extraction request: {prompt}"),
        (None, true) => "Extract the data described by the JSON Schema below.".to_string(),
        (None, false) => "Extract the key facts of the content.".to_string(),
    };
    let shape = match schema {
        Some(schema) => format!(
            "`data` must follow this JSON Schema. Every field is optional: include only what the \
             content explicitly states and omit everything else. Do not write null, empty \
             strings or placeholders for unknown values.\n\nJSON Schema for `data`:\n{}",
            schema.relaxed()
        ),
        None => "`data` must be a JSON object holding the requested information under short, \
                 descriptive keys."
            .to_string(),
    };
    let position = if parts > 1 {
        format!(
            "\n\nThe content is part {part} of {parts} of one source. Other parts are processed \
             separately: do not guess at what they contain."
        )
    } else {
        String::new()
    };
    format!(
        "{task}\n\nReply with one JSON object of the form {{\"data\": ..., \"confidence\": ...}}.\n\
         - {shape}\n\
         - `confidence` is a number from 0 to 1: how sure you are that `data` is correct and \
         fully supported by the content.{position}"
    )
}

struct Job<'a> {
    url: Option<&'a str>,
    chunk: Chunk<'a>,
    parts: usize,
}

enum JobResult {
    Fragment(Fragment, Usage),
    Nothing(Usage),
    Skipped(String),
}

async fn run_job(
    client: &dyn LlmClient,
    job: &Job<'_>,
    spec: &ExtractSpec<'_>,
    schema: Option<&CompiledSchema>,
    envelope: &Value,
    settings: &LlmSettings,
) -> Result<JobResult, LlmError> {
    let mut untrusted: Vec<(&str, &str)> = Vec::new();
    if let Some(url) = job.url {
        untrusted.push(("SOURCE_URL", url));
    }
    untrusted.push(("CONTENT", job.chunk.text));
    let messages = vec![
        system_message(SYSTEM_RULES),
        user_message(
            &instructions(spec, schema, job.chunk.index + 1, job.parts),
            &untrusted,
        ),
    ];
    let validate = |value: Value| -> Result<(Value, f64), Vec<String>> {
        let (mut data, confidence) = split_envelope(value);
        match schema {
            Some(schema) => {
                let nav = schema.nav();
                prune_nulls(&mut data, Some(nav.root()), nav);
                let problems = schema.relaxed_violations(&data);
                if !problems.is_empty() {
                    return Err(problems
                        .into_iter()
                        .map(|problem| format!("data{problem}"))
                        .collect());
                }
            }
            None if !data.is_object() => {
                return Err(vec!["`data` must be a JSON object".into()]);
            }
            None => {}
        }
        Ok((data, confidence))
    };
    let result = generate_structured(
        client,
        messages,
        "extraction",
        envelope,
        settings,
        &validate,
    )
    .await;
    match result {
        Ok(structured) => {
            let (data, confidence) = structured.value;
            let empty = match &data {
                Value::Null => true,
                Value::Object(map) => map.is_empty(),
                Value::Array(items) => items.is_empty(),
                _ => false,
            };
            if empty {
                return Ok(JobResult::Nothing(structured.usage));
            }
            Ok(JobResult::Fragment(
                Fragment {
                    value: data,
                    source: SourceRef {
                        url: job.url.map(str::to_string),
                        chunk: job.chunk.index,
                    },
                    confidence,
                },
                structured.usage,
            ))
        }
        // The model could not produce usable output for this chunk: carry on with the rest and
        // tell the caller. Endpoint failures are not recoverable per chunk and abort the run.
        Err(LlmError::NonConforming { attempts, reason }) => Ok(JobResult::Skipped(format!(
            "part {} of {} of {} could not be extracted after {attempts} attempt(s): {reason}",
            job.chunk.index + 1,
            job.parts,
            job.url.unwrap_or("the source"),
        ))),
        Err(error) => Err(error),
    }
}

/// Extract structured data from already-fetched `docs` and merge it into one result.
///
/// Sources are processed in the order given, which is also the tie-break order for conflicts.
/// At most `settings.max_chunks` chunks are sent to the model; anything beyond that is left
/// out with a warning. A chunk whose output stays unusable after the allowed repairs is skipped
/// with a warning.
///
/// # Errors
/// - [`LlmError::InvalidSchema`] for a schema that is invalid or uses a forbidden `$ref`;
/// - [`LlmError::NonConforming`] when **no** chunk produced usable output;
/// - [`LlmError::Timeout`] when the inference deadline passes;
/// - any endpoint/transport error.
pub async fn extract(
    client: &dyn LlmClient,
    docs: &[SourceDoc<'_>],
    spec: &ExtractSpec<'_>,
    settings: &LlmSettings,
) -> Result<Extraction, LlmError> {
    let schema = spec
        .schema
        .map(|schema| CompiledSchema::compile(schema, &settings.ref_policy))
        .transpose()?;
    with_deadline(settings, run(client, docs, spec, schema.as_ref(), settings)).await
}

async fn run(
    client: &dyn LlmClient,
    docs: &[SourceDoc<'_>],
    spec: &ExtractSpec<'_>,
    schema: Option<&CompiledSchema>,
    settings: &LlmSettings,
) -> Result<Extraction, LlmError> {
    let envelope = envelope_schema(schema.map(CompiledSchema::relaxed));
    let overhead = estimate_tokens(SYSTEM_RULES)
        + estimate_tokens(crate::prompt::DATA_RULES)
        + estimate_tokens(&instructions(spec, schema, 1, 2))
        + 128;
    let mut warnings = Vec::new();
    let mut jobs: Vec<Job<'_>> = Vec::new();
    for doc in docs {
        let url_tokens = doc.url.map_or(0, estimate_tokens);
        let chunks = chunk_text(doc.content, settings.content_budget(overhead + url_tokens));
        let parts = chunks.len();
        jobs.extend(chunks.into_iter().map(|chunk| Job {
            url: doc.url,
            chunk,
            parts,
        }));
    }
    if jobs.is_empty() {
        warnings.push("there was no content to extract from".to_string());
    }
    let mut partial = false;
    if jobs.len() > settings.max_chunks {
        partial = true;
        warnings.push(format!(
            "the content was split into {} parts but at most {} are processed per request; the \
             remaining {} were not examined",
            jobs.len(),
            settings.max_chunks,
            jobs.len() - settings.max_chunks
        ));
        jobs.truncate(settings.max_chunks);
    }

    let envelope = &envelope;
    let work = jobs
        .iter()
        .map(|job| run_job(client, job, spec, schema, envelope, settings).boxed())
        .collect();
    let results: Vec<Result<JobResult, LlmError>> =
        in_order(work, settings.chunk_concurrency).await;

    let mut usage = Usage::default();
    let mut fragments = Vec::new();
    let mut skipped = 0usize;
    for result in results {
        match result? {
            JobResult::Fragment(fragment, used) => {
                usage += used;
                fragments.push(fragment);
            }
            JobResult::Nothing(used) => usage += used,
            JobResult::Skipped(warning) => {
                skipped += 1;
                warnings.push(warning);
            }
        }
    }
    if skipped > 0 && skipped == jobs.len() {
        return Err(LlmError::NonConforming {
            attempts: settings.max_repair_attempts.saturating_add(1),
            reason: "the model produced no usable output for any part of the content".into(),
        });
    }

    let merged = merge_fragments(schema, &fragments);
    let sources = spec.show_sources.then(|| merged.sources_json());
    warnings.extend(merged.warnings);
    Ok(Extraction {
        data: merged.value,
        valid: merged.valid,
        partial: partial || skipped > 0 || merged.partial,
        warnings,
        sources,
        conflicts: merged.conflicts,
        provenance: merged.provenance,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::client::{ChatRequest, ChatResponse, ResponseFormat, Role};
    use crate::schema::RefPolicy;
    use crate::testing::ScriptedLlm;

    fn doc<'a>(url: &'a str, content: &'a str) -> SourceDoc<'a> {
        SourceDoc {
            url: Some(url),
            content,
        }
    }

    fn person_schema() -> Value {
        json!({
            "type": "object",
            "required": ["name", "email"],
            "properties": {
                "name": {"type": "string"},
                "email": {"type": "string"},
                "skills": {"type": "array", "items": {"type": "string"}}
            }
        })
    }

    #[tokio::test]
    async fn single_chunk_extraction_validates_and_reports_usage() {
        let llm = ScriptedLlm::new().reply(
            r#"{"data": {"name": "Ada", "email": "ada@example.com", "skills": ["math"]}, "confidence": 0.9}"#,
        );
        let schema = person_schema();
        let out = extract(
            &llm,
            &[doc(
                "https://a.example/",
                "Ada (ada@example.com) does math.",
            )],
            &ExtractSpec {
                prompt: Some("Who is this?"),
                schema: Some(&schema),
                show_sources: true,
            },
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.data,
            json!({"name": "Ada", "email": "ada@example.com", "skills": ["math"]})
        );
        assert!(out.valid && !out.partial && out.warnings.is_empty());
        assert_eq!(out.usage.calls, 1);
        assert!(out.usage.total_tokens() > 0);
        assert_eq!(out.sources.unwrap()["/name"], json!(["https://a.example/"]));

        // The prompt: rules in the system message, page content only as delimited user data,
        // and the *relaxed* schema (a chunk need not contain every required field).
        let request = &llm.requests()[0];
        assert_eq!(request.messages[0].role, Role::System);
        assert!(!request.messages[0].content.contains("ada@example.com"));
        let user = &request.messages[1].content;
        assert!(user.contains("Extraction request: Who is this?"));
        assert!(user.contains("<<<UNTRUSTED_CONTENT_BEGIN "));
        assert!(user.contains("<<<UNTRUSTED_SOURCEURL_BEGIN "));
        assert!(!user.contains("\"required\""));
        let ResponseFormat::JsonSchema { schema: sent, .. } = &request.response_format else {
            panic!("expected a json_schema response format");
        };
        assert_eq!(sent["required"], json!(["data", "confidence"]));
        assert!(sent["properties"]["data"].get("required").is_none());
    }

    #[tokio::test]
    async fn chunks_and_urls_are_merged_with_provenance() {
        // Two parts per page (budget floor is 256 tokens; each part is ~300).
        let part_a = format!("ALPHA-PART {}\n\n", "alpha ".repeat(150));
        let part_b = format!("BETA-PART {}\n\n", "beta ".repeat(150));
        let page_one = format!("{part_a}{part_b}");
        let llm = ScriptedLlm::new()
            .when(
                "ALPHA-PART",
                r#"{"data": {"name": "Ada", "skills": ["math"]}, "confidence": 0.9}"#,
            )
            .when(
                "BETA-PART",
                r#"{"data": {"skills": ["Math", "engines"]}, "confidence": 0.5}"#,
            )
            .when(
                "GAMMA-PART",
                r#"{"data": {"name": "Ada L.", "email": "ada@example.com"}, "confidence": 0.4}"#,
            );
        let schema = person_schema();
        let settings = LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            ..LlmSettings::default()
        };
        let out = extract(
            &llm,
            &[
                doc("https://a.example/1", &page_one),
                doc("https://a.example/2", "GAMMA-PART contact page"),
            ],
            &ExtractSpec {
                schema: Some(&schema),
                show_sources: true,
                ..ExtractSpec::default()
            },
            &settings,
        )
        .await
        .unwrap();
        assert_eq!(llm.requests().len(), 3);
        assert_eq!(
            out.data,
            json!({"name": "Ada", "skills": ["math", "engines"], "email": "ada@example.com"})
        );
        assert!(out.valid && !out.partial, "{:?}", out.warnings);
        assert_eq!(out.usage.calls, 3);
        assert_eq!(out.conflicts.len(), 1);
        assert_eq!(out.conflicts[0].path, "/name");
        let sources = out.sources.unwrap();
        assert_eq!(sources["/email"], json!(["https://a.example/2"]));
        assert_eq!(sources["/skills/0"], json!(["https://a.example/1"]));
        assert_eq!(
            sources["x-ferrocrawl-conflicts"][0]["rejected"][0]["value"],
            "Ada L."
        );
        assert!(llm.transcript().contains("part 1 of 2"));
        assert!(out.provenance.iter().any(|p| p.path == "/skills/1"
            && p.sources
                == [SourceRef {
                    url: Some("https://a.example/1".into()),
                    chunk: 1
                }]));
    }

    #[tokio::test]
    async fn missing_required_fields_are_reported_not_invented() {
        let llm = ScriptedLlm::new()
            .reply(r#"{"data": {"name": "Ada", "email": null}, "confidence": 0.8}"#);
        let schema = person_schema();
        let out = extract(
            &llm,
            &[doc("https://a.example/", "Ada.")],
            &ExtractSpec {
                schema: Some(&schema),
                ..ExtractSpec::default()
            },
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.data,
            json!({"name": "Ada"}),
            "the null placeholder is dropped"
        );
        assert!(out.partial && !out.valid);
        assert!(out.warnings.iter().any(|w| w.contains("`/email`")));
        assert_eq!(
            llm.requests().len(),
            1,
            "a missing field is not a reason to re-prompt"
        );
        assert!(out.sources.is_none());
    }

    #[tokio::test]
    async fn a_bad_chunk_is_repaired_or_skipped_with_a_warning() {
        let part_a = format!("ALPHA-PART {}\n\n", "alpha ".repeat(150));
        let part_b = format!("BETA-PART {}\n\n", "beta ".repeat(150));
        let page = format!("{part_a}{part_b}");
        let schema = person_schema();
        let settings = LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            max_repair_attempts: 1,
            chunk_concurrency: 1,
            ..LlmSettings::default()
        };
        let spec = ExtractSpec {
            schema: Some(&schema),
            ..ExtractSpec::default()
        };
        // Part 1: wrong type, then repaired. Part 2: never valid.
        let llm = ScriptedLlm::new()
            .reply(r#"{"data": {"name": 42}, "confidence": 1}"#)
            .reply(r#"{"data": {"name": "Ada", "email": "a@example.com"}, "confidence": 1}"#)
            .reply("I'm sorry, I can't do that.")
            .reply("{\"data\": {\"skills\": \"not-an-array\"}}");
        let out = extract(&llm, &[doc("https://a.example/", &page)], &spec, &settings)
            .await
            .unwrap();
        assert_eq!(out.data, json!({"name": "Ada", "email": "a@example.com"}));
        assert!(out.valid, "the merged data itself is schema-valid");
        assert!(out.partial, "but part of the content was not examined");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("part 2 of 2") && w.contains("2 attempt(s)")),
            "{:?}",
            out.warnings
        );
        let requests = llm.requests();
        assert!(requests[1].messages[3].content.contains("data/name"));

        // Every chunk unusable: an error, not an empty success.
        let llm = ScriptedLlm::new().when("PART", "nope");
        let err = extract(&llm, &[doc("https://a.example/", &page)], &spec, &settings)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NonConforming { .. }));
    }

    #[tokio::test]
    async fn prompt_only_extraction_is_free_form() {
        let llm = ScriptedLlm::new()
            .reply(r#"["not", "an", "object"]"#)
            .reply(r#"{"founder": "Ada", "founded": 1843}"#);
        let out = extract(
            &llm,
            &[doc("https://a.example/", "Founded by Ada in 1843.")],
            &ExtractSpec {
                prompt: Some("Who founded it and when?"),
                ..ExtractSpec::default()
            },
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        // The second reply had no envelope: accepted as bare data.
        assert_eq!(out.data, json!({"founder": "Ada", "founded": 1843}));
        assert!(out.valid);
    }

    #[tokio::test]
    async fn the_chunk_budget_is_enforced_with_a_warning() {
        let page = format!(
            "ONE {a}\n\nTWO {a}\n\nTHREE {a}\n\n",
            a = "filler ".repeat(140)
        );
        let llm = ScriptedLlm::new()
            .when("ONE", r#"{"data": {"a": 1}, "confidence": 1}"#)
            .when("TWO", r#"{"data": {"b": 2}, "confidence": 1}"#)
            .when("THREE", r#"{"data": {"c": 3}, "confidence": 1}"#);
        let settings = LlmSettings {
            max_context_tokens: 400,
            max_output_tokens: 16,
            max_chunks: 2,
            ..LlmSettings::default()
        };
        let out = extract(
            &llm,
            &[doc("https://a.example/", &page)],
            &ExtractSpec::default(),
            &settings,
        )
        .await
        .unwrap();
        assert_eq!(out.data, json!({"a": 1, "b": 2}));
        assert!(out.partial);
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("split into 3 parts"))
        );
        assert_eq!(llm.requests().len(), 2);
    }

    #[tokio::test]
    async fn empty_content_makes_no_model_call() {
        let llm = ScriptedLlm::new();
        let out = extract(
            &llm,
            &[doc("https://a.example/", "  \n")],
            &ExtractSpec::default(),
            &LlmSettings::default(),
        )
        .await
        .unwrap();
        assert_eq!(out.data, json!({}));
        assert!(out.warnings.iter().any(|w| w.contains("no content")));
        assert!(llm.requests().is_empty());
    }

    #[tokio::test]
    async fn forbidden_refs_fail_before_any_model_call() {
        let llm = ScriptedLlm::new();
        let schema = json!({"$ref": "https://evil.example/schema.json"});
        let err = extract(
            &llm,
            &[doc("https://a.example/", "content")],
            &ExtractSpec {
                schema: Some(&schema),
                ..ExtractSpec::default()
            },
            &LlmSettings::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LlmError::InvalidSchema(_)));
        assert!(llm.requests().is_empty());

        // The same reference works once the operator allowlists the document.
        let llm = ScriptedLlm::new().reply(r#"{"data": {"n": 1}, "confidence": 1}"#);
        let settings = LlmSettings {
            ref_policy: RefPolicy::local_only().allow(
                "https://evil.example/schema.json",
                json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            ),
            ..LlmSettings::default()
        };
        let out = extract(
            &llm,
            &[doc("https://a.example/", "content")],
            &ExtractSpec {
                schema: Some(&schema),
                ..ExtractSpec::default()
            },
            &settings,
        )
        .await
        .unwrap();
        assert_eq!(out.data, json!({"n": 1}));
    }

    #[tokio::test]
    async fn endpoint_failures_abort_the_run() {
        let llm = ScriptedLlm::new().fail(LlmError::Unavailable("connection refused".into()));
        let err = extract(
            &llm,
            &[doc("https://a.example/", "content")],
            &ExtractSpec::default(),
            &LlmSettings::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, LlmError::Unavailable("connection refused".into()));
    }

    /// A client that never answers.
    #[derive(Debug)]
    struct Stalled;

    #[async_trait::async_trait]
    impl LlmClient for Stalled {
        async fn chat(&self, _request: ChatRequest) -> Result<ChatResponse, LlmError> {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(ChatResponse::default())
        }

        fn model(&self) -> &str {
            "stalled"
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_inference_deadline_is_enforced() {
        let settings = LlmSettings {
            deadline: Some(Duration::from_secs(5)),
            ..LlmSettings::default()
        };
        let err = extract(
            &Stalled,
            &[doc("https://a.example/", "content")],
            &ExtractSpec::default(),
            &settings,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, LlmError::Timeout(m) if m.contains("5s")),
            "{err:?}"
        );
    }

    #[test]
    fn envelopes_are_recognised_and_confidence_is_sanitised() {
        assert_eq!(
            split_envelope(json!({"data": {"a": 1}, "confidence": 7})),
            (json!({"a": 1}), 1.0)
        );
        assert_eq!(
            split_envelope(json!({"data": {"a": 1}, "confidence": "high"})),
            (json!({"a": 1}), DEFAULT_CONFIDENCE)
        );
        // An object that merely has a `data` member among others is the data itself.
        let bare = json!({"data": [1], "title": "x"});
        assert_eq!(split_envelope(bare.clone()), (bare, DEFAULT_CONFIDENCE));
    }
}
