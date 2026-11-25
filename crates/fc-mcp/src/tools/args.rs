//! Argument repair before validation: models send `"10"` for 10, `null` for "not set", a bare
//! string for a one-element list, typed objects for formats, and URLs without a scheme.

use serde_json::{Map, Value};

/// Repair `value` in place according to `schema`. `strip` drops undeclared properties of closed
/// objects (the pinned tools ignore them) instead of leaving them for validation to refuse.
pub(super) fn normalize(schema: &Value, value: &mut Value, strip: bool) {
    let kind = schema.get("type").and_then(Value::as_str);
    match kind {
        Some("object") => {
            if let Value::Object(map) = value {
                normalize_object(schema, map, strip);
            }
        }
        Some("array") => {
            if !value.is_array() && !value.is_null() {
                *value = Value::Array(vec![value.take()]);
            }
            if let (Value::Array(items), Some(item)) = (value, schema.get("items")) {
                for v in items {
                    normalize(item, v, strip);
                }
            }
        }
        Some("number" | "integer") => {
            if let Value::String(s) = value
                && let Ok(n) = s.trim().parse::<serde_json::Number>()
            {
                *value = Value::Number(n);
            }
        }
        Some("boolean") => {
            if let Value::String(s) = value {
                match s.trim() {
                    "true" => *value = Value::Bool(true),
                    "false" => *value = Value::Bool(false),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn normalize_object(schema: &Value, map: &mut Map<String, Value>, strip: bool) {
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return;
    };
    lift_typed(properties, map);
    if strip && schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        map.retain(|key, _| properties.contains_key(key));
    }
    map.retain(|key, v| !(v.is_null() && properties.contains_key(key)));
    for (key, v) in map.iter_mut() {
        if let Some(inner) = properties.get(key) {
            normalize(inner, v, strip);
        }
    }
}

/// `formats: [{type: "json", prompt}]` → `formats: ["json"], jsonOptions: {prompt}`, for callers
/// that use the REST shape.
fn lift_typed(properties: &Map<String, Value>, map: &mut Map<String, Value>) {
    for (list, kind, options) in [
        ("formats", "json", "jsonOptions"),
        ("formats", "query", "queryOptions"),
        ("formats", "screenshot", "screenshotOptions"),
        ("parsers", "pdf", "pdfOptions"),
    ] {
        let Some(known) = properties
            .get(options)
            .and_then(|o| o.get("properties"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let taken = map.get(options).is_some_and(|o| !o.is_null());
        let Some(Value::Array(items)) = map.get_mut(list) else {
            continue;
        };
        let mut lifted = None;
        for item in items.iter_mut() {
            let Value::Object(object) = item else {
                continue;
            };
            if object.get("type").and_then(Value::as_str) != Some(kind) {
                continue;
            }
            let rest: Map<String, Value> = object
                .iter()
                .filter(|(k, _)| *k != "type")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if rest.is_empty() {
                *item = Value::String(kind.into());
            } else if !taken && lifted.is_none() && rest.keys().all(|k| known.contains_key(k)) {
                *item = Value::String(kind.into());
                lifted = Some(rest);
            }
        }
        if let Some(rest) = lifted {
            map.insert(options.into(), Value::Object(rest));
        }
    }
    // Any other `{type: "markdown"}` is just its name.
    if let Some(Value::Array(items)) = map.get_mut("formats") {
        for item in items {
            if let Value::Object(object) = item
                && object.len() == 1
                && let Some(Value::String(name)) = object.get("type")
            {
                *item = Value::String(name.clone());
            }
        }
    }
}

/// Read a URL the way people write them: `example.com/a` means `https://example.com/a`.
pub(super) fn with_scheme(raw: &str) -> String {
    let url = raw.trim();
    let has_scheme = url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    if url.is_empty() || has_scheme || (url.starts_with('/') && !url.starts_with("//")) {
        return url.to_string();
    }
    format!("https://{}", url.trim_start_matches("//"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({"type": "object", "additionalProperties": false, "properties": {
            "limit": {"type": "integer"}, "on": {"type": "boolean"},
            "tags": {"type": "array", "items": {"type": "string"}},
            "formats": {"type": "array", "items": {"type": "string"}},
            "jsonOptions": {"type": "object", "properties": {"prompt": {}, "schema": {}}},
            "nested": {"type": "object", "additionalProperties": false,
                       "properties": {"n": {"type": "number"}}}
        }})
    }

    #[test]
    fn repairs_what_models_send() {
        let mut v = json!({"limit": "10", "on": "true", "tags": "article", "nested": {"n": "1.5", "x": 1},
            "formats": [{"type": "markdown"}, {"type": "json", "prompt": "p"}], "extra": 1, "jsonOptions": null});
        normalize(&schema(), &mut v, true);
        assert_eq!(
            v,
            json!({"limit": 10, "on": true, "tags": ["article"], "nested": {"n": 1.5},
                "formats": ["markdown", "json"], "jsonOptions": {"prompt": "p"}})
        );
    }

    #[test]
    fn strict_tools_keep_unknown_fields_for_validation() {
        let mut v = json!({"extra": 1});
        normalize(&schema(), &mut v, false);
        assert_eq!(v, json!({"extra": 1}));
    }

    #[test]
    fn explicit_options_win_over_typed_objects() {
        let mut v =
            json!({"formats": [{"type": "json", "prompt": "a"}], "jsonOptions": {"prompt": "b"}});
        normalize(&schema(), &mut v, true);
        assert_eq!(v["jsonOptions"], json!({"prompt": "b"}));
        assert_eq!(v["formats"][0], json!({"type": "json", "prompt": "a"}));
    }

    #[test]
    fn urls_get_a_scheme_only_when_they_lack_one() {
        for (raw, want) in [
            ("example.com/a", "https://example.com/a"),
            (" //example.com ", "https://example.com"),
            ("http://x.test", "http://x.test"),
            ("localhost:3000/a", "https://localhost:3000/a"),
            ("ftp://x", "ftp://x"),
            ("/etc/passwd", "/etc/passwd"),
            ("file:///etc/passwd", "file:///etc/passwd"),
            ("", ""),
        ] {
            assert_eq!(with_scheme(raw), want);
        }
    }
}
