//! Caller-supplied JSON Schemas: `$ref` policy, compilation, relaxation for per-chunk use, and
//! the navigation the merger needs.
//!
//! # `$ref` policy
//!
//! A schema may reference only:
//!
//! - **local** targets (`#`, `#/pointer`, `#anchor`), and
//! - documents on the **operator allowlist** ([`RefPolicy::allow`]), which are supplied
//!   in-memory at startup.
//!
//! No schema is ever fetched. This is enforced twice: [`check_refs`] rejects every other `$ref`
//! before compilation with a clear error, and the validator is built with a retriever that can
//! only serve allowlisted documents, so a reference the scan could not see (for example through
//! a custom `$schema`) still cannot reach the network or the file system.

use std::collections::BTreeMap;
use std::sync::Arc;

use jsonschema::{Retrieve, Uri, Validator};
use serde_json::{Map, Value};

use crate::error::LlmError;

/// Largest schema accepted, serialized.
const MAX_SCHEMA_BYTES: usize = 256 * 1024;
/// Deepest schema nesting accepted.
const MAX_SCHEMA_DEPTH: usize = 64;
/// Most `$ref` hops followed when navigating.
const MAX_REF_HOPS: usize = 16;

/// Keywords whose value is a single subschema.
const SCHEMA_KEYWORDS: &[&str] = &[
    "items",
    "additionalProperties",
    "additionalItems",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "propertyNames",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contentSchema",
];
/// Keywords whose value is a map of name → subschema.
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
/// Keywords whose value is an array of subschemas.
const SCHEMA_ARRAY_KEYWORDS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems", "items"];
/// Reference keywords.
const REF_KEYWORDS: &[&str] = &["$ref", "$dynamicRef", "$recursiveRef"];
/// Constraints that only make sense for a complete result, removed for per-chunk extraction.
const GLOBAL_KEYWORDS: &[&str] = &[
    "required",
    "minItems",
    "uniqueItems",
    "minProperties",
    "minContains",
    "dependentRequired",
];

/// Which `$ref` targets are permitted beyond local ones.
#[derive(Debug, Clone, Default)]
pub struct RefPolicy {
    allowlist: Arc<BTreeMap<String, Value>>,
}

impl RefPolicy {
    /// Only local references (`#...`). The default.
    #[must_use]
    pub fn local_only() -> Self {
        Self::default()
    }

    /// Also permit references to `uri`, resolved to `schema` from memory. `uri` is matched
    /// exactly, ignoring any fragment on the reference.
    #[must_use]
    pub fn allow(mut self, uri: impl Into<String>, schema: Value) -> Self {
        let mut allowlist = (*self.allowlist).clone();
        allowlist.insert(strip_fragment(&uri.into()).to_string(), schema);
        self.allowlist = Arc::new(allowlist);
        self
    }

    fn permits(&self, uri_without_fragment: &str) -> bool {
        self.allowlist.contains_key(uri_without_fragment)
    }
}

fn strip_fragment(uri: &str) -> &str {
    uri.split_once('#').map_or(uri, |(base, _)| base)
}

/// Serves allowlisted documents from memory and refuses everything else.
struct AllowlistRetriever {
    allowlist: Arc<BTreeMap<String, Value>>,
}

impl Retrieve for AllowlistRetriever {
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        self.allowlist
            .get(strip_fragment(uri.as_str()))
            .cloned()
            .ok_or_else(|| {
                format!("`{uri}` is not on the operator schema allowlist; remote schemas are never fetched")
                    .into()
            })
    }
}

/// Visit `node` and every subschema below it (keyword-aware: property *names* and instance
/// data under `enum`/`const`/`default`/`examples` are not mistaken for schemas).
fn walk(node: &Value, depth: usize, visit: &mut dyn FnMut(&Map<String, Value>, usize)) {
    let Value::Object(map) = node else { return };
    visit(map, depth);
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    for (key, value) in map {
        let key = key.as_str();
        if SCHEMA_MAP_KEYWORDS.contains(&key) {
            if let Value::Object(children) = value {
                for child in children.values() {
                    walk(child, depth + 1, visit);
                }
            }
        } else if let Value::Array(children) = value {
            if SCHEMA_ARRAY_KEYWORDS.contains(&key) {
                for child in children {
                    walk(child, depth + 1, visit);
                }
            }
        } else if SCHEMA_KEYWORDS.contains(&key) {
            walk(value, depth + 1, visit);
        }
    }
}

