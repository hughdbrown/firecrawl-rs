//! OpenAI-compatible LLM client and LLM-backed formats (`PROMPT.md` milestone M11).
//!
//! Each module documents its own part; the crate-level guide arrives with the last
//! operation module.

pub mod chunk;
pub mod clean;
pub mod client;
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
