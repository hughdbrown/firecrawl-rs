//! JSON-RPC 2.0 as MCP uses it.

use serde_json::{Value, json};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
/// Too many calls at once (implementation-defined range).
pub const OVERLOADED: i64 = -32000;

/// A decoded message.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// A response to a request we never sent.
    Response,
    /// Not a usable message; carries the error to send back.
    Invalid(Value),
}

/// A success response.
#[must_use]
pub fn result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// An error response. `id` is `null` when the request's ID is unknown.
#[must_use]
pub fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// Parse the bytes of one message (or batch).
///
/// # Errors
/// The parse-error response to send.
pub fn parse(bytes: &[u8]) -> Result<Value, Value> {
    serde_json::from_slice(bytes)
        .map_err(|e| error(&Value::Null, PARSE_ERROR, format!("Parse error: {e}")))
}

/// Classify one message.
#[must_use]
pub fn classify(message: Value) -> Incoming {
    let Value::Object(mut map) = message else {
        return Incoming::Invalid(error(
            &Value::Null,
            INVALID_REQUEST,
            "Invalid Request: a message must be an object",
        ));
    };
    let id = map.remove("id");
    let usable_id = match &id {
        None => true,
        // MCP: request IDs are strings or integers, never null.
        Some(Value::String(_)) => true,
        Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
        Some(_) => false,
    };
    let reply_id = if usable_id {
        id.clone().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let invalid = |why: &str| {
        Incoming::Invalid(error(
            &reply_id,
            INVALID_REQUEST,
            format!("Invalid Request: {why}"),
        ))
    };
    if map.get("jsonrpc") != Some(&json!("2.0")) {
        return invalid("jsonrpc must be \"2.0\"");
    }
    if !map.contains_key("method") && (map.contains_key("result") || map.contains_key("error")) {
        return Incoming::Response;
    }
    if !usable_id {
        return invalid("id must be a string or an integer");
    }
    let Some(Value::String(method)) = map.remove("method") else {
        return invalid("method must be a string");
    };
    let params = map.remove("params").unwrap_or(Value::Null);
    if !matches!(params, Value::Null | Value::Object(_)) {
        return invalid("params must be an object");
    }
    match id {
        Some(id) => Incoming::Request { id, method, params },
        None => Incoming::Notification { method, params },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(incoming: &Incoming) -> i64 {
        match incoming {
            Incoming::Invalid(e) => e["error"]["code"].as_i64().unwrap(),
            _ => 0,
        }
    }

    #[test]
    fn messages_are_classified() {
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})),
            Incoming::Request {
                id: json!(1),
                method: "ping".into(),
                params: Value::Null
            }
        );
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "method": "n", "params": {"a": 1}})),
            Incoming::Notification {
                method: "n".into(),
                params: json!({"a": 1})
            }
        );
        assert_eq!(
            classify(json!({"jsonrpc": "2.0", "id": 1, "result": {}})),
            Incoming::Response
        );
    }

    #[test]
    fn unusable_messages_say_why_and_keep_a_usable_id() {
        for (bad, id) in [
            (json!(5), Value::Null),
            (json!({"id": 7, "method": "x"}), json!(7)),
            (
                json!({"jsonrpc": "2.0", "id": null, "method": "x"}),
                Value::Null,
            ),
            (
                json!({"jsonrpc": "2.0", "id": 1.5, "method": "x"}),
                Value::Null,
            ),
            (
                json!({"jsonrpc": "2.0", "id": "a", "method": 5}),
                json!("a"),
            ),
            (
                json!({"jsonrpc": "2.0", "id": "a", "method": "x", "params": [1]}),
                json!("a"),
            ),
        ] {
            let got = classify(bad.clone());
            assert_eq!(code(&got), INVALID_REQUEST, "{bad}");
            match got {
                Incoming::Invalid(e) => assert_eq!(e["id"], id, "{bad}"),
                other => unreachable!("{other:?}"),
            }
        }
        assert_eq!(parse(b"{").unwrap_err()["error"]["code"], PARSE_ERROR);
        assert_eq!(parse(b"\xff").unwrap_err()["id"], Value::Null);
    }
}
