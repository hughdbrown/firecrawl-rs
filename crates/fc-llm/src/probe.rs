//! Endpoint probe for `ferrocrawl doctor`: which models does an endpoint serve? Sends no
//! content.

use std::time::Duration;

use fc_net::ServiceClient;
use serde_json::Value;

use crate::endpoints::Endpoint;
use crate::error::LlmError;
use crate::openai::{get_json, transport_client};

/// Names of the models `endpoint` serves (`GET {base_url}/models`).
///
/// # Errors
/// Transport, status and response-shape failures, as [`LlmError`].
pub async fn list_models(
    endpoint: &Endpoint,
    user_agent: &str,
    timeout: Duration,
) -> Result<Vec<String>, LlmError> {
    let service: ServiceClient = transport_client(endpoint, user_agent, timeout)?;
    let body = get_json(&service, "models", &endpoint.api_key).await?;
    let models = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::MalformedResponse("the model list has no `data` array".into()))?;
    Ok(models
        .iter()
        .filter_map(|model| model.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect())
}
