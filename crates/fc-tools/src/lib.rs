//! Alexandria-compatible tool registry and library filesystem.
//!
//! - A provider is a set of GET endpoints of one JSON API, declared as data
//!   ([`fc_core::config_indexes::ProviderSpec`]). The bundled ones (`providers.toml`) and the
//!   operator's (`[[tools.providers]]`) are the same thing; base URLs and keys come only from
//!   configuration.
//! - Every upstream is a [`fc_net::PoliteClient`]: paced, cached per principal, size- and
//!   time-bounded, and never redirected to another origin.
//! - The `firecrawl` provider is built in: `find-tools` browses the catalogue, `library` runs a
//!   read-only shell-like command over it ([`library`]), `create-skill` and `update-skill` save
//!   the caller's skills.

mod catalog;
mod firecrawl;
mod jq;
pub mod library;
mod provider;

use std::sync::Arc;

use fc_core::config::Config;
use fc_core::config_indexes::{CapabilitySpec, ProviderSpec};
use fc_core::tools::{SkillStore, ToolCall, ToolDetail};
use fc_core::{Clock, PrincipalId};
use fc_net::PoliteClient;
use serde_json::{Value, json};

/// The registry. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Tools {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    enabled: bool,
    providers: Vec<Provider>,
    skills: Arc<dyn SkillStore>,
    max_skills: usize,
    clock: Arc<dyn Clock>,
}

#[derive(Debug)]
struct Provider {
    spec: ProviderSpec,
    client: PoliteClient,
}

impl Tools {
    /// Build from configuration. A provider without a base URL, without the key it needs, or
    /// that the operator turned off is not part of the catalogue.
    #[must_use]
    pub fn new(config: &Config, skills: Arc<dyn SkillStore>, clock: Arc<dyn Clock>) -> Self {
        let providers = provider::configured(config)
            .into_iter()
            .filter_map(|spec| {
                let client = provider::client(config, &spec)?;
                Some(Provider { spec, client })
            })
            .collect();
        Self {
            inner: Arc::new(Inner {
                enabled: config.tools.enabled,
                providers,
                skills,
                max_skills: config.tools.max_skills,
                clock,
            }),
        }
    }

    /// Whether the operator left the registry on. Callers refuse every tool request with 403
    /// when it is off.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.inner.enabled
    }

    fn capabilities(&self) -> impl Iterator<Item = (&ProviderSpec, &CapabilitySpec)> {
        let all = self.inner.providers.iter();
        all.flat_map(|p| p.spec.capabilities.iter().map(move |c| (&p.spec, c)))
    }

    /// Run one call and return its `AlexandriaResult`. Never fails as a whole: what went wrong
    /// is the result's `error`.
    pub async fn call(&self, p: &PrincipalId, call: &ToolCall) -> Value {
        let outcome = if call.provider == "firecrawl" {
            firecrawl::call(self, p, call).await
        } else {
            match self
                .inner
                .providers
                .iter()
                .find(|x| x.spec.id == call.provider)
            {
                None => Err(Failure::new(
                    "unknown_provider",
                    format!("There is no provider `{}`.", call.provider),
                )),
                Some(provider) => provider::run(provider, p, call).await,
            }
        };
        match outcome {
            Ok(done) => success(call, &done),
            Err(failure) => failure.result(call),
        }
    }

    /// Skill cards for `query`: the bundled skills and the principal's own that share a word
    /// with it, best first.
    pub async fn skills(&self, p: &PrincipalId, query: &str, limit: usize) -> Vec<Value> {
        firecrawl::cards(self, p, query, limit).await
    }

    /// Wire `DiscoveredTool` objects: tools that match `query` by its words, and tools whose
    /// provider covers the website of one of `urls`; up to `limit` of each. A tool found both
    /// ways is listed once.
    #[must_use]
    pub fn discover(
        &self,
        query: Option<&str>,
        urls: &[String],
        limit: usize,
        detail: ToolDetail,
    ) -> Vec<Value> {
        catalog::discover(self, query, urls, limit)
            .iter()
            .map(|found| catalog::tool(found, detail))
            .collect()
    }
}

/// A successful call.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub data: Value,
    /// HTTP status of the upstream, for calls that had one.
    pub upstream_status: Option<u16>,
}

impl Done {
    /// A result computed here, without an upstream.
    #[must_use]
    pub fn local(data: Value) -> Self {
        Self {
            data,
            upstream_status: None,
        }
    }
}

/// A failed call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
    pub status: Option<u16>,
}

impl Failure {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: None,
        }
    }

    /// The caller's options are wrong.
    #[must_use]
    pub fn options(message: impl Into<String>) -> Self {
        Self::new("invalid_options", message)
    }

    /// The `AlexandriaResult` of this failure.
    #[must_use]
    pub fn result(&self, call: &ToolCall) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(status) = self.status {
            error["status"] = json!(status);
        }
        json!({
            "provider": call.provider, "capability": call.capability,
            "creditsCost": 0, "error": error,
        })
    }
}

/// The `AlexandriaResult` of a successful call. Nothing here costs credits.
#[must_use]
pub fn success(call: &ToolCall, done: &Done) -> Value {
    let mut out = json!({
        "provider": call.provider, "capability": call.capability,
        "creditsCost": 0, "data": done.data,
    });
    if let Some(records) = done.data.as_array() {
        out["records"] = json!(records.len());
    }
    if let Some(status) = done.upstream_status {
        out["upstreamStatus"] = json!(status);
    }
    out
}
