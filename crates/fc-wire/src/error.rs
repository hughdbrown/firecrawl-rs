//! Error response body: `{ "success": false, "error": ..., "code": ..., "details"? }`.

use fc_core::FcError;
use serde_json::{Map, Value, json};

/// Render an error as the documented Firecrawl error shape.
#[must_use]
pub fn error_body(err: &FcError) -> Value {
    let mut body = Map::new();
    body.insert("success".into(), Value::Bool(false));
    body.insert("error".into(), Value::String(err.message.clone()));
    body.insert("code".into(), Value::String(err.code.as_str().into()));
    if let Some(details) = &err.details {
        body.insert("details".into(), details.clone());
    }
    Value::Object(body)
}

/// Success envelope used by endpoints whose documented shape is `{success, data}`.
#[must_use]
pub fn success_data(data: Value) -> Value {
    json!({ "success": true, "data": data })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::ErrorCode;

    #[test]
    fn error_body_exact_shape() {
        let err = FcError::new(ErrorCode::LockdownCacheMiss, "No cached data");
        let text = serde_json::to_string(&error_body(&err)).unwrap();
        assert_eq!(
            text,
            r#"{"success":false,"error":"No cached data","code":"SCRAPE_LOCKDOWN_CACHE_MISS"}"#
        );
    }
}