/// Mutable counterpart of [`walk`].
fn walk_mut(node: &mut Value, depth: usize, visit: &mut dyn FnMut(&mut Map<String, Value>)) {
    let Value::Object(map) = node else { return };
    visit(map);
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    for (key, value) in map.iter_mut() {
        let key = key.as_str();
        if SCHEMA_MAP_KEYWORDS.contains(&key) {
            if let Value::Object(children) = value {
                for child in children.values_mut() {
                    walk_mut(child, depth + 1, visit);
                }
            }
        } else if let Value::Array(children) = value {
            if SCHEMA_ARRAY_KEYWORDS.contains(&key) {
                for child in children {
                    walk_mut(child, depth + 1, visit);
                }
            }
        } else if SCHEMA_KEYWORDS.contains(&key) {
            walk_mut(value, depth + 1, visit);
        }
    }
}

/// Enforce the `$ref` policy and the size/depth limits on `schema`.
///
/// # Errors
/// [`LlmError::InvalidSchema`] naming the first forbidden reference or exceeded limit.
pub fn check_refs(schema: &Value, policy: &RefPolicy) -> Result<(), LlmError> {
    if !schema.is_object() && !schema.is_boolean() {
        return Err(LlmError::InvalidSchema(
            "a schema must be a JSON object".into(),
        ));
    }
    let size = serde_json::to_vec(schema).map_or(usize::MAX, |bytes| bytes.len());
    if size > MAX_SCHEMA_BYTES {
        return Err(LlmError::InvalidSchema(format!(
            "schema is {size} bytes; the limit is {MAX_SCHEMA_BYTES}"
        )));
    }
    let mut problem: Option<String> = None;
    walk(schema, 0, &mut |map, depth| {
        if problem.is_some() {
            return;
        }
        if depth > MAX_SCHEMA_DEPTH {
            problem = Some(format!("schema nesting exceeds {MAX_SCHEMA_DEPTH} levels"));
            return;
        }
        for keyword in REF_KEYWORDS {
            let Some(Value::String(target)) = map.get(*keyword) else {
                continue;
            };
            if target.starts_with('#') || policy.permits(strip_fragment(target)) {
                continue;
            }
            problem = Some(format!(
                "`{keyword}` to `{}` is not allowed: only local references (`#...`) and \
                 operator-allowlisted schemas may be used; remote schemas are never fetched",
                crate::error::excerpt(target)
            ));
        }
    });
    problem.map_or(Ok(()), |message| Err(LlmError::InvalidSchema(message)))
}

fn build_validator(schema: &Value, policy: &RefPolicy) -> Result<Validator, LlmError> {
    jsonschema::options()
        .with_retriever(AllowlistRetriever {
            allowlist: Arc::clone(&policy.allowlist),
        })
        .build(schema)
        .map_err(|error| LlmError::InvalidSchema(crate::error::excerpt(&error.to_string())))
}

/// Remove the constraints that only a complete, merged result can satisfy (`required`,
/// `minItems`, `uniqueItems`, ...), everywhere in the schema.
#[must_use]
pub fn relax(schema: &Value) -> Value {
    let mut relaxed = schema.clone();
    walk_mut(&mut relaxed, 0, &mut |map| {
        for keyword in GLOBAL_KEYWORDS {
            map.remove(*keyword);
        }
    });
    relaxed
}

/// Describe the violations of `value` against `validator`, without instance values.
fn violations(validator: &Validator, value: &Value) -> Vec<String> {
    const MAX_REPORTED: usize = 20;
    validator
        .iter_errors(value)
        .take(MAX_REPORTED)
        .map(|error| {
            let path = error.instance_path().to_string();
            let path = if path.is_empty() {
                "/".to_string()
            } else {
                path
            };
            format!("{path}: {}", error.masked())
        })
        .collect()
}

