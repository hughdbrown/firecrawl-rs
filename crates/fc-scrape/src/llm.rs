//! Everything that happens to a document after it was fetched (or loaded from the cache) and
//! before it is returned: `checkPromptInjection`, `onlyCleanContent`, `redactPII`, the
//! LLM-backed formats and `changeTracking`.
//!
//! # Order
//!
//! 1. **Injection check**, on the page as fetched. A detection aborts before any other model
//!    call sees the content.
//! 2. **Change comparison**, on the page's own Markdown, so the history never depends on which
//!    cleaning or redaction a request asked for.
//! 3. **Cleaning**, then **redaction** of the Markdown.
//! 4. **LLM formats, highlights and change diffs**, computed from the cleaned and redacted text,
//!    so nothing derived from the page can carry what redaction removed.
//! 5. The change-tracking **snapshot** is recorded last, so a request that failed half-way does
//!    not swallow a change.
//!
//! The same code runs on cache hits, which is what re-applies the privacy steps to them.
//!
//! # Budgets
//!
//! All model work of one request shares one deadline (`llm.deadline_secs`) and one usage meter
//! (`metadata.tokensUsed`). The request `timeout` covers loading the page, as documented, not
//! inference. Dropping the future (a cancelled or disconnected request) drops every model call
//! in flight.

use std::borrow::Cow;
use std::time::Duration;

use fc_core::scrape::{
    ChangeTrackingMode, ChangeTrackingResult, ChangeTrackingSpec, Document, Format, JsonSpec,
    QuerySpec, RedactMode, RedactPii, ScrapeOptions, ScrapeRequest,
};
use fc_core::{FcError, FcResult, PrincipalId};
use fc_llm::{
    CompiledSchema, LlmClient, LlmRuntime, LlmSettings, Outcome, PiiEntity, PiiSpan, SourceDoc,
    UsageMeter,
};
use fc_pii::Entity;
use fc_store::ContentSnapshot;
use futures::future::{BoxFuture, FutureExt as _, try_join_all};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use tokio::time::Instant;
use url::Url;

use crate::{Scraper, content_hash, git_diff, normalized_url, rfc3339};

/// Characters of highlights returned (as in the extraction stage).
const HIGHLIGHT_CHARS: usize = 2000;

/// The first requested feature that needs a model.
fn model_feature(o: &ScrapeOptions) -> Option<String> {
    if let Some(format) = o.formats.iter().find(|f| f.needs_llm()) {
        return Some(match format {
            Format::ChangeTracking(_) => "formats.changeTracking modes.json".into(),
            other => format!("formats.{}", other.name()),
        });
    }
    if o.only_clean_content {
        return Some("onlyCleanContent".into());
    }
    if o.check_prompt_injection {
        return Some("checkPromptInjection".into());
    }
    if o.redact_pii
        .as_ref()
        .is_some_and(|r| r.mode != RedactMode::Fast)
    {
        return Some("redactPII mode accurate/aggressive".into());
    }
    None
}

/// The error for a feature that needs a model when none is configured.
pub(crate) fn unavailable(feature: &str) -> FcError {
    FcError::unavailable(
        &format!("The LLM endpoint needed by `{feature}`"),
        "set `llm.enabled = true` and `llm.model` in ferrocrawl.toml",
    )
    .with_details(json!({ "feature": feature }))
}

