//! OpenAI-compatible `/v1/chat/completions` and `/v1/embeddings` clients over
//! [`fc_net::ServiceClient`] (Ollama, llama.cpp, vLLM, LM Studio, OpenAI).
//!
//! The base URL, model and key come from configuration only ([`crate::Endpoint`]); nothing a
//! request or a page says can redirect these calls. No retries are made here: callers own retry
//! policy, and [`LlmError::retryable`] says when one is sensible.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use fc_net::ServiceClient;
use serde_json::{Value, json};

use crate::chunk::estimate_tokens;
use crate::client::{
    ChatRequest, ChatResponse, Embeddings, EmbeddingsClient, FinishReason, LlmClient,
    ResponseFormat, Usage,
};
use crate::endpoints::Endpoint;
use crate::error::{LlmError, excerpt};

/// Largest response body accepted from an endpoint.
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Statuses with which servers reject an unknown or unsupported request field without
/// necessarily naming it.
const FORMAT_REJECTION_STATUSES: &[u16] = &[400, 422, 501];

/// A client for `endpoint`, whether or not its model is set.
pub(crate) fn transport_client(
    endpoint: &Endpoint,
    user_agent: &str,
    timeout: Duration,
) -> Result<ServiceClient, LlmError> {
    ServiceClient::new(&endpoint.base_url, user_agent, timeout)
        .map_err(|error| LlmError::Config(format!("[{}] {}", endpoint.role.key(), error.message)))
}

fn service(
    endpoint: &Endpoint,
    user_agent: &str,
    timeout: Duration,
) -> Result<ServiceClient, LlmError> {
    if endpoint.model.trim().is_empty() {
        return Err(LlmError::Disabled(format!(
            "`[{}].model` is not set",
            endpoint.role.key()
        )));
    }
    transport_client(endpoint, user_agent, timeout)
}

fn transport_error(error: reqwest::Error) -> LlmError {
    let error = error.without_url();
    if error.is_timeout() {
        LlmError::Timeout(error.to_string())
    } else {
        LlmError::Unavailable(error.to_string())
    }
}

/// POST `body` to `path` and return the status and (size-capped) response body.
async fn post_json(
    service: &ServiceClient,
    path: &str,
    api_key: &str,
    body: &Value,
) -> Result<(u16, Vec<u8>), LlmError> {
    let url = service
        .endpoint(path)
        .map_err(|error| LlmError::Config(error.message))?;
    send(service.http().post(url).json(body), api_key).await
}

/// GET `path` and parse its JSON body.
pub(crate) async fn get_json(
    service: &ServiceClient,
    path: &str,
    api_key: &str,
) -> Result<Value, LlmError> {
    let url = service
        .endpoint(path)
        .map_err(|error| LlmError::Config(error.message))?;
    let (status, body) = send(service.http().get(url), api_key).await?;
    parse_body(status, &body)
}

async fn send(
    mut request: reqwest::RequestBuilder,
    api_key: &str,
) -> Result<(u16, Vec<u8>), LlmError> {
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let mut response = request.send().await.map_err(transport_error)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(LlmError::MalformedResponse(format!(
                "response body exceeds {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

/// The human-readable part of an error body: `error.message`, `error`, or the raw text.
fn upstream_message(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            let error = value.get("error")?;
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .map(str::to_string)
        });
    excerpt(&message.unwrap_or_else(|| text.into_owned()))
}

fn parse_body(status: u16, body: &[u8]) -> Result<Value, LlmError> {
    if !(200..300).contains(&status) {
        return Err(LlmError::Http {
            status,
            message: upstream_message(body),
        });
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| LlmError::MalformedResponse(format!("body is not JSON ({error})")))?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(LlmError::MalformedResponse(format!(
            "endpoint reported an error with a success status: {}",
            excerpt(&error.to_string())
        )));
    }
    Ok(value)
}

fn token_count(usage: Option<&Value>, field: &str) -> Option<u64> {
    usage?.get(field)?.as_u64()
}

/// Chat client for one configured endpoint.
#[derive(Clone)]
pub struct OpenAiClient {
    service: ServiceClient,
    model: String,
    api_key: String,
    json_schema_rejected: Arc<AtomicBool>,
}

impl std::fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiClient")
            .field("base", &self.service.base().as_str())
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiClient {
    /// Build a client for `endpoint`. `timeout` bounds each request end to end.
    ///
    /// # Errors
    /// [`LlmError::Disabled`] when the endpoint has no model; [`LlmError::Config`] for an
    /// unusable base URL.
    pub fn new(endpoint: &Endpoint, user_agent: &str, timeout: Duration) -> Result<Self, LlmError> {
        Ok(Self {
            service: service(endpoint, user_agent, timeout)?,
            model: endpoint.model.trim().to_string(),
            api_key: endpoint.api_key.clone(),
            json_schema_rejected: Arc::new(AtomicBool::new(false)),
        })
    }

    fn body(&self, request: &ChatRequest) -> Value {
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|message| json!({"role": message.role.as_str(), "content": message.content}))
            .collect();
        let mut body = json!({"model": self.model, "messages": messages, "stream": false});
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = request.max_output_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let ResponseFormat::JsonSchema { name, schema } = &request.response_format {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {"name": name, "schema": schema, "strict": false}
            });
        }
        body
    }

    /// Whether an error body is specifically about the response format.
    fn names_response_format(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        [
            "response_format",
            "json_schema",
            "json schema",
            "structured output",
            "grammar",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }
}

fn message_content(message: &Value) -> Option<String> {
    match message.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Null => Some(String::new()),
        // Content-part arrays: concatenate the text parts.
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
        ),
        _ => None,
    }
}

