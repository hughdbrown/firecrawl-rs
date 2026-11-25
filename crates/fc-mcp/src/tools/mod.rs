//! The tool catalog: names and schemas from the pinned `firecrawl-mcp`, with ferrocrawl's own
//! descriptions, and the routing of calls to their translations.

mod args;
mod catalog;
mod exec;
mod format;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

pub use catalog::{Probe, ToolSpec, pinned_tools};
pub(crate) use exec::read_document;

use crate::api::{ApiBackend, ApiFailure, ApiRequest};

/// A tool result, before it becomes a `CallToolResult`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolOutput {
    pub text: String,
    pub structured: Option<Value>,
    pub is_error: bool,
    /// Inline images: MIME type and base64 data.
    pub images: Vec<(String, String)>,
}

impl ToolOutput {
    /// Pretty-printed JSON, with the same value as structured content.
    pub(crate) fn json(value: Value) -> Self {
        Self {
            text: serde_json::to_string_pretty(&value).unwrap_or_default(),
            structured: value.is_object().then_some(value),
            ..Self::default()
        }
    }

    /// One-line JSON, with the same value as structured content.
    pub(crate) fn compact(value: Value) -> Self {
        Self {
            text: value.to_string(),
            structured: value.is_object().then_some(value),
            ..Self::default()
        }
    }

    /// Readable text for a structured value.
    pub(crate) fn text(text: impl Into<String>, structured: Value) -> Self {
        Self {
            text: text.into(),
            structured: Some(structured),
            ..Self::default()
        }
    }

    fn error(text: impl Into<String>, structured: Option<Value>) -> Self {
        Self {
            text: text.into(),
            structured,
            is_error: true,
            ..Self::default()
        }
    }
}

/// Why a tool call failed.
#[derive(Debug)]
pub(crate) enum ToolError {
    /// The arguments can't be used, or the API said something the caller can act on.
    Refused {
        message: String,
        extras: Box<Value>,
    },
    Api(ApiFailure),
    /// The client cancelled the call.
    Cancelled,
}

impl ToolError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Refused {
            message: message.into(),
            extras: Box::new(json!({ "code": "invalid_input" })),
        }
    }
}

impl From<ApiFailure> for ToolError {
    fn from(e: ApiFailure) -> Self {
        Self::Api(e)
    }
}

/// Reports progress of one call.
pub trait Progress: Send + Sync {
    /// `done` of `total` (0 = unknown) with a short status.
    fn report(&self, done: f64, total: f64, message: &str);
}

/// Everything a translation needs.
pub(crate) struct Call<'a> {
    pub tool: &'static str,
    pub args: Map<String, Value>,
    pub backend: &'a dyn ApiBackend,
    pub bearer: Option<&'a str>,
    pub cancel: &'a CancellationToken,
    pub progress: &'a dyn Progress,
    /// Whether the caller is the local user, who may name files on this machine.
    pub local_files: bool,
    pub poll: Duration,
}

impl Call<'_> {
    /// Send a request, stopping when the call is cancelled.
    pub(crate) async fn json(&self, request: ApiRequest) -> Result<Value, ToolError> {
        let request = request.as_caller(self.bearer);
        tokio::select! {
            () = self.cancel.cancelled() => Err(ToolError::Cancelled),
            result = self.backend.json(request) => Ok(result?),
        }
    }

    pub(crate) fn arg(&self, key: &str) -> Option<&Value> {
        self.args.get(key)
    }

    pub(crate) fn str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }
}

/// Catalog options.
#[derive(Debug, Clone)]
pub struct ToolSettings {
    /// Put before every tool name, so the tools can coexist with another Firecrawl server.
    pub prefix: String,
    /// Leave out tools whose endpoint answers "not implemented".
    pub hide_unavailable: bool,
    /// Whether callers may name files on this machine.
    pub local_files: bool,
    /// Pause between status polls of a crawl.
    pub poll: Duration,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            hide_unavailable: true,
            local_files: true,
            poll: Duration::from_secs(2),
        }
    }
}

