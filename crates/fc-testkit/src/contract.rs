//! Validate responses against the pinned Firecrawl contract (`spec/raw/v*-openapi.json`, fetched
//! from the immutable revision in `spec/pins.toml` by `cargo xtask fetch-spec`).
//!
//! OpenAPI 3.0 schemas are converted to JSON Schema: `nullable` becomes a `null` alternative and
//! `oneOf` is relaxed to `anyOf` (upstream unions overlap, e.g. scrape vs. Alexandria scrape
//! responses). `format` keywords are not asserted.

use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// A loaded contract (one API version).
#[derive(Debug)]
pub struct Contract {
    spec: Value,
    components: Value,
}

fn spec_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/raw")
}

impl Contract {
    /// Load `v2-openapi.json` or `v1-openapi.json` from `spec/raw/`.
    ///
    /// # Panics
    /// If the pinned contract is missing or invalid: contract tests must never pass by skipping.
    #[must_use]
    pub fn load(version: &str) -> Self {
        let path = spec_dir().join(format!("{version}-openapi.json"));
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "pinned contract {} unreadable ({e}); run `cargo xtask fetch-spec`",
                path.display()
            )
        });
        let spec: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("pinned contract {} is not JSON: {e}", path.display()));
        let components = convert(spec.get("components").cloned().unwrap_or(Value::Null));
        Self { spec, components }
    }

    /// The shared v2 contract.
    pub fn v2() -> &'static Contract {
        static V2: OnceLock<Contract> = OnceLock::new();
        V2.get_or_init(|| Contract::load("v2"))
    }

    /// The shared v1 contract.
    pub fn v1() -> &'static Contract {
        static V1: OnceLock<Contract> = OnceLock::new();
        V1.get_or_init(|| Contract::load("v1"))
    }

    /// Raw (stripped) spec JSON.
    #[must_use]
    pub fn spec(&self) -> &Value {
        &self.spec
    }

    /// The response schema for `method path` with HTTP `status`, if the contract defines one.
    #[must_use]
    pub fn response_schema(&self, method: &str, path: &str, status: u16) -> Option<Value> {
        let op = self
            .spec
            .get("paths")?
            .get(path)?
            .get(method.to_lowercase())?;
        let responses = op.get("responses")?;
        let resp = responses
            .get(status.to_string())
            .or_else(|| responses.get("default"))?;
        let schema = resp
            .get("content")?
            .get("application/json")?
            .get("schema")?;
        Some(schema.clone())
    }

    /// Validate `body` against the response schema. Returns the list of violations.
    ///
    /// # Panics
    /// If the operation/status has no schema in the contract (a test bug, not a pass).
    #[must_use]
    pub fn violations(&self, method: &str, path: &str, status: u16, body: &Value) -> Vec<String> {
        let schema = self
            .response_schema(method, path, status)
            .unwrap_or_else(|| panic!("contract has no {status} schema for {method} {path}"));
        let root = json!({ "components": self.components, "anyOf": [convert(schema)] });
        let validator = jsonschema::validator_for(&root).unwrap_or_else(|e| {
            panic!("contract schema for {method} {path} does not compile: {e}")
        });
        validator
            .iter_errors(body)
            .map(|e| format!("{} at {}", e, e.instance_path()))
            .collect()
    }
}

/// Assert that `body` conforms to the v2 contract for `method path` and `status`.
///
/// `path` is the contract path without the version prefix, e.g. `/scrape` or `/crawl/{id}`.
///
/// # Panics
/// On any violation, listing all of them.
pub fn assert_conforms(method: &str, path: &str, status: u16, body: &Value) {
    let violations = Contract::v2().violations(method, path, status, body);
    assert!(
        violations.is_empty(),
        "{method} {path} ({status}) violates the pinned contract:\n  {}\nbody: {body}",
        violations.join("\n  ")
    );
}

/// Convert an OpenAPI 3.0 schema fragment into JSON Schema (2020-12 compatible).
#[must_use]
pub fn convert(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            let nullable = map
                .get("nullable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            for (key, val) in map {
                match key.as_str() {
                    "nullable" | "format" | "discriminator" | "xml" | "readOnly" | "writeOnly"
                    | "deprecated" => {}
                    "oneOf" => {
                        out.insert("anyOf".into(), convert(val));
                    }
                    _ => {
                        out.insert(key, convert(val));
                    }
                }
            }
            if nullable {
                match out.get("type").cloned() {
                    Some(Value::String(t)) => {
                        out.insert("type".into(), json!([t, "null"]));
                    }
                    _ => {
                        return json!({ "anyOf": [Value::Object(out), { "type": "null" }] });
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(convert).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_becomes_null_union() {
        let converted = convert(json!({"type": "string", "nullable": true}));
        assert_eq!(converted, json!({"type": ["string", "null"]}));
    }

    #[test]
    fn scrape_response_schema_exists_and_rejects_wrong_types() {
        let contract = Contract::v2();
        assert!(contract.response_schema("POST", "/scrape", 200).is_some());
        let bad = json!({"success": "yes", "data": {"markdown": 3}});
        assert!(!contract.violations("POST", "/scrape", 200, &bad).is_empty());
        let good = json!({"success": true, "data": {"markdown": "x", "metadata": {"sourceURL": "u", "statusCode": 200}}});
        assert!(
            contract
                .violations("POST", "/scrape", 200, &good)
                .is_empty()
        );
    }
}
