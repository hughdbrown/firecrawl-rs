//! Validate responses against the pinned Firecrawl contract (`spec/raw/v*-openapi.json`, fetched
//! from the immutable revision in `spec/pins.toml` by `cargo xtask fetch-spec`).
//!
//! OpenAPI 3.0 schemas are converted to JSON Schema: `nullable` becomes a `null` alternative and
//! `oneOf` is relaxed to `anyOf` (upstream unions overlap, e.g. scrape vs. Alexandria scrape
//! responses). `format` keywords are not asserted.
//!
//! Union (`anyOf`) failures are flattened to their branch violations, so every violation names
//! the offending instance path instead of hiding behind one aggregate message; a leaf that fails
//! in more than one branch is reported once.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use jsonschema::error::{ValidationError, ValidationErrorKind};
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

    /// Validate `body` against the response schema. Returns one violation per failed leaf, each
    /// naming the offending instance path (`anyOf` failures are flattened to their branches; a
    /// leaf that fails in several branches is listed once).
    ///
    /// # Panics
    /// If the operation/status has no schema in the contract (a test bug, not a pass).
    #[must_use]
    pub fn violations(&self, method: &str, path: &str, status: u16, body: &Value) -> Vec<String> {
        let schema = self
            .response_schema(method, path, status)
            .unwrap_or_else(|| panic!("contract has no {status} schema for {method} {path}"));
        let root = with_components(convert(schema), &self.components);
        let validator = jsonschema::validator_for(&root).unwrap_or_else(|e| {
            panic!("contract schema for {method} {path} does not compile: {e}")
        });
        let mut violations = Vec::new();
        for error in validator.iter_errors(body) {
            flatten_violation(&error, &mut violations);
        }
        // Union branches can fail on the same leaf (both branches of the scrape response union
        // require `success: boolean`), so keep only the first copy of each line, in order.
        let mut seen = HashSet::new();
        violations.retain(|violation| seen.insert(violation.clone()));
        violations
    }
}

/// Put `components` next to the converted response schema so `$ref`s resolve from the root.
///
/// Non-object schemas (JSON Schema allows `true`/`false`) are wrapped in `allOf` since only
/// objects can carry the `components` key.
fn with_components(schema: Value, components: &Value) -> Value {
    match schema {
        Value::Object(mut map) => {
            map.insert("components".into(), components.clone());
            Value::Object(map)
        }
        other => json!({ "allOf": [other], "components": components.clone() }),
    }
}

/// Append one entry to `violations` per failed leaf, each naming the offending instance path.
///
/// Union errors (`anyOf`/`oneOf`) are aggregates whose `Display` discards the branch failures, so
/// descend into the branches and report each nested leaf instead. An invalid body always yields at
/// least one violation: unions whose branches report no leaves fall back to the aggregate message.
/// Leaves repeated across branches are appended as-is; the caller deduplicates the lines.
fn flatten_violation(error: &ValidationError<'_>, violations: &mut Vec<String>) {
    let branches = match error.kind() {
        ValidationErrorKind::AnyOf { context }
        | ValidationErrorKind::OneOfNotValid { context }
        | ValidationErrorKind::OneOfMultipleValid { context } => context,
        _ => {
            violations.push(format!("{} at {}", error, error.instance_path()));
            return;
        }
    };
    let before = violations.len();
    for branch in branches {
        for nested in branch {
            flatten_violation(nested, violations);
        }
    }
    if violations.len() == before {
        violations.push(format!("{} at {}", error, error.instance_path()));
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

/// Assert that `body` conforms to a local extension contract, `spec/local/<name>.json` (a JSON
/// Schema for an endpoint that has no upstream operation, e.g. `livez`).
///
/// # Panics
/// If the contract file is missing or invalid, or on any violation. An unknown name is a test
/// failure, never a pass.
pub fn assert_conforms_local(name: &str, body: &Value) {
    let path = spec_dir().join("../local").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no local contract {} ({e})", path.display()));
    let schema: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()));
    let validator = jsonschema::validator_for(&schema)
        .unwrap_or_else(|e| panic!("local contract {name} does not compile: {e}"));
    let violations: Vec<String> = validator.iter_errors(body).map(|e| e.to_string()).collect();
    assert!(
        violations.is_empty(),
        "{name} violates its local contract:\n  {}\nbody: {body}",
        violations.join("\n  ")
    );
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

    #[test]
    fn v1_scrape_response_schema_exists() {
        assert!(
            Contract::v1()
                .response_schema("POST", "/scrape", 200)
                .is_some()
        );
    }

    #[test]
    fn violations_list_each_failed_leaf_with_its_instance_path() {
        let contract = Contract::v2();
        let bad = json!({
            "success": "yes",
            "data": {"markdown": 3, "metadata": {"statusCode": "oops"}}
        });
        let violations = contract.violations("POST", "/scrape", 200, &bad);
        assert!(
            violations.len() > 1,
            "union failure must list branch violations, got: {violations:?}"
        );
        let mut seen = std::collections::HashSet::new();
        assert!(
            violations
                .iter()
                .all(|violation| seen.insert(violation.as_str())),
            "each distinct violation must be listed once, got: {violations:?}"
        );
        for instance_path in ["/success", "/data/markdown", "/data/metadata/statusCode"] {
            assert!(
                violations
                    .iter()
                    .any(|violation| violation.ends_with(instance_path)),
                "missing violation at {instance_path}, got: {violations:?}"
            );
        }
    }
}