/// A caller schema, checked against the `$ref` policy and compiled twice: as given (for the
/// final, merged result) and relaxed (for each chunk's partial result).
#[derive(Debug)]
pub struct CompiledSchema {
    original: Value,
    relaxed: Value,
    validator: Validator,
    relaxed_validator: Validator,
}

impl CompiledSchema {
    /// Check and compile `schema`.
    ///
    /// # Errors
    /// [`LlmError::InvalidSchema`] for a forbidden `$ref`, an oversized schema, or a schema
    /// that does not compile.
    pub fn compile(schema: &Value, policy: &RefPolicy) -> Result<Self, LlmError> {
        check_refs(schema, policy)?;
        let relaxed = relax(schema);
        Ok(Self {
            validator: build_validator(schema, policy)?,
            relaxed_validator: build_validator(&relaxed, policy)?,
            original: schema.clone(),
            relaxed,
        })
    }

    /// The schema as the caller wrote it.
    #[must_use]
    pub fn original(&self) -> &Value {
        &self.original
    }

    /// The schema without whole-result constraints.
    #[must_use]
    pub fn relaxed(&self) -> &Value {
        &self.relaxed
    }

    /// Violations of the full schema (empty when `value` conforms).
    #[must_use]
    pub fn violations(&self, value: &Value) -> Vec<String> {
        violations(&self.validator, value)
    }

    /// Violations of the relaxed schema (empty when `value` conforms).
    #[must_use]
    pub fn relaxed_violations(&self, value: &Value) -> Vec<String> {
        violations(&self.relaxed_validator, value)
    }

    /// JSON pointers of the instances that violate the full schema (empty when `value`
    /// conforms). The pointer is the offending instance itself; for a missing required
    /// property it is the object that lacks it.
    #[must_use]
    pub fn violation_paths(&self, value: &Value) -> Vec<String> {
        self.validator
            .iter_errors(value)
            .map(|error| error.instance_path().to_string())
            .collect()
    }

    /// Navigation over the original schema.
    pub(crate) fn nav(&self) -> Nav<'_> {
        Nav {
            root: &self.original,
        }
    }
}

/// Read-only navigation of a schema, following local `$ref`s. Anything it cannot resolve
/// (anchors, allowlisted documents, `anyOf` branches) is reported as "unknown", and callers
/// fall back to structural behaviour.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Nav<'a> {
    root: &'a Value,
}

