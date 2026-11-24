//! The process-wide LLM runtime: one place that owns the configured endpoints, the shared
//! concurrency limit (`budgets.max_llm_concurrency`), retries, usage accounting and ZDR
//! approvals. Everything that calls a model (scrape formats, extract, crawl prompts, agents)
//! takes its client from here, so the limit and the approvals hold across all of them.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fc_core::config::Config;

use crate::client::{ChatRequest, ChatResponse, LlmClient};
use crate::endpoints::{
    Endpoint, ZdrApprovals, require_enabled, resolve_agent, resolve_default, resolve_embeddings,
};
use crate::error::LlmError;
use crate::limit::{Limited, LlmLimiter, Metered, UsageMeter};
use crate::openai::{OpenAiClient, OpenAiEmbeddings};
use crate::settings::LlmSettings;

/// Delays before each retry of a transient endpoint failure.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(1000)];

/// An [`LlmClient`] that retries transient endpoint failures (429, 5xx, connection errors).
/// Timeouts are not retried: they already used up the call's time budget.
#[derive(Debug)]
struct Retrying<C> {
    inner: C,
}

fn transient(error: &LlmError) -> bool {
    error.retryable() && !matches!(error, LlmError::Timeout(_))
}

#[async_trait]
impl<C: LlmClient> LlmClient for Retrying<C> {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        for delay in RETRY_DELAYS {
            match self.inner.chat(request.clone()).await {
                Err(error) if transient(&error) => {
                    tracing::debug!(%error, "retrying a model call");
                    tokio::time::sleep(delay).await;
                }
                outcome => return outcome,
            }
        }
        self.inner.chat(request).await
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn supports_json_schema(&self) -> bool {
        self.inner.supports_json_schema()
    }
}

#[derive(Debug)]
struct Inner {
    config: Config,
    default: Arc<dyn LlmClient>,
    approvals: ZdrApprovals,
    limiter: LlmLimiter,
    usage: UsageMeter,
}

/// See the module docs. Cheap to clone; clones share the limit, the usage totals and the
/// approvals.
#[derive(Debug, Clone)]
pub struct LlmRuntime {
    inner: Arc<Inner>,
}

impl LlmRuntime {
    /// The runtime for `config`, or `None` when `llm.enabled` is false.
    ///
    /// # Errors
    /// [`LlmError::Disabled`] when enabled without a model; [`LlmError::Config`] for an
    /// unusable base URL.
    pub fn from_config(config: &Config, approvals: ZdrApprovals) -> Result<Option<Self>, LlmError> {
        if !config.llm.enabled {
            return Ok(None);
        }
        require_enabled(&config.llm)?;
        let client = connect(config, &resolve_default(&config.llm))?;
        Ok(Some(Self::with_client(config, approvals, client)))
    }

    /// A runtime over a given client for the default endpoint (tests).
    #[must_use]
    pub fn with_client(
        config: &Config,
        approvals: ZdrApprovals,
        client: Arc<dyn LlmClient>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                config: config.clone(),
                default: client,
                approvals,
                limiter: LlmLimiter::new(config.budgets.max_llm_concurrency),
                usage: UsageMeter::new(),
            }),
        }
    }

    /// The effective default endpoint.
    #[must_use]
    pub fn endpoint(&self) -> Endpoint {
        resolve_default(&self.inner.config.llm)
    }

    /// A client for the default endpoint that records its usage in `meter` as well as in the
    /// process totals.
    #[must_use]
    pub fn client(&self, meter: &UsageMeter) -> Arc<dyn LlmClient> {
        self.wrap(self.inner.default.clone(), meter)
    }

    /// A client for an agent request's `model`, with the endpoint it talks to (check it with
    /// [`LlmRuntime::require_zdr`] under ZDR).
    ///
    /// # Errors
    /// As [`LlmRuntime::from_config`], for the override's own endpoint.
    pub fn agent_client(
        &self,
        model: Option<&str>,
        meter: &UsageMeter,
    ) -> Result<(Endpoint, Arc<dyn LlmClient>), LlmError> {
        let config = &self.inner.config;
        let endpoint = resolve_agent(&config.llm, model);
        if endpoint.fingerprint() == self.endpoint().fingerprint() {
            return Ok((endpoint, self.client(meter)));
        }
        let client = connect(config, &endpoint)?;
        Ok((endpoint, self.wrap(client, meter)))
    }

    /// The embeddings endpoint and client, when one is configured.
    ///
    /// # Errors
    /// [`LlmError::Config`] for an unusable base URL.
    pub fn embeddings(&self) -> Result<Option<(Endpoint, OpenAiEmbeddings)>, LlmError> {
        let config = &self.inner.config;
        resolve_embeddings(&config.llm)
            .map(|endpoint| {
                let client = OpenAiEmbeddings::new(
                    &endpoint,
                    &config.fetch.user_agent,
                    Duration::from_secs(config.llm.request_timeout_secs),
                )?;
                Ok((endpoint, client))
            })
            .transpose()
    }

    /// Settings for one operation.
    #[must_use]
    pub fn settings(&self) -> LlmSettings {
        LlmSettings::from_config(&self.inner.config.llm)
    }

    /// Reject a zero-data-retention request that would use `endpoint` unless its effective
    /// `(base_url, model)` pair is approved.
    ///
    /// # Errors
    /// [`LlmError::ZdrNotApproved`].
    pub fn require_zdr(&self, endpoint: &Endpoint) -> Result<(), LlmError> {
        self.inner.approvals.require([endpoint])
    }

    /// The ZDR approvals loaded at startup.
    #[must_use]
    pub fn approvals(&self) -> &ZdrApprovals {
        &self.inner.approvals
    }

    /// The process-wide concurrency limit.
    #[must_use]
    pub fn limiter(&self) -> &LlmLimiter {
        &self.inner.limiter
    }

    /// Tokens and calls used by this process.
    #[must_use]
    pub fn usage(&self) -> &UsageMeter {
        &self.inner.usage
    }

    fn wrap(&self, client: Arc<dyn LlmClient>, meter: &UsageMeter) -> Arc<dyn LlmClient> {
        // Retries wait outside the limiter, so a backoff never holds a concurrency slot.
        Arc::new(Retrying {
            inner: Limited::new(
                Metered::new(
                    Metered::new(client, meter.clone()),
                    self.inner.usage.clone(),
                ),
                self.inner.limiter.clone(),
            ),
        })
    }
}