/// Reject LLM-backed options that can't be honored, before any fetch.
pub(crate) fn check(llm: Option<&LlmRuntime>, o: &ScrapeOptions) -> FcResult<()> {
    if o.only_clean_content && o.zero_data_retention {
        return Err(FcError::bad_request(
            "onlyCleanContent is not supported with zeroDataRetention",
        ));
    }
    let Some(feature) = model_feature(o) else {
        return Ok(());
    };
    let llm = llm.ok_or_else(|| unavailable(&feature))?;
    if o.zero_data_retention {
        llm.require_zdr(&llm.endpoint())?;
    }
    if o.wants("question") && o.wants("query") {
        // Both are returned as `answer`.
        return Err(FcError::bad_request(
            "formats question and query can't be combined: each is returned as `answer`",
        ));
    }
    let refs = llm.settings().ref_policy;
    for format in &o.formats {
        match format {
            Format::Json(JsonSpec {
                schema: Some(schema),
                ..
            }) => {
                CompiledSchema::compile(schema, &refs)?;
            }
            Format::ChangeTracking(spec) if spec.modes.contains(&ChangeTrackingMode::Json) => {
                match &spec.schema {
                    Some(schema) => {
                        CompiledSchema::compile(schema, &refs)?;
                    }
                    None if spec.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) => {
                        return Err(FcError::bad_request(
                            "changeTracking json mode needs a schema or a prompt",
                        ));
                    }
                    None => {}
                }
            }
            Format::Question(question)
            | Format::Query(QuerySpec {
                prompt: question, ..
            }) => {
                let length = question.trim().chars().count();
                if length == 0 || length > fc_llm::formats::MAX_QUESTION_CHARS {
                    return Err(FcError::bad_request(format!(
                        "{} must be 1 to {} characters",
                        format.name(),
                        fc_llm::formats::MAX_QUESTION_CHARS
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether the steps in this module need the page's Markdown even if it wasn't requested.
fn needs_markdown(o: &ScrapeOptions) -> bool {
    model_feature(o).is_some() || o.redact_pii.is_some()
}

/// `req`, with the Markdown format added when the later steps work on it.
/// [`Scraper::finish`] removes it again.
pub(crate) fn with_markdown(req: &ScrapeRequest) -> Cow<'_, ScrapeRequest> {
    if req.options.wants("markdown") || !needs_markdown(&req.options) {
        return Cow::Borrowed(req);
    }
    let mut augmented = req.clone();
    augmented.options.formats.push(Format::Markdown);
    Cow::Owned(augmented)
}

/// The model as one request uses it.
struct Model {
    client: std::sync::Arc<dyn LlmClient>,
    settings: LlmSettings,
    deadline: Instant,
    meter: UsageMeter,
}

impl Model {
    fn new(llm: &LlmRuntime) -> Self {
        let settings = llm.settings();
        let meter = UsageMeter::new();
        Self {
            client: llm.client(&meter),
            deadline: Instant::now() + settings.deadline.unwrap_or(Duration::from_secs(300)),
            settings,
            meter,
        }
    }

    fn client(&self) -> &dyn LlmClient {
        self.client.as_ref()
    }

    /// Settings bounded by what is left of the request's inference time.
    fn settings(&self) -> LlmSettings {
        LlmSettings {
            deadline: Some(self.deadline.saturating_duration_since(Instant::now())),
            ..self.settings.clone()
        }
    }
}

fn require<'a>(model: Option<&'a Model>, feature: &str) -> FcResult<&'a Model> {
    model.ok_or_else(|| unavailable(feature))
}

/// What the previous snapshot says about the page.
struct Comparison {
    spec: ChangeTrackingSpec,
    url: String,
    markdown: String,
    previous: Option<ContentSnapshot>,
    status: &'static str,
    record: bool,
}

/// One LLM format's output.
enum Produced {
    Json(Value),
    Summary(String),
    Answer(String),
    Product(Option<Value>),
    Menu(Value),
}

type Work<'a> = BoxFuture<'a, FcResult<(Produced, Vec<String>)>>;

fn produced<T>(outcome: Outcome<T>, wrap: impl Fn(T) -> Produced) -> (Produced, Vec<String>) {
    (wrap(outcome.value), outcome.warnings)
}

async fn run_format(
    model: &Model,
    format: &Format,
    url: &str,
    text: &str,
) -> FcResult<(Produced, Vec<String>)> {
    let (client, settings) = (model.client(), model.settings());
    Ok(match format {
        Format::Json(spec) => {
            let page = SourceDoc {
                url: Some(url),
                content: text,
            };
            let out = fc_llm::json_format(client, page, spec, &settings).await?;
            (Produced::Json(out.data), out.warnings)
        }
        Format::Question(question) => produced(
            fc_llm::answer_question(client, text, question, &settings).await?,
            Produced::Answer,
        ),
        Format::Query(query) if query.direct_quote => produced(
            fc_llm::quote_answer(client, text, &query.prompt, &settings).await?,
            Produced::Answer,
        ),
        Format::Query(query) => produced(
            fc_llm::answer_question(client, text, &query.prompt, &settings).await?,
            Produced::Answer,
        ),
        Format::Product => produced(
            fc_llm::product_format(client, url, text, &settings).await?,
            Produced::Product,
        ),
        Format::Menu => produced(
            fc_llm::menu_format(client, url, text, &settings).await?,
            Produced::Menu,
        ),
        _ => produced(
            fc_llm::summarize(client, text, &settings).await?,
            Produced::Summary,
        ),
    })
}

fn pii_entity(entity: Entity) -> PiiEntity {
    match entity {
        Entity::Person => PiiEntity::Person,
        Entity::Email => PiiEntity::Email,
        Entity::Phone => PiiEntity::Phone,
        Entity::Location => PiiEntity::Location,
        Entity::Financial => PiiEntity::Financial,
        Entity::Secret => PiiEntity::Secret,
    }
}

/// A redaction that was worked out for one text and can be applied to others from the same page.
struct Redactor<'a> {
    options: &'a RedactPii,
    /// Exact substrings the model named.
    named: Vec<(String, PiiEntity)>,
}

impl<'a> Redactor<'a> {
    /// Work out the redaction of `text`. Fails closed: no partially analysed text is returned.
    async fn prepare(
        options: &'a RedactPii,
        text: &str,
        model: Option<&Model>,
        warnings: &mut Vec<String>,
    ) -> FcResult<Self> {
        let mut named = Vec::new();
        if options.mode != RedactMode::Fast && !text.trim().is_empty() {
            let model = require(model, "redactPII")?;
            let entities: Vec<PiiEntity> = options
                .entities
                .iter()
                .filter_map(|e| PiiEntity::parse(e))
                .collect();
            let found =
                fc_llm::detect_pii(model.client(), text, &entities, &model.settings()).await?;
            warnings.extend(found.warnings);
            named = found
                .value
                .iter()
                .map(|span| (text[span.start..span.end].to_string(), span.entity))
                .collect();
            named.sort_unstable();
            named.dedup();
        }
        Ok(Self { options, named })
    }

    fn apply(&self, text: &str) -> String {
        let mut spans: Vec<PiiSpan> = Vec::new();
        for (needle, entity) in &self.named {
            spans.extend(text.match_indices(needle).map(|(start, found)| PiiSpan {
                start,
                end: start + found.len(),
                entity: *entity,
            }));
        }
        if self.options.mode != RedactMode::Accurate {
            let requested: Vec<Entity> = self
                .options
                .entities
                .iter()
                .filter_map(|e| Entity::parse(e))
                .collect();
            let wanted = if requested.is_empty() {
                Entity::ALL.to_vec()
            } else {
                requested
            };
            spans.extend(
                fc_pii::detect(text, &wanted)
                    .into_iter()
                    .map(|span| PiiSpan {
                        start: span.start,
                        end: span.end,
                        entity: pii_entity(span.entity),
                    }),
            );
        }
        fc_llm::apply_redactions(text, &spans, self.options.replace_style)
    }

    /// Redact the text of layout blocks. Their offsets into the Markdown no longer hold
    /// (documented: null when a transform rewrote the fragment).
    fn apply_blocks(&self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, member) in map.iter_mut() {
                    match (key.as_str(), &mut *member) {
                        ("content", Value::String(text)) => *text = self.apply(text),
                        ("markdownSpan", span) => *span = Value::Null,
                        (_, other) => self.apply_blocks(other),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.apply_blocks(item)),
            _ => {}
        }
    }
}

/// What the injection check reads: everything textual that reaches a model or the caller as
/// page prose.
fn scan_text(doc: &Document) -> String {
    let prose = page_text(doc);
    [
        doc.metadata.title.as_deref(),
        doc.metadata.description.as_deref(),
        Some(prose.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Include fragments that the assembled Markdown may not repeat verbatim.
fn page_text(doc: &Document) -> String {
    fn append(text: &mut String, fragment: &str) {
        if !text.contains(fragment.trim()) {
            text.push_str("\n\n");
            text.push_str(fragment);
        }
    }
    fn blocks(text: &mut String, value: &Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    if let ("content", Value::String(fragment)) = (key.as_str(), value) {
                        append(text, fragment);
                    } else {
                        blocks(text, value);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| blocks(text, item)),
            _ => {}
        }
    }
    let mut text = doc.markdown.clone().unwrap_or_default();
    for (_, page) in doc.pages.iter().flatten() {
        append(&mut text, page);
    }
    if let Some(value) = &doc.blocks {
        blocks(&mut text, value);
    }
    text
}

/// Requested outputs the scan does not read.
fn unscanned(o: &ScrapeOptions, doc: &Document) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = o
        .formats
        .iter()
        .map(Format::name)
        .filter(|name| {
            matches!(
                *name,
                "html" | "rawHtml" | "rawBase64" | "screenshot" | "audio" | "video" | "attributes"
            )
        })
        .collect();
    if doc.actions.is_some() {
        names.push("actions");
    }
    if doc.markdown.is_none() {
        names.push("the page (no text was extracted from it)");
    }
    names
}

/// `{field: {previous, current}}` for every field of the schema or of either extraction.
fn field_comparison(schema: Option<&Value>, previous: &Value, current: &Value) -> Value {
    let mut fields: Vec<&str> = Vec::new();
    let declared = schema.and_then(|s| s.get("properties"));
    for object in [declared, Some(previous), Some(current)]
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        for name in object.keys() {
            if !fields.contains(&name.as_str()) {
                fields.push(name);
            }
        }
    }
    let at = |value: &Value, name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    for name in fields {
        out.insert(
            name.to_string(),
            json!({ "previous": at(previous, name), "current": at(current, name) }),
        );
    }
    Value::Object(out)
}

impl Scraper {
    /// Apply the requested transformations and formats to a fetched or cached document (see the
    /// module docs). `req` is the caller's request, without the Markdown [`with_markdown`] adds.
    pub(crate) async fn finish(
        &self,
        principal: &PrincipalId,
        req: &ScrapeRequest,
        mut doc: Document,
    ) -> FcResult<Document> {
        let o = &req.options;
        let model = model_feature(o).and(self.llm.as_ref()).map(Model::new);
        let model = model.as_ref();
        if o.check_prompt_injection {
            check_injection(require(model, "checkPromptInjection")?, o, &mut doc).await?;
        }
        let comparison = self.compare(principal, req, &doc).await?;
        if o.only_clean_content {
            clean(require(model, "onlyCleanContent")?, &mut doc).await?;
        }
        if let Some(options) = &o.redact_pii {
            redact(options, model, o, &mut doc).await?;
        }
        if let Some(model) = model {
            run_formats(model, o, &mut doc).await?;
        }
        if let Some(comparison) = comparison {
            self.report_changes(principal, o, model, comparison, &mut doc)
                .await?;
        }
        if !o.wants("markdown") {
            doc.markdown = None;
        }
        if let Some(model) = model {
            doc.metadata.tokens_used = Some(model.meter.snapshot().total_tokens());
        }
        Ok(doc)
    }

    /// Compare the page with its previous snapshot, for a `changeTracking` request.
    async fn compare(
        &self,
        principal: &PrincipalId,
        req: &ScrapeRequest,
        doc: &Document,
    ) -> FcResult<Option<Comparison>> {
        let Some(spec) = req.options.formats.iter().find_map(|f| match f {
            Format::ChangeTracking(spec) => Some(spec.clone()),
            _ => None,
        }) else {
            return Ok(None);
        };
        let Some(history) = &self.changes else {
            return Err(FcError::not_implemented(
                "changeTracking — requires the persistent change history; no storage is \
                 configured for this process",
            ));
        };
        let code = doc.metadata.status_code;
        let removed = matches!(code, 404 | 410);
        // `removed` is reported only on positive evidence (404/410). A timeout, 5xx, block or
        // policy failure is an error, never `removed`; other statuses carry no comparison.
        if !(200..300).contains(&code) && !removed {
            return Ok(None);
        }
        let markdown = doc.markdown.clone().unwrap_or_default();
        let url =
            normalized_url(&Url::parse(&doc.metadata.url).unwrap_or_else(|_| req.url.clone()));
        let tag = spec.tag.clone().unwrap_or_default();
        let previous = history.previous(principal, &url, &tag).await?;
        let status = match &previous {
            None => "new",
            Some(_) if removed => "removed",
            Some(prev) if prev.content_hash == content_hash(&markdown) => "same",
            Some(_) => "changed",
        };
        Ok(Some(Comparison {
            spec,
            url,
            markdown,
            previous,
            status,
            record: !removed,
        }))
    }

    /// Fill `changeTracking` and record the new snapshot.
    async fn report_changes(
        &self,
        principal: &PrincipalId,
        o: &ScrapeOptions,
        model: Option<&Model>,
        comparison: Comparison,
        doc: &mut Document,
    ) -> FcResult<()> {
        let (mut diff, mut fields) = (None, None);
        if let Some(prev) = comparison
            .previous
            .as_ref()
            .filter(|_| comparison.status == "changed")
        {
            let (mut old, mut new) = (prev.markdown.clone(), comparison.markdown.clone());
            let spec = &comparison.spec;
            if let Some(options) = o.redact_pii.as_ref().filter(|_| !spec.modes.is_empty()) {
                for text in [&mut old, &mut new] {
                    let redactor =
                        Redactor::prepare(options, text, model, &mut doc.warnings).await?;
                    *text = redactor.apply(text);
                }
            }
            if spec.modes.contains(&ChangeTrackingMode::GitDiff) {
                diff = Some(Value::String(git_diff(&old, &new)));
            }
            if spec.modes.contains(&ChangeTrackingMode::Json) {
                let model = require(model, "formats.changeTracking modes.json")?;
                let json = JsonSpec {
                    schema: spec.schema.clone(),
                    prompt: spec.prompt.clone(),
                };
                let extract = |content| {
                    let page = SourceDoc { url: None, content };
                    let (json, settings) = (&json, model.settings());
                    async move { fc_llm::json_format(model.client(), page, json, &settings).await }
                };
                let (previous, current) = tokio::try_join!(extract(&old), extract(&new))?;
                fields = Some(field_comparison(
                    spec.schema.as_ref(),
                    &previous.data,
                    &current.data,
                ));
                doc.warnings.extend(current.warnings);
            }
        }
        let now: OffsetDateTime = self.clock.now_utc();
        if comparison.record
            && let Some(history) = &self.changes
        {
            history
                .record(
                    principal,
                    &comparison.url,
                    comparison.spec.tag.as_deref().unwrap_or_default(),
                    &ContentSnapshot {
                        content_hash: content_hash(&comparison.markdown),
                        markdown: comparison.markdown,
                        scraped_at: now,
                    },
                )
                .await?;
        }
        doc.change_tracking = Some(ChangeTrackingResult {
            previous_scrape_at: comparison.previous.map(|p| rfc3339(p.scraped_at)),
            change_status: comparison.status,
            // Discoverability ("hidden") needs the link graph of a crawl.
            visibility: "visible",
            diff,
            json: fields,
        });
        Ok(())
    }
}

async fn check_injection(model: &Model, o: &ScrapeOptions, doc: &mut Document) -> FcResult<()> {
    let text = scan_text(doc);
    let report =
        fc_llm::check_prompt_injection(Some(model.client()), &text, &model.settings()).await;
    if let Some(warning) = report.into_result()? {
        doc.warn(warning);
    }
    let skipped = unscanned(o, doc);
    if !skipped.is_empty() {
        doc.warn(format!(
            "The prompt injection check read the page's Markdown, title and description; it did \
             not cover: {}.",
            skipped.join(", ")
        ));
    }
    Ok(())
}

async fn clean(model: &Model, doc: &mut Document) -> FcResult<()> {
    let Some(markdown) = doc.markdown.as_deref().filter(|m| !m.trim().is_empty()) else {
        return Ok(());
    };
    let out = fc_llm::clean_content(model.client(), markdown, &model.settings()).await?;
    doc.warnings.extend(out.warnings);
    if let Some(cleaned) = out.value {
        doc.markdown = Some(cleaned);
    }
    Ok(())
}

async fn redact(
    options: &RedactPii,
    model: Option<&Model>,
    o: &ScrapeOptions,
    doc: &mut Document,
) -> FcResult<()> {
    // Pages and blocks carry text the assembled Markdown may not repeat exactly, so the model
    // reads them too when they were requested.
    let text = page_text(doc);
    let redactor = Redactor::prepare(options, &text, model, &mut doc.warnings).await?;
    if let Some(markdown) = &mut doc.markdown {
        *markdown = redactor.apply(markdown);
    }
    for (_, page) in doc.pages.iter_mut().flatten() {
        *page = redactor.apply(page);
    }
    if let Some(blocks) = &mut doc.blocks {
        redactor.apply_blocks(blocks);
    }
    if let Some(Format::Highlights(query)) = o.formats.iter().find(|f| f.name() == "highlights") {
        doc.highlights = Some(fc_extract::highlights(
            doc.markdown.as_deref().unwrap_or_default(),
            query,
            HIGHLIGHT_CHARS,
        ));
    }
    Ok(())
}

async fn run_formats(model: &Model, o: &ScrapeOptions, doc: &mut Document) -> FcResult<()> {
    let text = doc.markdown.clone().unwrap_or_default();
    let url = doc.metadata.url.clone();
    let work: Vec<Work<'_>> = o
        .formats
        .iter()
        .filter(|f| f.needs_llm() && !matches!(f, Format::ChangeTracking(_)))
        .map(|format| run_format(model, format, &url, &text).boxed())
        .collect();
    // Formats run concurrently; the process-wide limiter decides how many calls are in flight.
    for (value, warnings) in try_join_all(work).await? {
        doc.warnings.extend(warnings);
        match value {
            Produced::Json(value) => doc.json = Some(value),
            Produced::Summary(text) => doc.summary = Some(text),
            Produced::Answer(text) => doc.answer = Some(text),
            Produced::Product(value) => doc.product = value,
            Produced::Menu(value) => doc.menu = Some(value),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accurate_redaction_reads_text_present_only_in_layout_blocks() {
        let llm = fc_llm::testing::ScriptedLlm::new()
            .when(
                "Ada Lovelace",
                r#"{"entities":[{"text":"Ada Lovelace","type":"PERSON"}]}"#,
            )
            .reply(r#"{"entities":[]}"#);
        let runtime = LlmRuntime::with_client(
            &fc_core::config::Config::default(),
            fc_llm::ZdrApprovals::default(),
            std::sync::Arc::new(llm),
        );
        let options = RedactPii {
            mode: RedactMode::Accurate,
            ..RedactPii::default()
        };
        let mut doc = Document {
            markdown: Some("A document.".into()),
            blocks: Some(
                json!([{ "items": [{"content": "Ada Lovelace", "markdownSpan": [0, 12]}] }]),
            ),
            ..Document::default()
        };
        redact(
            &options,
            Some(&Model::new(&runtime)),
            &ScrapeOptions::default(),
            &mut doc,
        )
        .await
        .unwrap();
        assert_eq!(
            doc.blocks.as_ref().unwrap()[0]["items"][0]["content"],
            "<PERSON>"
        );
    }

    #[test]
    fn field_comparison_lists_every_field_once() {
        let schema = json!({"type": "object", "properties": {"price": {}, "stock": {}}});
        let out = field_comparison(
            Some(&schema),
            &json!({"price": "$1"}),
            &json!({"price": "$2", "extra": true}),
        );
        assert_eq!(
            out,
            json!({
                "price": {"previous": "$1", "current": "$2"},
                "stock": {"previous": null, "current": null},
                "extra": {"previous": null, "current": true},
            })
        );
    }

    #[test]
    fn blocks_are_redacted_and_lose_their_offsets() {
        let options = RedactPii {
            mode: RedactMode::Fast,
            ..RedactPii::default()
        };
        let redactor = Redactor {
            options: &options,
            named: vec![("Ada".into(), PiiEntity::Person)],
        };
        let mut blocks = json!([{"pageNumber": 1, "items": [
            {"id": "p1.b0", "content": "Ada, ada@example.com", "markdownSpan": [0, 20]}]}]);
        redactor.apply_blocks(&mut blocks);
        assert_eq!(
            blocks[0]["items"][0],
            json!({"id": "p1.b0", "content": "<PERSON>, <EMAIL>", "markdownSpan": null})
        );
    }
}
