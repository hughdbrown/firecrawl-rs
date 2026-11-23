//! The [`LlmClient`] and [`EmbeddingsClient`] seams and their request/response types.
//!
//! Model output is always plain data here: a [`ChatResponse`] carries text, never anything the
//! crate will fetch or execute.

use std::ops::{Add, AddAssign};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::LlmError;

/// Who is speaking in a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Task rules written by ferrocrawl.
    System,
    /// The task plus delimited, untrusted data.
    User,
    /// A previous model reply (used by the repair loop).
    Assistant,
}

impl Role {
    /// Wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Speaker.
    pub role: Role,
    /// Text content.
    pub content: String,
}

impl ChatMessage {
    /// A system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
        }
    }

    /// A user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    /// An assistant message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

/// How the endpoint should constrain its output.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ResponseFormat {
    /// Free text.
    #[default]
    Text,
    /// `response_format: {type: "json_schema", ...}` (OpenAI structured outputs; Ollama maps it
    /// to a grammar).
    JsonSchema {
        /// Schema name (`[a-zA-Z0-9_-]`, at most 64 characters).
        name: String,
        /// The JSON Schema the output must satisfy.
        schema: Value,
    },
}

/// A chat-completion request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatRequest {
    /// Conversation so far.
    pub messages: Vec<ChatMessage>,
    /// Output constraint.
    pub response_format: ResponseFormat,
    /// Output token cap (`max_tokens`).
    pub max_output_tokens: Option<u32>,
    /// Sampling temperature.
    pub temperature: Option<f32>,
}

/// Why the model stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinishReason {
    /// Natural end of output.
    #[default]
    Stop,
    /// The output token cap was hit: the text is truncated.
    Length,
    /// Anything else the endpoint reported.
    Other,
}

/// Token accounting, summed over every model call an operation made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    /// Input tokens.
    pub prompt_tokens: u64,
    /// Output tokens.
    pub completion_tokens: u64,
    /// Model calls made.
    pub calls: u32,
    /// True when at least one call's counts were estimated locally because the endpoint did not
    /// report usage.
    pub estimated: bool,
}

impl Usage {
    /// Input plus output tokens.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.calls = self.calls.saturating_add(other.calls);
        self.estimated = self.estimated || other.estimated;
    }
}

impl Add for Usage {
    type Output = Usage;

    fn add(mut self, other: Self) -> Usage {
        self += other;
        self
    }
}

/// A chat-completion result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatResponse {
    /// The model's text. Untrusted data.
    pub content: String,
    /// Why generation stopped.
    pub finish_reason: FinishReason,
    /// Tokens used by this call (`calls == 1`).
    pub usage: Usage,
}

/// A chat-completion backend. Implemented by [`crate::OpenAiClient`], by the wrappers in
/// [`crate::limit`] and by [`crate::testing::ScriptedLlm`].
#[async_trait]
pub trait LlmClient: Send + Sync + std::fmt::Debug {
    /// Run one chat completion.
    ///
    /// # Errors
    /// Transport, status and response-shape failures, as [`LlmError`].
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError>;

    /// The model this client talks to (for logs and accounting).
    fn model(&self) -> &str;

    /// Whether a `json_schema` response format is worth sending. A client flips this to `false`
    /// once the endpoint has rejected one, so later calls go straight to prompt constraints.
    fn supports_json_schema(&self) -> bool {
        true
    }
}

#[async_trait]
impl<T: LlmClient + ?Sized> LlmClient for Arc<T> {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        (**self).chat(request).await
    }

    fn model(&self) -> &str {
        (**self).model()
    }

    fn supports_json_schema(&self) -> bool {
        (**self).supports_json_schema()
    }
}

/// Vectors for a batch of inputs, in input order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Embeddings {
    /// One vector per input.
    pub vectors: Vec<Vec<f32>>,
    /// Tokens used.
    pub usage: Usage,
}

/// An embeddings backend (`/v1/embeddings`).
#[async_trait]
pub trait EmbeddingsClient: Send + Sync + std::fmt::Debug {
    /// Embed `inputs`. The result has exactly one vector per input, in order.
    ///
    /// # Errors
    /// Transport, status and response-shape failures, as [`LlmError`].
    async fn embed(&self, inputs: &[String]) -> Result<Embeddings, LlmError>;

    /// The embedding model.
    fn model(&self) -> &str;
}

/// Cosine similarity of two vectors; `0.0` when either is empty, zero or of a different length.
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_accumulates() {
        let mut total = Usage::default();
        total += Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            calls: 1,
            estimated: false,
        };
        total += Usage {
            prompt_tokens: 1,
            completion_tokens: 2,
            calls: 1,
            estimated: true,
        };
        assert_eq!(total.total_tokens(), 18);
        assert_eq!(total.calls, 2);
        assert!(total.estimated);
    }

    #[test]
    fn cosine_handles_degenerate_vectors() {
        assert!((cosine_similarity(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0], &[1.0]), 0.0);
    }
}