fn connect(config: &Config, endpoint: &Endpoint) -> Result<Arc<dyn LlmClient>, LlmError> {
    Ok(Arc::new(OpenAiClient::new(
        endpoint,
        &config.fetch.user_agent,
        Duration::from_secs(config.llm.request_timeout_secs),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ChatMessage;
    use crate::testing::ScriptedLlm;

    fn request() -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::user("hi")],
            ..ChatRequest::default()
        }
    }

    fn unavailable() -> LlmError {
        LlmError::Unavailable("refused".into())
    }

    fn runtime(llm: &ScriptedLlm) -> LlmRuntime {
        LlmRuntime::with_client(
            &Config::default(),
            ZdrApprovals::default(),
            Arc::new(llm.clone()),
        )
    }

    #[test]
    fn a_disabled_configuration_has_no_runtime() {
        let approvals = ZdrApprovals::default;
        assert!(
            LlmRuntime::from_config(&Config::default(), approvals())
                .unwrap()
                .is_none()
        );
        let mut config = Config::default();
        config.llm.enabled = true;
        assert!(matches!(
            LlmRuntime::from_config(&config, approvals()),
            Err(LlmError::Disabled(_))
        ));
        config.llm.model = "m".into();
        assert!(
            LlmRuntime::from_config(&config, approvals())
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_are_retried_a_bounded_number_of_times() {
        let llm = ScriptedLlm::new()
            .fail(unavailable())
            .fail(LlmError::Http {
                status: 503,
                message: String::new(),
            })
            .reply("ok");
        let reply = runtime(&llm)
            .client(&UsageMeter::new())
            .chat(request())
            .await
            .unwrap();
        assert_eq!(reply.content, "ok");
        assert_eq!(llm.requests().len(), 3);

        let llm = ScriptedLlm::new()
            .fail(unavailable())
            .fail(unavailable())
            .fail(unavailable())
            .reply("too late");
        let error = runtime(&llm)
            .client(&UsageMeter::new())
            .chat(request())
            .await
            .unwrap_err();
        assert_eq!(error, unavailable());
        assert_eq!(llm.requests().len(), 3);
    }

    #[tokio::test]
    async fn timeouts_and_client_errors_are_not_retried() {
        for error in [
            LlmError::Timeout("30s".into()),
            LlmError::Http {
                status: 400,
                message: String::new(),
            },
        ] {
            let llm = ScriptedLlm::new().fail(error.clone()).reply("unused");
            let client = runtime(&llm).client(&UsageMeter::new());
            assert_eq!(client.chat(request()).await.unwrap_err(), error);
            assert_eq!(llm.requests().len(), 1);
        }
    }

    #[tokio::test]
    async fn usage_reaches_the_request_meter_and_the_process_total() {
        let llm = ScriptedLlm::new().reply("a").reply("b");
        let runtime = runtime(&llm);
        let (first, second) = (UsageMeter::new(), UsageMeter::new());
        runtime.client(&first).chat(request()).await.unwrap();
        runtime.client(&second).chat(request()).await.unwrap();
        assert_eq!(first.snapshot().calls, 1);
        assert_eq!(second.snapshot().calls, 1);
        assert_eq!(runtime.usage().snapshot().calls, 2);
    }

    #[test]
    fn agent_overrides_share_the_limit_but_not_the_approval() {
        let mut config = Config::default();
        config.llm.enabled = true;
        config.llm.model = "main".into();
        config.llm.zdr_safe = true;
        config.llm.agent_models.insert(
            "spark-2".into(),
            fc_core::config::ModelRef {
                model: "big".into(),
                ..fc_core::config::ModelRef::default()
            },
        );
        let load = ZdrApprovals::load(&config.llm, &crate::ApprovalLedger::default());
        let runtime = LlmRuntime::from_config(&config, load.approvals)
            .unwrap()
            .unwrap();
        assert!(runtime.require_zdr(&runtime.endpoint()).is_ok());
        let meter = UsageMeter::new();
        let (endpoint, client) = runtime.agent_client(Some("spark-2"), &meter).unwrap();
        assert_eq!(client.model(), "big");
        assert!(runtime.require_zdr(&endpoint).is_err());
        let (endpoint, client) = runtime.agent_client(None, &meter).unwrap();
        assert_eq!(client.model(), "main");
        assert!(runtime.require_zdr(&endpoint).is_ok());
    }
}
