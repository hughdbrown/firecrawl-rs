//! OpenAI-compatible LLM client and LLM-backed formats (`PROMPT.md` milestone M11).
//!
//! # Map of the crate
//!
//! | Need | Use |
//! |---|---|
//! | Which endpoint a request uses; ZDR approval | [`resolve_default`], [`resolve_agent`], [`resolve_embeddings`], [`ZdrApprovals`] |
//! | Talk to an endpoint | [`OpenAiClient`], [`OpenAiEmbeddings`] (both over `fc_net::ServiceClient`) |
//! | Cap concurrency, meter tokens | [`LlmLimiter`] + [`Limited`], [`UsageMeter`] + [`Metered`] |
//! | Scrape formats | [`json_format`], [`summarize`], [`answer_question`], [`product_format`], [`menu_format`] |
//! | Scrape options | [`clean_content`] (`onlyCleanContent`), [`check_prompt_injection`], [`redact_pii`] |
//! | Crawl `prompt` / params-preview | [`derive_crawl_params`] |
//! | `/v2/extract` core | [`extract()`] |
//! | Structured output primitive | [`generate_structured`] |
//! | Merging on its own | [`merge_fragments`] |
//! | Tests in other crates | [`testing::ScriptedLlm`] |
//!
//! # Typical wiring
//!
//! ```ignore
//! let endpoint = fc_llm::resolve_default(&config.llm);
//! if request.zero_data_retention {
//!     approvals.require([&endpoint])?;          // before any fetch
//! }
//! let client = Limited::new(OpenAiClient::new(&endpoint, user_agent, timeout)?, limiter.clone());
//! let settings = LlmSettings::from_config(&config.llm);
//!
//! if options.check_prompt_injection {
//!     let report = check_prompt_injection(Some(&client), &markdown, &settings).await;
//!     if let Some(warning) = report.into_result()? { document.warn(warning); }   // 403 on detection
//! }
//! let summary = summarize(&client, &markdown, &settings).await?;
//! document.summary = Some(summary.value);
//! ```
//!
//! # Prompt-injection posture
//!
//! Page content only ever enters a prompt as delimited user data ([`prompt`]), and model output
//! only ever leaves this crate as data: no function here fetches a URL, and none returns a type
//! that a caller would fetch. The single exception, [`derive_crawl_params`], returns *filters*
//! derived from the caller's own prompt, which the caller must re-validate.

pub mod chunk;
pub mod clean;
pub mod client;
pub mod crawl;
pub mod endpoints;
pub mod error;
pub mod extract;
pub mod formats;
pub mod injection;
pub mod limit;
pub mod merge;
pub mod openai;
pub mod outcome;
pub mod pii;
pub mod prompt;
pub mod schema;
pub mod settings;
pub mod structured;
pub mod testing;

pub use chunk::{Chunk, chunk_text, estimate_tokens};
pub use clean::{CLEAN_SKIPPED_WARNING, clean_content};
pub use client::{
    ChatMessage, ChatRequest, ChatResponse, Embeddings, EmbeddingsClient, FinishReason, LlmClient,
    ResponseFormat, Role, Usage, cosine_similarity,
};
pub use crawl::{DerivedCrawlParams, DerivedSitemap, derive_crawl_params};
pub use endpoints::{
    ApprovalLedger, Endpoint, EndpointFingerprint, EndpointReport, EndpointRole, ZdrApprovals,
    ZdrLoad, ZdrStatus, all_endpoints, require_enabled, resolve_agent, resolve_default,
    resolve_embeddings,
};
pub use error::LlmError;
pub use extract::{ExtractSpec, Extraction, SourceDoc, extract};
pub use formats::{
    NO_MENU_WARNING, NO_PRODUCT_WARNING, answer_question, json_format, menu_format, menu_schema,
    product_format, product_schema, summarize,
};
pub use injection::{
    Detector, InjectionFinding, InjectionReport, InjectionVerdict, check_prompt_injection,
};
pub use limit::{Limited, LlmLimiter, Metered, UsageMeter};
pub use merge::{Candidate, Conflict, Fragment, Merged, Provenance, SourceRef, merge_fragments};
pub use openai::{OpenAiClient, OpenAiEmbeddings};
pub use outcome::Outcome;
pub use pii::{PiiEntity, PiiSpan, apply_redactions, detect_pii, merge_spans, redact_pii};
pub use schema::{CompiledSchema, RefPolicy};
pub use settings::{LlmSettings, StructuredMode};
pub use structured::{Structured, generate_structured, generate_text, parse_json_output};
