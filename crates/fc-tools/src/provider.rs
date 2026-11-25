//! Declared providers: which ones are configured, and running one call against one.

use std::time::Duration;

use fc_core::PrincipalId;
use fc_core::config::Config;
use fc_core::config_indexes::{CapabilitySpec, OptionSpec, ProviderSpec};
use fc_core::tools::ToolCall;
use fc_net::{PoliteClient, PoliteSettings, UpstreamError, UpstreamRequest};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{Done, Failure, Provider};

#[derive(Deserialize)]
struct Bundle {
    providers: Vec<ProviderSpec>,
}

/// The bundled providers, as declared.
pub(crate) fn bundled() -> Vec<ProviderSpec> {
    toml::from_str::<Bundle>(include_str!("providers.toml"))
        .inspect_err(|e| tracing::error!(error = %e, "the bundled providers"))
        .map(|b| b.providers)
        .unwrap_or_default()
}

/// The operator's providers, then the bundled ones they don't replace, with base URLs and keys
/// from configuration. Providers that are off are left out.
pub(crate) fn configured(config: &Config) -> Vec<ProviderSpec> {
    let (tools, indexes) = (&config.tools, &config.indexes);
    let urls = toml::Table::try_from(&tools.base_urls).unwrap_or_default();
    let mut out = tools.providers.clone();
    for mut spec in bundled() {
        if out.iter().any(|p| p.id == spec.id) {
            continue;
        }
        (spec.base_url, spec.key) = match spec.id.as_str() {
            "github" if indexes.github_token.is_empty() => {
                (indexes.base_urls.github.clone(), String::new())
            }
            "github" => (
                indexes.base_urls.github.clone(),
                format!("Bearer {}", indexes.github_token),
            ),
            "openalex" => (indexes.base_urls.openalex.clone(), String::new()),
            "fred" => (tools.base_urls.fred.clone(), tools.fred_key.clone()),
            id => {
                let url = urls.get(&id.replace('-', "_")).and_then(|u| u.as_str());
                (url.unwrap_or_default().to_string(), String::new())
            }
        };
        out.push(spec);
    }
    out.retain(|p| {
        !p.base_url.is_empty()
            && !(p.key_required && p.key.is_empty())
            && !tools.disabled_providers.contains(&p.id)
    });
    out
}

/// The provider's client, or `None` when it can't be built (validation refuses bad URLs first).
pub(crate) fn client(config: &Config, spec: &ProviderSpec) -> Option<PoliteClient> {
    let i = &config.indexes;
    let agent = if spec.id == "sec-edgar" && !config.tools.sec_user_agent.is_empty() {
        &config.tools.sec_user_agent
    } else if i.user_agent.is_empty() {
        &config.fetch.user_agent
    } else {
        &i.user_agent
    };
    let settings = PoliteSettings {
        timeout: Duration::from_secs(i.timeout_secs.max(1)),
        interval: Duration::from_millis(i.min_interval_ms),
        concurrency: 2,
        max_bytes: 8 * 1024 * 1024,
        cache_ttl: Duration::from_secs(i.cache_ttl_secs),
        cache_entries: i.cache_entries,
    };
    PoliteClient::new(&spec.base_url, agent, settings)
        .inspect_err(|e| tracing::error!(error = %e, provider = spec.id, "tool provider"))
        .ok()
}

/// The option's value as request text, or why it is not of the declared type.
fn text(option: &OptionSpec, value: &Value) -> Result<String, Failure> {
    let wrong = || {
        let kind = if option.kind.is_empty() {
            "string"
        } else {
            &option.kind
        };
        Failure::options(format!("Option `{}` must be of type {kind}.", option.name))
    };
    // Numbers and booleans may come as strings: agents often quote them.
    let raw = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(_) | Value::Bool(_) => value.to_string(),
        _ => return Err(wrong()),
    };
    let ok = match option.kind.as_str() {
        "integer" => raw.parse::<i64>().is_ok(),
        "number" => raw.parse::<f64>().is_ok_and(f64::is_finite),
        "boolean" => matches!(raw.as_str(), "true" | "false"),
        _ => !raw.is_empty() && value.is_string(),
    };
    if ok { Ok(raw) } else { Err(wrong()) }
}

/// Check `options` against the contract and return each set option with its request text.
pub(crate) fn validate<'a>(
    capability: &'a CapabilitySpec,
    options: &Map<String, Value>,
) -> Result<Vec<(&'a OptionSpec, String)>, Failure> {
    if let Some(unknown) = options
        .keys()
        .find(|k| !capability.options.iter().any(|o| &o.name == *k))
    {
        let known: Vec<&str> = capability.options.iter().map(|o| o.name.as_str()).collect();
        return Err(Failure::options(format!(
            "Unknown option `{unknown}`. This capability takes: {}.",
            known.join(", ")
        )));
    }
    let mut set = Vec::new();
    for option in &capability.options {
        match options.get(&option.name) {
            Some(Value::Null) | None if option.required => {
                return Err(Failure::options(format!(
                    "Option `{}` is required.",
                    option.name
                )));
            }
            Some(Value::Null) | None => {}
            Some(value) => set.push((option, text(option, value)?)),
        }
    }
    for group in &capability.requires_one_of {
        if !set.iter().any(|(o, _)| group.contains(&o.name)) {
            return Err(Failure::options(format!(
                "Set at least one of: {}.",
                group.join(", ")
            )));
        }
    }
    Ok(set)
}