#[async_trait]
impl LlmClient for OpenAiClient {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let sent_format = matches!(request.response_format, ResponseFormat::JsonSchema { .. });
        let (status, bytes) = post_json(
            &self.service,
            "chat/completions",
            &self.api_key,
            &self.body(&request),
        )
        .await?;
        if sent_format && status >= 400 {
            let message = upstream_message(&bytes);
            let named = Self::names_response_format(&message);
            if named {
                // The endpoint told us why: stop offering the format for this client.
                self.json_schema_rejected.store(true, Ordering::Relaxed);
            }
            // An unexplained 400/422/501 may or may not be about the format (it could be a
            // context overflow). The caller retries once without the format either way; a
            // genuine error then surfaces as it is, and nothing is remembered.
            if named || FORMAT_REJECTION_STATUSES.contains(&status) {
                return Err(LlmError::ResponseFormatUnsupported { status, message });
            }
        }
        let value = parse_body(status, &bytes)?;
        let choice = value
            .get("choices")
            .and_then(|choices| choices.get(0))
            .ok_or_else(|| LlmError::MalformedResponse("no `choices[0]` in the reply".into()))?;
        let content = choice
            .get("message")
            .and_then(message_content)
            .ok_or_else(|| {
                LlmError::MalformedResponse("no `choices[0].message.content` in the reply".into())
            })?;
        let finish_reason = match choice.get("finish_reason").and_then(Value::as_str) {
            Some("length") => FinishReason::Length,
            Some("stop") | None => FinishReason::Stop,
            Some(_) => FinishReason::Other,
        };
        let reported = value.get("usage").filter(|usage| usage.is_object());
        let prompt = token_count(reported, "prompt_tokens");
        let completion = token_count(reported, "completion_tokens");
        let usage = Usage {
            prompt_tokens: prompt.unwrap_or_else(|| {
                request
                    .messages
                    .iter()
                    .map(|message| estimate_tokens(&message.content) as u64)
                    .sum()
            }),
            completion_tokens: completion.unwrap_or_else(|| estimate_tokens(&content) as u64),
            calls: 1,
            estimated: prompt.is_none() || completion.is_none(),
        };
        Ok(ChatResponse {
            content,
            finish_reason,
            usage,
        })
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn supports_json_schema(&self) -> bool {
        !self.json_schema_rejected.load(Ordering::Relaxed)
    }
}

/// Embeddings client for one configured endpoint.
#[derive(Clone)]
pub struct OpenAiEmbeddings {
    service: ServiceClient,
    model: String,
    api_key: String,
}

impl std::fmt::Debug for OpenAiEmbeddings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiEmbeddings")
            .field("base", &self.service.base().as_str())
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiEmbeddings {
    /// Build a client for `endpoint` (normally [`crate::resolve_embeddings`]'s result).
    ///
    /// # Errors
    /// [`LlmError::Disabled`] when the endpoint has no model; [`LlmError::Config`] for an
    /// unusable base URL.
    pub fn new(endpoint: &Endpoint, user_agent: &str, timeout: Duration) -> Result<Self, LlmError> {
        Ok(Self {
            service: service(endpoint, user_agent, timeout)?,
            model: endpoint.model.trim().to_string(),
            api_key: endpoint.api_key.clone(),
        })
    }
}

fn parse_vector(item: &Value) -> Option<Vec<f32>> {
    item.get("embedding")?
        .as_array()?
        .iter()
        .map(|n| n.as_f64().map(|f| f as f32))
        .collect()
}

#[async_trait]
impl EmbeddingsClient for OpenAiEmbeddings {
    async fn embed(&self, inputs: &[String]) -> Result<Embeddings, LlmError> {
        if inputs.is_empty() {
            return Ok(Embeddings::default());
        }
        let body = json!({"model": self.model, "input": inputs});
        let (status, bytes) = post_json(&self.service, "embeddings", &self.api_key, &body).await?;
        let value = parse_body(status, &bytes)?;
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| LlmError::MalformedResponse("no `data` array in the reply".into()))?;
        if data.len() != inputs.len() {
            return Err(LlmError::MalformedResponse(format!(
                "{} embeddings returned for {} inputs",
                data.len(),
                inputs.len()
            )));
        }
        // `index` says which input a vector belongs to; when absent, array order does.
        let mut slots: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
        for (position, item) in data.iter().enumerate() {
            let index = item
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(position);
            let vector = parse_vector(item)
                .filter(|vector| !vector.is_empty())
                .ok_or_else(|| {
                    LlmError::MalformedResponse(format!(
                        "`data[{position}].embedding` is not a vector"
                    ))
                })?;
            match slots.get_mut(index) {
                Some(slot @ None) => *slot = Some(vector),
                _ => {
                    return Err(LlmError::MalformedResponse(format!(
                        "`data[{position}].index` is out of range or repeated"
                    )));
                }
            }
        }
        let vectors: Vec<Vec<f32>> = slots.into_iter().flatten().collect();
        let dimension = vectors.first().map_or(0, Vec::len);
        if vectors.len() != inputs.len() || vectors.iter().any(|v| v.len() != dimension) {
            return Err(LlmError::MalformedResponse(
                "embeddings are missing or differ in dimension".into(),
            ));
        }
        let reported = value.get("usage").filter(|usage| usage.is_object());
        let prompt = token_count(reported, "prompt_tokens");
        Ok(Embeddings {
            vectors,
            usage: Usage {
                prompt_tokens: prompt.unwrap_or_else(|| {
                    inputs
                        .iter()
                        .map(|input| estimate_tokens(input) as u64)
                        .sum()
                }),
                completion_tokens: 0,
                calls: 1,
                estimated: prompt.is_none(),
            },
        })
    }

    fn model(&self) -> &str {
        &self.model
    }
}
