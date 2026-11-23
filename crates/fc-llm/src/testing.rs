//! A scripted fake [`LlmClient`] for deterministic tests, here and in other crates.
//!
//! Two styles, which can be combined:
//!
//! - **Queue**: [`ScriptedLlm::reply`] / [`ScriptedLlm::fail`] enqueue one outcome per call, in
//!   order. Right for multi-turn conversations (agent loops, repair turns).
//! - **Rules**: [`ScriptedLlm::when`] answers any call whose prompt contains a marker string.
//!   Right when several calls run concurrently (chunked extraction) and arrival order should
//!   not matter. Rules are consulted before the queue.
//!
//! A call that matches no rule and finds the queue empty fails with
//! [`LlmError::MalformedResponse`], so an unexpected extra call fails the test instead of
//! hanging or inventing a reply. Every request is recorded for assertions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::chunk::estimate_tokens;
use crate::client::{ChatRequest, ChatResponse, FinishReason, LlmClient, Usage};
use crate::error::LlmError;

type Outcome = Result<(String, FinishReason), LlmError>;

#[derive(Debug, Default)]
struct State {
    queue: VecDeque<Outcome>,
    rules: Vec<(String, Outcome)>,
    requests: Vec<ChatRequest>,
}

/// A scripted [`LlmClient`]. Cloning shares the script and the request log.
#[derive(Debug, Clone)]
pub struct ScriptedLlm {
    state: Arc<Mutex<State>>,
    model: String,
    json_schema: bool,
}

impl Default for ScriptedLlm {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedLlm {
    /// An empty script.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            model: "scripted".into(),
            json_schema: true,
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Report `false` from [`LlmClient::supports_json_schema`].
    #[must_use]
    pub fn without_json_schema(mut self) -> Self {
        self.json_schema = false;
        self
    }

    /// Enqueue a reply.
    #[must_use]
    pub fn reply(self, content: impl Into<String>) -> Self {
        self.push_reply(content);
        self
    }

    /// Enqueue a reply that stopped at the output token limit.
    #[must_use]
    pub fn reply_truncated(self, content: impl Into<String>) -> Self {
        let outcome = Ok((content.into(), FinishReason::Length));
        self.with_state(|state| state.queue.push_back(outcome));
        self
    }

    /// Enqueue a failure.
    #[must_use]
    pub fn fail(self, error: LlmError) -> Self {
        self.with_state(|state| state.queue.push_back(Err(error)));
        self
    }

    /// Answer every call whose messages contain `marker` with `content` (first matching rule
    /// wins; rules are checked in the order they were added).
    #[must_use]
    pub fn when(self, marker: impl Into<String>, content: impl Into<String>) -> Self {
        let rule = (marker.into(), Ok((content.into(), FinishReason::Stop)));
        self.with_state(|state| state.rules.push(rule));
        self
    }

    /// Fail every call whose messages contain `marker`.
    #[must_use]
    pub fn when_fail(self, marker: impl Into<String>, error: LlmError) -> Self {
        self.with_state(|state| state.rules.push((marker.into(), Err(error))));
        self
    }

    /// Enqueue a reply on a shared handle (for scripts extended mid-test).
    pub fn push_reply(&self, content: impl Into<String>) {
        let outcome = Ok((content.into(), FinishReason::Stop));
        self.with_state(|state| state.queue.push_back(outcome));
    }

    /// Every request received so far, in arrival order.
    #[must_use]
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.with_state(|state| state.requests.clone())
    }

    /// All message text of every request, joined (for "the prompt contained X" assertions).
    #[must_use]
    pub fn transcript(&self) -> String {
        self.requests()
            .iter()
            .flat_map(|request| request.messages.iter())
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Queued outcomes not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.with_state(|state| state.queue.len())
    }
}

#[async_trait]
impl LlmClient for ScriptedLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let prompt_tokens: usize = request
            .messages
            .iter()
            .map(|message| estimate_tokens(&message.content))
            .sum();
        let outcome = self.with_state(|state| {
            let matched = state
                .rules
                .iter()
                .find(|(marker, _)| {
                    request
                        .messages
                        .iter()
                        .any(|message| message.content.contains(marker.as_str()))
                })
                .map(|(_, outcome)| outcome.clone());
            state.requests.push(request);
            matched.or_else(|| state.queue.pop_front())
        });
        let (content, finish_reason) = outcome.unwrap_or_else(|| {
            Err(LlmError::MalformedResponse(
                "ScriptedLlm: no scripted reply left for this call".into(),
            ))
        })?;
        Ok(ChatResponse {
            usage: Usage {
                prompt_tokens: prompt_tokens as u64,
                completion_tokens: estimate_tokens(&content) as u64,
                calls: 1,
                estimated: true,
            },
            content,
            finish_reason,
        })
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn supports_json_schema(&self) -> bool {
        self.json_schema
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ChatMessage;

    fn ask(text: &str) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::user(text)],
            ..ChatRequest::default()
        }
    }

    #[tokio::test]
    async fn queue_rules_and_exhaustion() {
        let llm = ScriptedLlm::new()
            .when("chunk-b", "B")
            .reply("first")
            .fail(LlmError::Timeout("t".into()));
        assert_eq!(llm.chat(ask("about chunk-b")).await.unwrap().content, "B");
        assert_eq!(
            llm.remaining(),
            2,
            "a rule match does not consume the queue"
        );
        let first = llm.chat(ask("hello")).await.unwrap();
        assert_eq!(first.content, "first");
        assert_eq!(first.usage.calls, 1);
        assert!(first.usage.estimated);
        assert_eq!(
            llm.chat(ask("x")).await.unwrap_err(),
            LlmError::Timeout("t".into())
        );
        assert!(matches!(
            llm.chat(ask("x")).await,
            Err(LlmError::MalformedResponse(_))
        ));
        assert_eq!(llm.requests().len(), 4);
        assert!(llm.transcript().contains("about chunk-b"));
        assert!(
            !ScriptedLlm::new()
                .without_json_schema()
                .supports_json_schema()
        );
    }
}
