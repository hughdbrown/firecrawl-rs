//! Alexandria requests on `POST /v2/scrape`: provider calls (`alexandria`) and `domainTools`.

use std::time::Duration;

use fc_core::tools::{ToolCall, ToolDetail};
use fc_core::{FcError, FcResult};
use serde_json::{Map, Value};

/// A scrape request that runs provider calls instead of scraping a URL.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRequest {
    /// One to ten calls, in request order.
    pub calls: Vec<ToolCall>,
    pub timeout: Option<Duration>,
}

fn name(call: &Map<String, Value>, key: &str) -> FcResult<String> {
    match call.get(key).and_then(Value::as_str) {
        Some(s) if !s.is_empty() && s.chars().count() <= 200 => Ok(s.to_string()),
        _ => Err(FcError::bad_request(format!(
            "alexandria: `{key}` must be a string of 1 to 200 characters"
        ))),
    }
}

fn call(value: &Value) -> FcResult<ToolCall> {
    let Some(map) = value.as_object() else {
        return Err(FcError::bad_request("alexandria: a call must be an object"));
    };
    // `version` is what the MCP tool sends to pin a contract; there is one version of each.
    if let Some(unknown) = map.keys().find(|k| {
        !matches!(
            k.as_str(),
            "provider" | "capability" | "options" | "version"
        )
    }) {
        return Err(FcError::bad_request(format!(
            "alexandria only recognizes `provider`, `capability`, and `options`, not `{unknown}`"
        )));
    }
    if !matches!(
        map.get("version").map(Value::as_str),
        None | Some(Some("1" | "latest"))
    ) {
        return Err(FcError::bad_request(
            "alexandria: every contract has the single version `1`",
        ));
    }
    let options = match map.get("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(options)) => options.clone(),
        Some(_) => {
            return Err(FcError::bad_request(
                "alexandria: `options` must be an object",
            ));
        }
    };
    Ok(ToolCall {
        provider: name(map, "provider")?,
        capability: name(map, "capability")?,
        options,
    })
}

/// Parse a `POST /v2/scrape` body that has `alexandria`.
///
/// # Errors
/// 400 for anything beside `alexandria`, `timeout`, `origin` and `integration`, for no or more
/// than ten calls, and for a malformed call.
pub fn parse_tool_request(body: &Value) -> FcResult<ToolRequest> {
    let map = body
        .as_object()
        .ok_or_else(|| FcError::bad_request("Bad Request: the body must be an object"))?;
    if let Some(other) = map.keys().find(|k| {
        !matches!(
            k.as_str(),
            "alexandria" | "timeout" | "origin" | "integration"
        )
    }) {
        return Err(FcError::bad_request(format!(
            "`alexandria` cannot be combined with `url`, `formats`, or other scrape options \
             (found `{other}`)"
        )));
    }
    let calls = match map.get("alexandria") {
        Some(Value::Array(calls)) if (1..=10).contains(&calls.len()) => {
            calls.iter().map(call).collect::<FcResult<Vec<_>>>()?
        }
        Some(Value::Array(_)) => {
            return Err(FcError::bad_request(
                "alexandria takes 1 to 10 calls in one request",
            ));
        }
        Some(one) => vec![call(one)?],
        None => return Err(FcError::bad_request("alexandria is required")),
    };
    let timeout = match map.get("timeout") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|ms| (1..=300_000).contains(ms)) {
            Some(ms) => Some(Duration::from_millis(ms)),
            None => {
                return Err(FcError::bad_request(
                    "timeout must be between 1 and 300000 milliseconds",
                ));
            }
        },
    };
    Ok(ToolRequest { calls, timeout })
}

/// Take `domainTools` and `toolDetail` out of a URL scrape body: the detail to return
/// `data.tools` at, when tools were asked for (`summary` unless said otherwise).
///
/// # Errors
/// 400 for values of the wrong type.
pub fn take_domain_tools(body: &mut Value) -> FcResult<Option<ToolDetail>> {
    let Some(map) = body.as_object_mut() else {
        return Ok(None);
    };
    let detail = match map.remove("toolDetail") {
        None | Some(Value::Null) => ToolDetail::Summary,
        Some(v) => v.as_str().and_then(ToolDetail::parse).ok_or_else(|| {
            FcError::bad_request("toolDetail must be `compact`, `summary` or `full`")
        })?,
    };
    match map.remove("domainTools") {
        None | Some(Value::Null | Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(detail)),
        Some(_) => Err(FcError::bad_request("domainTools must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_call_or_up_to_ten() {
        let one = json!({"provider": "npm", "capability": "package", "options": {"name": "x"}});
        let parsed = parse_tool_request(&json!({"alexandria": one, "timeout": 500})).unwrap();
        assert_eq!(parsed.timeout, Some(Duration::from_millis(500)));
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].options["name"], "x");
        let many = |n: usize| json!({"alexandria": vec![json!({"provider": "p", "capability": "c", "version": "1"}); n], "origin": "mcp", "integration": "x"});
        assert_eq!(parse_tool_request(&many(10)).unwrap().calls.len(), 10);
        for bad in [
            many(0),
            many(11),
            json!({}),
            json!({"alexandria": one, "url": "https://example.com"}),
            json!({"alexandria": one, "formats": ["markdown"]}),
            json!({"alexandria": one, "zeroDataRetention": true}),
            json!({"alexandria": one, "timeout": 0}),
            json!({"alexandria": one, "timeout": 300_001}),
            json!({"alexandria": one, "timeout": u64::MAX}),
            json!({"alexandria": "npm/package"}),
            json!({"alexandria": {"provider": "npm"}}),
            json!({"alexandria": {"provider": "", "capability": "c"}}),
            json!({"alexandria": {"provider": "p".repeat(201), "capability": "c"}}),
            json!({"alexandria": {"provider": "p", "capability": "c", "options": []}}),
            json!({"alexandria": {"provider": "p", "capability": "c", "extra": 1}}),
            json!({"alexandria": {"provider": "p", "capability": "c", "version": "2"}}),
        ] {
            let err = parse_tool_request(&bad).unwrap_err();
            assert_eq!(err.code, fc_core::ErrorCode::BadRequest, "{bad}");
        }
    }

    #[test]
    fn domain_tools_leave_the_scrape_body() {
        let mut body = json!({"url": "https://a.example", "domainTools": true});
        assert_eq!(
            take_domain_tools(&mut body).unwrap(),
            Some(ToolDetail::Summary)
        );
        assert_eq!(body, json!({"url": "https://a.example"}));
        let mut body = json!({"url": "u", "domainTools": true, "toolDetail": "full"});
        assert_eq!(
            take_domain_tools(&mut body).unwrap(),
            Some(ToolDetail::Full)
        );
        let mut body = json!({"url": "u", "domainTools": false, "toolDetail": "full"});
        assert_eq!(take_domain_tools(&mut body).unwrap(), None);
        assert_eq!(body, json!({"url": "u"}));
        for bad in [
            json!({"domainTools": "yes"}),
            json!({"domainTools": true, "toolDetail": 1}),
        ] {
            assert!(take_domain_tools(&mut bad.clone()).is_err(), "{bad}");
        }
    }
}