impl<'a> Nav<'a> {
    /// The root schema node.
    pub(crate) fn root(&self) -> &'a Value {
        self.resolve(self.root)
    }

    /// Follow local pointer `$ref`s from `node`.
    pub(crate) fn resolve(&self, mut node: &'a Value) -> &'a Value {
        for _ in 0..MAX_REF_HOPS {
            let Some(Value::String(target)) = node.get("$ref") else {
                break;
            };
            let resolved = if target == "#" {
                Some(self.root)
            } else {
                target
                    .strip_prefix('#')
                    .filter(|pointer| pointer.starts_with('/'))
                    .and_then(|pointer| self.root.pointer(pointer))
            };
            match resolved {
                Some(next) => node = next,
                None => break,
            }
        }
        node
    }

    /// The node itself plus the members of its `allOf`, each resolved.
    fn facets(&self, node: &'a Value) -> Vec<&'a Value> {
        let node = self.resolve(node);
        let mut out = vec![node];
        if let Some(Value::Array(all)) = node.get("allOf") {
            out.extend(all.iter().map(|member| self.resolve(member)));
        }
        out
    }

    /// The schema of property `name` of an object schema.
    pub(crate) fn property(&self, node: &'a Value, name: &str) -> Option<&'a Value> {
        let facets = self.facets(node);
        facets
            .iter()
            .find_map(|facet| facet.get("properties")?.get(name))
            .or_else(|| {
                facets
                    .iter()
                    .find_map(|facet| facet.get("additionalProperties"))
                    .filter(|schema| schema.is_object())
            })
            .map(|schema| self.resolve(schema))
    }

    /// The schema of the items of an array schema (homogeneous `items` only).
    pub(crate) fn items(&self, node: &'a Value) -> Option<&'a Value> {
        self.facets(node)
            .into_iter()
            .find_map(|facet| facet.get("items"))
            .filter(|schema| schema.is_object())
            .map(|schema| self.resolve(schema))
    }

    /// Names in `required` (including `allOf` members).
    pub(crate) fn required(&self, node: &'a Value) -> Vec<&'a str> {
        let mut names = Vec::new();
        for facet in self.facets(node) {
            if let Some(Value::Array(required)) = facet.get("required") {
                names.extend(required.iter().filter_map(Value::as_str));
            }
        }
        names
    }

    /// An unsigned-integer keyword such as `minItems`.
    pub(crate) fn uint(&self, node: &'a Value, keyword: &str) -> Option<usize> {
        self.facets(node)
            .into_iter()
            .find_map(|facet| facet.get(keyword)?.as_u64())
            .and_then(|n| usize::try_from(n).ok())
    }

    /// A boolean keyword such as `uniqueItems`.
    pub(crate) fn flag(&self, node: &'a Value, keyword: &str) -> bool {
        self.facets(node)
            .into_iter()
            .any(|facet| facet.get(keyword) == Some(&Value::Bool(true)))
    }

    /// The array identity key: `x-ferrocrawl-key` on the array schema or on its `items`
    /// schema, as one property name or a list of names.
    pub(crate) fn identity_key(&self, array_node: &'a Value) -> Vec<&'a str> {
        const KEY: &str = "x-ferrocrawl-key";
        let declared = self
            .facets(array_node)
            .into_iter()
            .find_map(|facet| facet.get(KEY))
            .or_else(|| {
                self.items(array_node).and_then(|items| {
                    self.facets(items)
                        .into_iter()
                        .find_map(|facet| facet.get(KEY))
                })
            });
        match declared {
            Some(Value::String(name)) => vec![name.as_str()],
            Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        }
    }

    /// Whether `null` is an acceptable value at `node`.
    pub(crate) fn allows_null(&self, node: &'a Value) -> bool {
        let node = self.resolve(node);
        if node.as_object().is_none_or(Map::is_empty) {
            return true;
        }
        let type_allows = match node.get("type") {
            Some(Value::String(t)) => t == "null",
            Some(Value::Array(types)) => types.iter().any(|t| t == "null"),
            _ => false,
        };
        let enum_allows = node
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.contains(&Value::Null));
        let union_allows = ["anyOf", "oneOf"].iter().any(|keyword| {
            node.get(*keyword)
                .and_then(Value::as_array)
                .is_some_and(|branches| branches.iter().any(|branch| self.allows_null(branch)))
        });
        type_allows
            || enum_allows
            || union_allows
            || node.get("nullable") == Some(&Value::Bool(true))
            || node.get("const") == Some(&Value::Null)
    }
}

/// Remove `null` members (and `null` array items) wherever the schema does not accept `null`.
/// Models commonly write `"field": null` for "not stated"; that means *absent*, not a value.
pub(crate) fn prune_nulls(value: &mut Value, node: Option<&Value>, nav: Nav<'_>) {
    match value {
        Value::Object(map) => {
            map.retain(|name, member| {
                let child = node.and_then(|n| nav.property(n, name));
                !(member.is_null() && child.is_some_and(|c| !nav.allows_null(c)))
            });
            for (name, member) in map.iter_mut() {
                prune_nulls(member, node.and_then(|n| nav.property(n, name)), nav);
            }
        }
        Value::Array(items) => {
            let child = node.and_then(|n| nav.items(n));
            items.retain(|item| !(item.is_null() && child.is_some_and(|c| !nav.allows_null(c))));
            for item in items {
                prune_nulls(item, child, nav);
            }
        }
        _ => {}
    }
}

/// Re-root a schema's local pointer references under `prefix` (a JSON pointer), so the schema
/// can be embedded at that location of a larger schema. A schema that declares its own `$id`
/// is an embedded resource whose pointers already resolve against itself, and is returned
/// unchanged.
pub(crate) fn rebase_local_refs(schema: &Value, prefix: &str) -> Value {
    let mut rebased = schema.clone();
    if rebased.get("$id").is_some() {
        return rebased;
    }
    walk_mut(&mut rebased, 0, &mut |map| {
        for keyword in REF_KEYWORDS {
            if let Some(Value::String(target)) = map.get_mut(*keyword) {
                if target == "#" {
                    *target = format!("#{prefix}");
                } else if let Some(pointer) = target.strip_prefix("#/") {
                    *target = format!("#{prefix}/{pointer}");
                }
            }
        }
    });
    rebased
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn local_refs_compile_and_validate() {
        let schema = json!({
            "type": "object",
            "properties": {"owner": {"$ref": "#/$defs/person"}},
            "required": ["owner"],
            "$defs": {"person": {"type": "object", "properties": {"name": {"type": "string"}},
                                  "required": ["name"]}}
        });
        let compiled = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap();
        assert!(
            compiled
                .violations(&json!({"owner": {"name": "Ada"}}))
                .is_empty()
        );
        assert!(!compiled.violations(&json!({"owner": {}})).is_empty());
        // Relaxed: nothing is required, but types still are.
        assert!(
            compiled
                .relaxed_violations(&json!({"owner": {}}))
                .is_empty()
        );
        assert!(compiled.relaxed_violations(&json!({})).is_empty());
        assert!(
            !compiled
                .relaxed_violations(&json!({"owner": {"name": 7}}))
                .is_empty()
        );
    }

    #[test]
    fn remote_refs_are_rejected_before_compilation() {
        for target in [
            "https://example.com/schema.json",
            "http://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "other.json#/defs/x",
            "//example.com/x",
        ] {
            let schema = json!({"type": "object", "properties": {"a": {"$ref": target}}});
            let err = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap_err();
            assert!(
                matches!(&err, LlmError::InvalidSchema(m) if m.contains("never fetched")),
                "{target}: {err:?}"
            );
        }
        let dynamic = json!({"$dynamicRef": "https://example.com/tree"});
        assert!(check_refs(&dynamic, &RefPolicy::local_only()).is_err());
    }

    #[test]
    fn allowlisted_refs_resolve_from_memory() {
        let policy = RefPolicy::local_only().allow(
            "https://schemas.example/address.json",
            json!({"type": "object", "properties": {"city": {"type": "string"}},
                   "required": ["city"]}),
        );
        let schema = json!({
            "type": "object",
            "properties": {"address": {"$ref": "https://schemas.example/address.json"}}
        });
        let compiled = CompiledSchema::compile(&schema, &policy).unwrap();
        assert!(
            compiled
                .violations(&json!({"address": {"city": "Paris"}}))
                .is_empty()
        );
        assert!(!compiled.violations(&json!({"address": {}})).is_empty());
        // A different document on the same host is still refused.
        let other = json!({"$ref": "https://schemas.example/other.json"});
        assert!(CompiledSchema::compile(&other, &policy).is_err());
    }

    #[test]
    fn the_retriever_refuses_what_the_scan_cannot_see() {
        // A custom meta-schema is a reference the `$ref` scan does not cover.
        let schema = json!({"$schema": "https://example.com/meta.json", "type": "object"});
        let err = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap_err();
        assert!(matches!(err, LlmError::InvalidSchema(_)));
    }

    #[test]
    fn property_names_and_instance_data_are_not_mistaken_for_refs() {
        let schema = json!({
            "type": "object",
            "properties": {
                "$ref": {"type": "string"},
                "required": {"type": "boolean"},
                "kind": {"enum": [{"$ref": "https://example.com/not-a-schema"}]}
            },
            "required": ["required"]
        });
        let compiled = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap();
        // `relax` drops the `required` keyword but keeps the property named `required`.
        assert!(compiled.relaxed().get("required").is_none());
        assert!(compiled.relaxed()["properties"].get("required").is_some());
    }

    #[test]
    fn limits_and_non_object_schemas() {
        assert!(check_refs(&json!("string"), &RefPolicy::local_only()).is_err());
        let mut deep = json!({"type": "string"});
        for _ in 0..(MAX_SCHEMA_DEPTH + 2) {
            deep = json!({"type": "array", "items": deep});
        }
        assert!(matches!(
            check_refs(&deep, &RefPolicy::local_only()),
            Err(LlmError::InvalidSchema(m)) if m.contains("nesting")
        ));
        let big = json!({"description": "x".repeat(MAX_SCHEMA_BYTES)});
        assert!(check_refs(&big, &RefPolicy::local_only()).is_err());
        let invalid = json!({"type": "nonsense"});
        assert!(CompiledSchema::compile(&invalid, &RefPolicy::local_only()).is_err());
    }

    #[test]
    fn violations_do_not_echo_instance_values() {
        let schema = json!({"type": "object", "properties": {"n": {"type": "integer"}}});
        let compiled = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap();
        let found = compiled.violations(&json!({"n": "secret page text"}));
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("/n: "), "{found:?}");
        assert!(!found[0].contains("secret page text"), "{found:?}");
    }

    #[test]
    fn navigation_follows_refs_and_all_of() {
        let schema = json!({
            "allOf": [{"required": ["id"]}, {"$ref": "#/$defs/base"}],
            "properties": {"tags": {"type": "array", "items": {"$ref": "#/$defs/tag"},
                                    "x-ferrocrawl-key": "slug", "minItems": 2, "uniqueItems": true}},
            "$defs": {
                "base": {"properties": {"id": {"type": ["string", "null"]}}, "required": ["kind"]},
                "tag": {"type": "object", "properties": {"slug": {"type": "string"}}}
            }
        });
        let compiled = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap();
        let nav = compiled.nav();
        let root = nav.root();
        assert_eq!(nav.required(root), vec!["id", "kind"]);
        assert!(nav.allows_null(nav.property(root, "id").unwrap()));
        let tags = nav.property(root, "tags").unwrap();
        assert_eq!(nav.identity_key(tags), vec!["slug"]);
        assert_eq!(nav.uint(tags, "minItems"), Some(2));
        assert!(nav.flag(tags, "uniqueItems"));
        let tag = nav.items(tags).unwrap();
        assert!(!nav.allows_null(nav.property(tag, "slug").unwrap()));
        assert!(nav.property(root, "unknown").is_none());
    }

    #[test]
    fn nulls_are_pruned_only_where_the_schema_forbids_them() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": ["string", "null"]},
                "list": {"type": "array", "items": {"type": "object",
                         "properties": {"x": {"type": "number"}}}}
            }
        });
        let compiled = CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap();
        let nav = compiled.nav();
        let mut value = json!({"a": null, "b": null, "free": null,
                               "list": [{"x": null, "y": null}, null]});
        prune_nulls(&mut value, Some(nav.root()), nav);
        assert_eq!(
            value,
            json!({"b": null, "free": null, "list": [{"y": null}]})
        );
    }

    #[test]
    fn local_refs_are_rebased_for_embedding() {
        let schema = json!({
            "properties": {"self": {"$ref": "#"}, "p": {"$ref": "#/$defs/p"}, "a": {"$ref": "#anchor"}},
            "$defs": {"p": {"type": "string"}}
        });
        let rebased = rebase_local_refs(&schema, "/properties/data");
        assert_eq!(rebased["properties"]["self"]["$ref"], "#/properties/data");
        assert_eq!(
            rebased["properties"]["p"]["$ref"],
            "#/properties/data/$defs/p"
        );
        assert_eq!(rebased["properties"]["a"]["$ref"], "#anchor");
        let with_id = json!({"$id": "urn:x", "properties": {"p": {"$ref": "#/$defs/p"}}});
        assert_eq!(rebase_local_refs(&with_id, "/properties/data"), with_id);
    }
}
