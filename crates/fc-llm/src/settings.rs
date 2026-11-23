//! Per-operation settings and the LLM work budgets of `PROMPT.md` §2.15.6 (chunks per request,
//! output tokens, repair attempts, total inference time).

use std::time::Duration;

use fc_core::config::LlmConfig;

use crate::schema::RefPolicy;

/// How structured output is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StructuredMode {
    /// Send a JSON-schema `response_format`; if the endpoint rejects it, fall back to prompt
    /// constraints. The output is validated either way.
    #[default]
    Auto,
    /// Never send `response_format`: prompt constraints, validation and repairs only.
    PromptOnly,
}

/// Settings shared by every LLM-backed operation.
#[derive(Debug, Clone)]
pub struct LlmSettings {
    /// The model's context window, in tokens. Content is chunked to fit under it.
    pub max_context_tokens: usize,
    /// Output token cap per model call.
    pub max_output_tokens: u32,
    /// Extra model calls allowed to repair one malformed or non-conforming output.
    pub max_repair_attempts: u32,
    /// Most chunks one operation may send to the model.
    pub max_chunks: usize,
    /// Chunk calls an operation issues at once. The process-wide cap is the
    /// [`crate::LlmLimiter`] wrapped around the client; this only bounds one operation's share.
    pub chunk_concurrency: usize,
    /// Deadline for the whole operation (total inference time). `None` leaves only the HTTP
    /// client's per-request timeout.
    pub deadline: Option<Duration>,
    /// Sampling temperature. Extraction wants determinism.
    pub temperature: f32,
    /// How structured output is requested.
    pub structured_mode: StructuredMode,
    /// Which `$ref` targets caller schemas may use.
    pub ref_policy: RefPolicy,
}

impl Default for LlmSettings {
    fn default() -> Self {
        Self::from_config(&LlmConfig::default())
    }
}

impl LlmSettings {
    /// Settings from `[llm]`, with the budgets the configuration does not expose at their
    /// defaults.
    #[must_use]
    pub fn from_config(config: &LlmConfig) -> Self {
        Self {
            max_context_tokens: config.max_context_tokens,
            max_output_tokens: 4096,
            max_repair_attempts: config.max_repair_attempts,
            max_chunks: 32,
            chunk_concurrency: 4,
            deadline: Some(Duration::from_secs(300)),
            temperature: 0.0,
            structured_mode: StructuredMode::Auto,
            ref_policy: RefPolicy::local_only(),
        }
    }

    /// Output tokens reserved per call: the cap, but never more than a quarter of the context.
    #[must_use]
    pub fn reserved_output_tokens(&self) -> usize {
        let cap = usize::try_from(self.max_output_tokens).unwrap_or(usize::MAX);
        cap.min(self.max_context_tokens / 4).max(1)
    }

    /// Tokens of page content one call may carry, given `overhead_tokens` of instructions and
    /// schema. Leaves a 10% margin for token-estimate error and never goes below a small floor,
    /// so an oversized schema degrades into more chunks instead of an empty budget.
    #[must_use]
    pub fn content_budget(&self, overhead_tokens: usize) -> usize {
        const FLOOR: usize = 256;
        let margin = self.max_context_tokens / 10;
        self.max_context_tokens
            .saturating_sub(self.reserved_output_tokens())
            .saturating_sub(overhead_tokens)
            .saturating_sub(margin)
            .max(FLOOR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_follow_the_configuration() {
        let config = LlmConfig {
            max_context_tokens: 8000,
            max_repair_attempts: 3,
            ..LlmConfig::default()
        };
        let settings = LlmSettings::from_config(&config);
        assert_eq!(settings.max_context_tokens, 8000);
        assert_eq!(settings.max_repair_attempts, 3);
        assert_eq!(settings.reserved_output_tokens(), 2000);
        assert_eq!(settings.content_budget(200), 8000 - 2000 - 200 - 800);
        assert_eq!(settings.content_budget(1_000_000), 256);
    }
}