/// Availability by probe, once known.
type Available = Arc<tokio::sync::OnceCell<HashMap<&'static str, bool>>>;

/// The tools over one backend.
#[derive(Debug, Clone)]
pub struct Tools {
    backend: Arc<dyn ApiBackend>,
    settings: ToolSettings,
    available: Available,
}

/// Outcome of [`Tools::call`].
#[derive(Debug)]
pub enum CallOutcome {
    Done(ToolOutput),
    Unknown,
    Cancelled,
}

impl Tools {
    /// Serve the catalog over `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn ApiBackend>, settings: ToolSettings) -> Self {
        Self {
            backend,
            settings,
            available: Arc::default(),
        }
    }

    /// The `tools/list` entries.
    pub async fn list(&self, bearer: Option<&str>) -> Vec<Value> {
        let available = self.availability(bearer).await;
        pinned_tools()
            .iter()
            .filter(|spec| self.settings.local_files || spec.name != "firecrawl_parse")
            .filter(|spec| {
                available
                    .as_ref()
                    .is_none_or(|a| a.get(spec.name).copied().unwrap_or(true))
            })
            .map(|spec| spec.listing(&self.settings.prefix))
            .collect()
    }

    /// Which tools work, or `None` when that isn't to be asked or can't be known.
    async fn availability(&self, bearer: Option<&str>) -> Option<HashMap<&'static str, bool>> {
        if !self.settings.hide_unavailable || !self.backend.probes() {
            return None;
        }
        // Not cached on failure: the server may only be starting up.
        self.available
            .get_or_try_init(|| async {
                let probes = pinned_tools()
                    .iter()
                    .map(|spec| catalog::probe(spec, self.backend.as_ref(), bearer));
                futures::future::try_join_all(probes)
                    .await
                    .map(|found| found.into_iter().collect())
            })
            .await
            .map_err(|e: ApiFailure| tracing::warn!("probing endpoints failed: {e}"))
            .ok()
            .cloned()
    }

    /// Run the tool `name` (with its prefix).
    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        bearer: Option<&str>,
        cancel: &CancellationToken,
        progress: &dyn Progress,
    ) -> CallOutcome {
        let Some(bare) = name.strip_prefix(self.settings.prefix.as_str()) else {
            return CallOutcome::Unknown;
        };
        if let Some(notice) = catalog::deprecated(bare) {
            return CallOutcome::Done(notice);
        }
        let Some(spec) = catalog::find(bare) else {
            return CallOutcome::Unknown;
        };
        let result = match spec.accept(arguments) {
            Ok(args) => {
                let call = Call {
                    tool: spec.name,
                    args,
                    backend: self.backend.as_ref(),
                    bearer,
                    cancel,
                    progress,
                    local_files: self.settings.local_files,
                    poll: self.settings.poll,
                };
                exec::run(&call).await
            }
            Err(e) => Err(e),
        };
        CallOutcome::Done(match result {
            Ok(output) => spec.conform(output),
            Err(ToolError::Cancelled) => return CallOutcome::Cancelled,
            Err(ToolError::Refused { message, extras }) => {
                ToolOutput::error(message, Some(*extras))
            }
            Err(ToolError::Api(failure)) => api_error(name, &failure),
        })
    }
}

fn api_error(tool: &str, failure: &ApiFailure) -> ToolOutput {
    let text = if failure.is_not_implemented() {
        format!(
            "Tool '{tool}' can't run: {}. This ferrocrawl build does not serve it; do not retry.",
            failure.describe()
        )
    } else {
        format!("Tool '{tool}' failed: {}", failure.describe())
    };
    let mut error = Map::new();
    if let Some(code) = &failure.code {
        error.insert("code".into(), json!(code));
    }
    if let Some(status) = failure.status {
        error.insert("status".into(), json!(status));
    }
    error.insert("message".into(), json!(failure.message));
    error.insert("retryable".into(), json!(failure.retryable()));
    ToolOutput::error(text, Some(json!({ "success": false, "error": error })))
}