fn upstream(e: &UpstreamError) -> Failure {
    let (code, status) = match e {
        UpstreamError::Timeout => ("timeout", None),
        UpstreamError::RateLimited => ("rate_limited", Some(429)),
        UpstreamError::Unauthorized => ("upstream_unauthorized", Some(401)),
        UpstreamError::NotFound => ("upstream_not_found", Some(404)),
        UpstreamError::Status(s) => ("upstream_error", Some(*s)),
        UpstreamError::Unreachable => ("upstream_unreachable", None),
        UpstreamError::TooLarge | UpstreamError::Invalid => ("upstream_invalid", None),
    };
    Failure {
        code,
        message: format!("The provider {e}."),
        status,
    }
}

pub(crate) async fn run(
    provider: &Provider,
    p: &PrincipalId,
    call: &ToolCall,
) -> Result<Done, Failure> {
    let spec = &provider.spec;
    let Some(capability) = spec.capabilities.iter().find(|c| c.id == call.capability) else {
        return Err(Failure::new(
            "unknown_capability",
            format!(
                "Provider `{}` has no capability `{}`.",
                spec.id, call.capability
            ),
        ));
    };
    let set = validate(capability, &call.options)?;
    let (path, fixed) = capability
        .path
        .split_once('?')
        .unwrap_or((&capability.path, ""));
    // Options named in the path fill it; each lands in one percent-encoded segment.
    let in_path = |o: &OptionSpec| path.contains(&format!("{{{}}}", o.name));
    let segments: Vec<String> = path
        .split('/')
        .map(|segment| {
            set.iter().fold(segment.to_string(), |s, (o, value)| {
                s.replace(&format!("{{{}}}", o.name), value)
            })
        })
        .collect();
    if segments.iter().any(|s| s.contains('{')) {
        return Err(Failure::options(
            "An option that is part of the path is missing.",
        ));
    }
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let mut url = provider
        .client
        .url(&segments)
        .map_err(|_| Failure::options("An option that is part of the path is empty or a dot."))?;
    {
        let mut query = url.query_pairs_mut();
        query.extend_pairs(url::form_urlencoded::parse(fixed.as_bytes()));
        for (option, value) in set.iter().filter(|(o, _)| !in_path(o)) {
            let name = if option.param.is_empty() {
                &option.name
            } else {
                &option.param
            };
            query.append_pair(name, value);
        }
        if !spec.key_param.is_empty() && !spec.key.is_empty() {
            query.append_pair(&spec.key_param, &spec.key);
        }
    }
    if url.query() == Some("") {
        url.set_query(None);
    }
    let mut request = UpstreamRequest::get(url).header("accept", "application/json");
    if !spec.key_header.is_empty() && !spec.key.is_empty() {
        request = request.header(spec.key_header.clone(), spec.key.clone());
    }
    let response = provider
        .client
        .send(p, request)
        .await
        .map_err(|e| upstream(&e))?;
    let body = response.json().map_err(|e| upstream(&e))?;
    // The records: a member of the response, or an element when the response is a list.
    let data = match (capability.key.as_str(), capability.key.parse::<usize>()) {
        ("", _) => Some(&body),
        (_, Ok(index)) if body.is_array() => body.get(index),
        (key, _) => body.get(key),
    };
    Ok(Done {
        data: data.cloned().unwrap_or(Value::Null),
        upstream_status: Some(response.status),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_providers_are_valid_and_complete() {
        let all = bundled();
        assert!(all.len() >= 10, "{}", all.len());
        for p in &all {
            assert_eq!(p.problems(), vec![], "{}", p.id);
            assert!(!p.capabilities.is_empty(), "{}", p.id);
            for c in &p.capabilities {
                assert!(
                    !c.description.is_empty() && !c.response.is_empty(),
                    "{}",
                    c.id
                );
                // The example call of every contract is a valid call.
                let example = crate::catalog::example(c);
                assert!(validate(c, &example).is_ok(), "{}/{}", p.id, c.id);
            }
        }
        // Every bundled provider has a base URL in the default configuration, and FRED alone
        // waits for a key.
        let on: Vec<String> = configured(&Config::default())
            .into_iter()
            .map(|p| p.id)
            .collect();
        let off: Vec<&str> = all
            .iter()
            .map(|p| p.id.as_str())
            .filter(|id| !on.iter().any(|o| o == id))
            .collect();
        assert_eq!(off, ["fred"]);
    }

    #[test]
    fn options_are_checked_against_the_contract() {
        let all = bundled();
        let forecast = &all
            .iter()
            .find(|p| p.id == "open-meteo")
            .unwrap()
            .capabilities[0];
        let check = |v: Value| validate(forecast, v.as_object().unwrap()).map(|s| s.len());
        let place = serde_json::json!({"latitude": 1.5, "longitude": "2"});
        let with = |extra: Value| {
            let mut o = place.clone();
            o.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            o
        };
        assert_eq!(check(with(serde_json::json!({"current": "t"}))), Ok(3));
        for (bad, says) in [
            (place.clone(), "at least one of: current, hourly, daily"),
            (
                serde_json::json!({"longitude": 2, "current": "t"}),
                "`latitude` is required",
            ),
            (
                with(serde_json::json!({"current": "t", "nope": 1})),
                "Unknown option `nope`",
            ),
            (
                with(serde_json::json!({"current": 5})),
                "`current` must be of type string",
            ),
            (
                with(serde_json::json!({"current": "t", "forecast_days": 1.5})),
                "must be of type integer",
            ),
            (
                with(serde_json::json!({"current": "t", "latitude": []})),
                "must be of type number",
            ),
        ] {
            let failure = check(bad).unwrap_err();
            assert_eq!(failure.code, "invalid_options");
            assert!(failure.message.contains(says), "{}", failure.message);
        }
    }
}
