//! OpenAI-compatible LLM client and LLM-backed formats (`PROMPT.md` milestone M11).
//!
//! Each module documents its own part; the crate-level guide arrives with the last
//! operation module.

pub mod chunk;
pub mod client;
pub mod endpoints;
pub mod error;
pub mod limit;
pub mod openai;
pub mod testing;

pub use chunk::{Chunk, chunk_text, estimate_tokens};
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
pub use limit::{Limited, LlmLimiter, Metered, UsageMeter};
pub use openai::{OpenAiClient, OpenAiEmbeddings};
