//! Schema-aware merging of per-chunk and per-URL extraction results.
//!
//! Each model call yields a [`Fragment`]: a partial value, where it came from (URL + chunk) and
//! how confident the model was. [`merge_fragments`] folds the fragments, in source order, into
//! one value. The policies (see `MERGE_DESIGN.md` for the rationale):
//!
//! - **Objects** merge member by member.
//! - **Conflicting scalars**: the highest-confidence candidate wins; ties go to the earliest
//!   source. Every disagreement is recorded as a [`Conflict`].
//! - **Arrays** are unions keyed by item identity: the schema's `x-ferrocrawl-key` when
//!   declared (items with the same key are merged into one record), otherwise a normalized
//!   content hash (equal items from different fragments collapse; repeats inside one fragment
//!   are kept).
//! - **Global constraints** (`uniqueItems`, `maxItems`, `minItems`) are applied to the merged
//!   array, never per chunk.
//! - **Missing required properties** leave the result partial with a warning. Nothing is
//!   invented.
//! - **Provenance** (URL + chunk) is recorded for every array item and every scalar.
//! - **Final validation** runs on the merged value against the caller's full schema.
//!
//! Merging is pure and deterministic: no model call, no I/O.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::schema::{CompiledSchema, Nav};

/// Where a fragment came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceRef {
    /// The page URL, when the caller supplied one.
    pub url: Option<String>,
    /// The chunk of that page, from 0.
    pub chunk: usize,
}

/// One partial extraction result.
#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    /// The extracted (partial) value.
    pub value: Value,
    /// Its origin.
    pub source: SourceRef,
    /// The model's confidence in it, `0.0..=1.0`.
    pub confidence: f64,
}

/// One candidate value in a conflict.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The value.
    pub value: Value,
    /// Where it came from.
    pub source: SourceRef,
    /// The confidence it carried.
    pub confidence: f64,
}

/// Sources disagreed about a scalar.
#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    /// JSON pointer of the value in the merged result.
    pub path: String,
    /// The value that was kept.
    pub chosen: Candidate,
    /// The best candidate for each other distinct value.
    pub rejected: Vec<Candidate>,
}

/// Which sources support one record or scalar of the merged result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    /// JSON pointer of the record (array item) or scalar in the merged result.
    pub path: String,
    /// Every source that contributed to it, in source order.
    pub sources: Vec<SourceRef>,
}

/// The merged result and everything learned while producing it.
#[derive(Debug, Clone, PartialEq)]
pub struct Merged {
    /// The merged value.
    pub value: Value,
    /// Whether `value` validates against the full schema (always true without a schema).
    pub valid: bool,
    /// Whether something the schema asks for is missing (a required property, `minItems`) or
    /// the value is otherwise not valid.
    pub partial: bool,
    /// Final-validation failures, without instance values.
    pub violations: Vec<String>,
    /// Caller-facing warnings.
    pub warnings: Vec<String>,
    /// Scalar disagreements between sources.
    pub conflicts: Vec<Conflict>,
    /// Per-record and per-scalar provenance.
    pub provenance: Vec<Provenance>,
}

impl Merged {
    /// The `sources` object for `showSources`: one entry per record/scalar path listing the
    /// URLs that support it, plus `x-ferrocrawl-conflicts` when sources disagreed.
    #[must_use]
    pub fn sources_json(&self) -> Value {
        let mut out = Map::new();
        for entry in &self.provenance {
            let mut urls: Vec<Value> = Vec::new();
            for url in entry
                .sources
                .iter()
                .filter_map(|source| source.url.as_deref())
            {
                if !urls.iter().any(|seen| seen == url) {
                    urls.push(Value::from(url));
                }
            }
            out.insert(display_path(&entry.path), Value::Array(urls));
        }
        if !self.conflicts.is_empty() {
            let candidate = |c: &Candidate| {
                json!({
                    "value": c.value,
                    "url": c.source.url,
                    "chunk": c.source.chunk,
                    "confidence": c.confidence,
                })
            };
            let conflicts: Vec<Value> = self
                .conflicts
                .iter()
                .map(|conflict| {
                    json!({
                        "path": display_path(&conflict.path),
                        "chosen": candidate(&conflict.chosen),
                        "rejected": conflict.rejected.iter().map(candidate).collect::<Vec<_>>(),
                    })
                })
                .collect();
            out.insert("x-ferrocrawl-conflicts".into(), Value::Array(conflicts));
        }
        Value::Object(out)
    }
}

fn display_path(pointer: &str) -> String {
    if pointer.is_empty() {
        "/".into()
    } else {
        pointer.into()
    }
}

fn child_path(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// JSON equality with numbers compared by value (`1` equals `1.0`).
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y || x.to_string() == y.to_string(),
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| json_eq(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, x)| y.get(key).is_some_and(|y| json_eq(x, y)))
        }
        _ => a == b,
    }
}

fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Canonical text of a value for identity purposes: object keys sorted, empty members dropped,
/// strings case-folded with whitespace collapsed, integral floats written as integers.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e15 => {
                let _ = write!(out, "{f:.0}");
            }
            _ => {
                let _ = write!(out, "{n}");
            }
        },
        Value::String(text) => {
            let _ = write!(out, "{:?}", normalize_text(text));
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                canonical(item, out);
                out.push(',');
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().filter(|key| !is_empty(&map[*key])).collect();
            keys.sort();
            out.push('{');
            for key in keys {
                let _ = write!(out, "{key:?}:");
                canonical(&map[key], out);
                out.push(',');
            }
            out.push('}');
        }
    }
}

/// Identity of an array item: `(id, keyed)`. Keyed when every declared key property is present
/// and non-empty; otherwise the normalized content hash.
fn identity(item: &Value, key: &[&str]) -> (String, bool) {
    if !key.is_empty() {
        let mut id = String::from("k:");
        let complete = key.iter().all(|name| match item.get(*name) {
            Some(part) if !is_empty(part) => {
                canonical(part, &mut id);
                id.push('\u{1f}');
                true
            }
            _ => false,
        });
        if complete {
            return (id, true);
        }
    }
    let mut text = String::new();
    canonical(item, &mut text);
    let digest = Sha256::digest(text.as_bytes());
    let mut id = String::from("h:");
    for byte in digest.iter().take(16) {
        let _ = write!(id, "{byte:02x}");
    }
    (id, false)
}

type Cand<'a> = (usize, &'a Value);

struct Entry<'a> {
    id: String,
    keyed: bool,
    cands: Vec<Cand<'a>>,
}

struct Merger<'a> {
    nav: Option<Nav<'a>>,
    fragments: &'a [Fragment],
    conflicts: Vec<Conflict>,
    provenance: Vec<Provenance>,
    warnings: Vec<String>,
    partial: bool,
}

impl<'a> Merger<'a> {
    fn confidence(&self, fragment: usize) -> f64 {
        let c = self.fragments[fragment].confidence;
        if c.is_nan() { 0.0 } else { c.clamp(0.0, 1.0) }
    }

    fn candidate(&self, cand: Cand<'a>) -> Candidate {
        Candidate {
            value: cand.1.clone(),
            source: self.fragments[cand.0].source.clone(),
            confidence: self.confidence(cand.0),
        }
    }

    /// The candidate with the highest confidence; ties go to the earliest source.
    fn best(&self, cands: &[Cand<'a>]) -> Option<Cand<'a>> {
        let mut best: Option<Cand<'a>> = None;
        for cand in cands {
            let better = best.is_none_or(|current| {
                let (new, old) = (self.confidence(cand.0), self.confidence(current.0));
                new > old || (new == old && cand.0 < current.0)
            });
            if better {
                best = Some(*cand);
            }
        }
        best
    }

    fn record(&mut self, path: &str, cands: &[Cand<'a>]) {
        let mut sources: Vec<SourceRef> = Vec::new();
        let mut seen = BTreeSet::new();
        for (fragment, _) in cands {
            if seen.insert(*fragment) {
                sources.push(self.fragments[*fragment].source.clone());
            }
        }
        self.provenance.push(Provenance {
            path: path.to_string(),
            sources,
        });
    }

    fn merge(&mut self, node: Option<&'a Value>, cands: &[Cand<'a>], path: &str) -> Option<Value> {
        // `null` means "not stated": it never competes with a real value.
        let live: Vec<Cand<'a>> = cands
            .iter()
            .filter(|cand| !cand.1.is_null())
            .copied()
            .collect();
        if live.is_empty() {
            return cands.first().map(|_| Value::Null);
        }
        if live.iter().all(|cand| cand.1.is_object()) {
            Some(self.merge_object(node, &live, path))
        } else if live.iter().all(|cand| cand.1.is_array()) {
            Some(self.merge_array(node, &live, path))
        } else {
            self.resolve_scalar(&live, path)
        }
    }

    fn merge_object(&mut self, node: Option<&'a Value>, live: &[Cand<'a>], path: &str) -> Value {
        let mut keys: Vec<&'a str> = Vec::new();
        for (_, value) in live {
            for key in value.as_object().into_iter().flat_map(Map::keys) {
                if !keys.contains(&key.as_str()) {
                    keys.push(key);
                }
            }
        }
        let mut out = Map::new();
        for key in keys {
            let members: Vec<Cand<'a>> = live
                .iter()
                .filter_map(|(fragment, value)| value.get(key).map(|member| (*fragment, member)))
                .collect();
            let child = self
                .nav
                .and_then(|nav| node.and_then(|node| nav.property(node, key)));
            if let Some(value) = self.merge(child, &members, &child_path(path, key)) {
                out.insert(key.to_string(), value);
            }
        }
        Value::Object(out)
    }

    fn resolve_scalar(&mut self, live: &[Cand<'a>], path: &str) -> Option<Value> {
        let winner = self.best(live)?;
        let (agreeing, others): (Vec<Cand<'a>>, Vec<Cand<'a>>) = live
            .iter()
            .copied()
            .partition(|cand| json_eq(cand.1, winner.1));
        if !others.is_empty() {
            // One rejected entry per distinct losing value: its strongest candidate.
            let mut groups: Vec<Vec<Cand<'a>>> = Vec::new();
            for cand in others {
                match groups.iter_mut().find(|group| json_eq(group[0].1, cand.1)) {
                    Some(group) => group.push(cand),
                    None => groups.push(vec![cand]),
                }
            }
            let rejected = groups
                .iter()
                .filter_map(|group| self.best(group))
                .map(|cand| self.candidate(cand))
                .collect();
            self.conflicts.push(Conflict {
                path: path.to_string(),
                chosen: self.candidate(winner),
                rejected,
            });
        }
        self.record(path, &agreeing);
        Some(winner.1.clone())
    }

    fn merge_array(&mut self, node: Option<&'a Value>, live: &[Cand<'a>], path: &str) -> Value {
        let nav = self.nav;
        let schema = nav.zip(node);
        let key = schema.map_or_else(Vec::new, |(nav, node)| nav.identity_key(node));
        let item_schema = schema.and_then(|(nav, node)| nav.items(node));

        let mut entries: Vec<Entry<'a>> = Vec::new();
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        for (fragment, array) in live {
            let mut repeats: HashMap<String, usize> = HashMap::new();
            for item in array.as_array().into_iter().flatten() {
                let (id, keyed) = identity(item, &key);
                // A declared key names one record however often it appears. Hash identity is a
                // multiset: the n-th repeat inside a fragment matches the n-th existing entry.
                let occurrence = if keyed {
                    0
                } else {
                    let seen = repeats.entry(id.clone()).or_insert(0);
                    *seen += 1;
                    *seen - 1
                };
                let existing = by_id
                    .get(&id)
                    .and_then(|slots| slots.get(occurrence))
                    .copied();
                match existing {
                    Some(slot) => entries[slot].cands.push((*fragment, item)),
                    None => {
                        by_id.entry(id.clone()).or_default().push(entries.len());
                        entries.push(Entry {
                            id,
                            keyed,
                            cands: vec![(*fragment, item)],
                        });
                    }
                }
            }
        }

        if schema.is_some_and(|(nav, node)| nav.flag(node, "uniqueItems")) {
            let mut unique: Vec<Entry<'a>> = Vec::new();
            for entry in entries {
                match unique.iter_mut().find(|kept| kept.id == entry.id) {
                    Some(kept) => kept.cands.extend(entry.cands),
                    None => unique.push(entry),
                }
            }
            entries = unique;
        }
        if let Some(max) = schema.and_then(|(nav, node)| nav.uint(node, "maxItems"))
            && entries.len() > max
        {
            self.warnings.push(format!(
                "`{}` has {} items after merging but the schema allows {max}; the last {} were \
                 dropped",
                display_path(path),
                entries.len(),
                entries.len() - max
            ));
            entries.truncate(max);
        }

        let mut out = Vec::with_capacity(entries.len());
        for (index, mut entry) in entries.into_iter().enumerate() {
            entry.cands.sort_by_key(|cand| cand.0);
            let item_path = format!("{path}/{index}");
            self.record(&item_path, &entry.cands);
            let value = if entry.keyed {
                self.merge(item_schema, &entry.cands, &item_path)
            } else {
                // Same normalized content: keep the strongest candidate's spelling.
                self.best(&entry.cands).map(|cand| cand.1.clone())
            };
            out.extend(value);
        }

        if let Some(min) = schema.and_then(|(nav, node)| nav.uint(node, "minItems"))
            && out.len() < min
        {
            self.partial = true;
            self.warnings.push(format!(
                "`{}` has {} item(s) after merging but the schema requires at least {min}; no \
                 items were invented",
                display_path(path),
                out.len()
            ));
        }
        Value::Array(out)
    }

    fn check_required(&mut self, node: &'a Value, value: &Value, path: &str) {
        let Some(nav) = self.nav else { return };
        match value {
            Value::Object(map) => {
                for name in nav.required(node) {
                    if !map.contains_key(name) {
                        self.partial = true;
                        self.warnings.push(format!(
                            "required property `{}` was not found in the source content and was \
                             left out",
                            child_path(path, name)
                        ));
                    }
                }
                for (name, member) in map {
                    if let Some(child) = nav.property(node, name) {
                        self.check_required(child, member, &child_path(path, name));
                    }
                }
            }
            Value::Array(items) => {
                if let Some(child) = nav.items(node) {
                    for (index, item) in items.iter().enumerate() {
                        self.check_required(child, item, &format!("{path}/{index}"));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Merge `fragments` (in source order: URL order, then chunk order) into one value.
///
/// With a schema, merging follows it (keys, array constraints, required properties) and the
/// result is validated against it. Without one, merging is purely structural and arrays use
/// content-hash identity.
#[must_use]
pub fn merge_fragments(schema: Option<&CompiledSchema>, fragments: &[Fragment]) -> Merged {
    let nav = schema.map(CompiledSchema::nav);
    let root = nav.map(|nav| nav.root());
    let mut merger = Merger {
        nav,
        fragments,
        conflicts: Vec::new(),
        provenance: Vec::new(),
        warnings: Vec::new(),
        partial: false,
    };
    let cands: Vec<Cand<'_>> = fragments
        .iter()
        .enumerate()
        .map(|(index, fragment)| (index, &fragment.value))
        .collect();
    let value = merger
        .merge(root, &cands, "")
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| match root.and_then(|root| root.get("type")) {
            Some(Value::String(kind)) if kind == "array" => json!([]),
            Some(Value::String(kind)) if kind != "object" => Value::Null,
            _ => json!({}),
        });
    if let Some(root) = root {
        merger.check_required(root, &value, "");
    }
    let violations = schema.map_or_else(Vec::new, |schema| schema.violations(&value));
    let valid = violations.is_empty();
    if !valid {
        merger.partial = true;
        merger.warnings.push(format!(
            "the merged result does not satisfy the schema ({} violation(s)); it is returned as \
             extracted, without invented values",
            violations.len()
        ));
    }
    Merged {
        value,
        valid,
        partial: merger.partial,
        violations,
        warnings: merger.warnings,
        conflicts: merger.conflicts,
        provenance: merger.provenance,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LlmError;
    use crate::schema::RefPolicy;

    fn compile(schema: Value) -> CompiledSchema {
        CompiledSchema::compile(&schema, &RefPolicy::local_only()).unwrap()
    }

    fn fragment(url: &str, chunk: usize, confidence: f64, value: Value) -> Fragment {
        Fragment {
            value,
            source: SourceRef {
                url: Some(url.into()),
                chunk,
            },
            confidence,
        }
    }

    fn source(url: &str, chunk: usize) -> SourceRef {
        SourceRef {
            url: Some(url.into()),
            chunk,
        }
    }

    fn provenance_of<'m>(merged: &'m Merged, path: &str) -> &'m [SourceRef] {
        &merged
            .provenance
            .iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("no provenance for {path}: {:?}", merged.provenance))
            .sources
    }

    // Policy: conflicting scalars — highest confidence wins, conflicts recorded.
    #[test]
    fn conflicting_scalars_prefer_the_highest_confidence() {
        let schema = compile(json!({"type": "object", "properties": {
            "price": {"type": "number"}, "name": {"type": "string"}}}));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment(
                    "https://a.example/1",
                    0,
                    0.4,
                    json!({"price": 10, "name": "Widget"}),
                ),
                fragment("https://a.example/1", 1, 0.9, json!({"price": 12})),
                fragment(
                    "https://a.example/2",
                    0,
                    0.6,
                    json!({"price": 11, "name": "Widget"}),
                ),
            ],
        );
        assert_eq!(merged.value, json!({"price": 12, "name": "Widget"}));
        assert!(merged.valid && !merged.partial);
        assert_eq!(
            merged.conflicts.len(),
            1,
            "agreeing `name` values are not a conflict"
        );
        let conflict = &merged.conflicts[0];
        assert_eq!(conflict.path, "/price");
        assert_eq!(conflict.chosen.value, json!(12));
        assert_eq!(conflict.chosen.source, source("https://a.example/1", 1));
        assert_eq!(conflict.chosen.confidence, 0.9);
        let rejected: Vec<_> = conflict.rejected.iter().map(|c| c.value.clone()).collect();
        assert_eq!(rejected, vec![json!(10), json!(11)]);
    }

    // Policy: conflicting scalars — ties are broken by source order.
    #[test]
    fn scalar_ties_are_broken_by_source_order() {
        let merged = merge_fragments(
            None,
            &[
                fragment("https://a.example/1", 0, 0.5, json!({"title": "First"})),
                fragment("https://a.example/2", 0, 0.5, json!({"title": "Second"})),
                fragment(
                    "https://a.example/3",
                    0,
                    f64::NAN,
                    json!({"title": "Third"}),
                ),
            ],
        );
        assert_eq!(merged.value, json!({"title": "First"}));
        assert_eq!(
            merged.conflicts[0].chosen.source,
            source("https://a.example/1", 0)
        );
        assert_eq!(merged.conflicts[0].rejected.len(), 2);
        // A later, equally confident source that agrees is not a conflict; 1 equals 1.0.
        let agreeing = merge_fragments(
            None,
            &[
                fragment("https://a.example/1", 0, 0.5, json!({"n": 1})),
                fragment(
                    "https://a.example/2",
                    0,
                    0.5,
                    json!({"n": 1.0, "extra": null}),
                ),
            ],
        );
        assert!(agreeing.conflicts.is_empty());
        assert_eq!(agreeing.value, json!({"n": 1, "extra": null}));
    }

    // Policy: conflicts are recorded in `sources` for `showSources`.
    #[test]
    fn conflicts_are_recorded_in_sources() {
        let merged = merge_fragments(
            None,
            &[
                fragment("https://a.example/1", 0, 0.9, json!({"ceo": "Ada"})),
                fragment("https://b.example/", 2, 0.3, json!({"ceo": "Bob"})),
            ],
        );
        let sources = merged.sources_json();
        assert_eq!(sources["/ceo"], json!(["https://a.example/1"]));
        assert_eq!(
            sources["x-ferrocrawl-conflicts"],
            json!([{
                "path": "/ceo",
                "chosen": {"value": "Ada", "url": "https://a.example/1", "chunk": 0,
                           "confidence": 0.9},
                "rejected": [{"value": "Bob", "url": "https://b.example/", "chunk": 2,
                              "confidence": 0.3}],
            }])
        );
        let calm = merge_fragments(
            None,
            &[fragment("https://a.example/1", 0, 0.9, json!({"a": 1}))],
        );
        assert!(calm.sources_json().get("x-ferrocrawl-conflicts").is_none());
    }

    // Policy: array item identity — schema-declared `x-ferrocrawl-key`.
    #[test]
    fn array_items_with_a_declared_key_merge_into_one_record() {
        let schema = compile(json!({"type": "object", "properties": {"products": {
            "type": "array",
            "x-ferrocrawl-key": "sku",
            "items": {"type": "object", "properties": {
                "sku": {"type": "string"}, "name": {"type": "string"},
                "price": {"type": "number"}}}}}}));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment(
                    "https://shop.example/a",
                    0,
                    0.8,
                    json!({"products": [
                    {"sku": "A-1", "name": "Anvil"},
                    {"sku": "B-2", "name": "Bellows", "price": 30}]}),
                ),
                fragment(
                    "https://shop.example/a",
                    1,
                    0.6,
                    json!({"products": [
                    {"sku": " a-1 ", "price": 99.5},
                    {"sku": "C-3", "name": "Chisel"},
                    {"name": "No SKU"}]}),
                ),
            ],
        );
        assert_eq!(
            merged.value,
            json!({"products": [
                {"sku": "A-1", "name": "Anvil", "price": 99.5},
                {"sku": "B-2", "name": "Bellows", "price": 30},
                {"sku": "C-3", "name": "Chisel"},
                {"name": "No SKU"}]})
        );
        // The key itself differed only in case/spacing: the earlier spelling wins, and that
        // difference is reported like any other scalar disagreement.
        assert!(merged.conflicts.iter().any(|c| c.path == "/products/0/sku"));
    }

    // Policy: array item identity — composite keys, declared on the items schema.
    #[test]
    fn composite_keys_identify_items() {
        let schema = compile(json!({"type": "array", "items": {
            "type": "object", "x-ferrocrawl-key": ["first", "last"],
            "properties": {"first": {"type": "string"}, "last": {"type": "string"},
                           "role": {"type": "string"}}}}));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment("u", 0, 0.5, json!([{"first": "Ada", "last": "Lovelace"}])),
                fragment(
                    "u",
                    1,
                    0.5,
                    json!([
                    {"first": "Ada", "last": "Byron", "role": "poet"},
                    {"first": "Ada", "last": "Lovelace", "role": "analyst"}]),
                ),
            ],
        );
        assert_eq!(
            merged.value,
            json!([
                {"first": "Ada", "last": "Lovelace", "role": "analyst"},
                {"first": "Ada", "last": "Byron", "role": "poet"}])
        );
    }

    // Policy: array item identity — normalized content hash when no key is declared.
    #[test]
    fn array_items_without_a_key_use_a_normalized_content_hash() {
        let merged = merge_fragments(
            None,
            &[
                fragment(
                    "https://a.example/",
                    0,
                    0.5,
                    json!({"tags": ["Rust", "Web  Scraping"],
                    "people": [{"name": "Ada", "age": 36, "note": null}]}),
                ),
                fragment(
                    "https://a.example/",
                    1,
                    0.9,
                    json!({"tags": ["web scraping", "rust ", "LLM"],
                    "people": [{"age": 36.0, "name": "ada"}, {"name": "Ada", "age": 37}]}),
                ),
            ],
        );
        // Equal after normalization (case, whitespace, key order, null members, 36 vs 36.0):
        // one item each, spelled as the higher-confidence fragment wrote it.
        assert_eq!(
            merged.value["tags"],
            json!(["rust ", "web scraping", "LLM"])
        );
        assert_eq!(
            merged.value["people"],
            json!([{"age": 36.0, "name": "ada"}, {"name": "Ada", "age": 37}])
        );
        assert!(
            merged.conflicts.is_empty(),
            "hash-equal items are not conflicts"
        );
    }

    // Policy: hash identity is a multiset — repeats inside one fragment are data, not noise.
    #[test]
    fn repeats_within_one_fragment_are_kept_but_not_multiplied_across_fragments() {
        let merged = merge_fragments(
            None,
            &[
                fragment("u", 0, 0.5, json!([1, 1, 2])),
                fragment("u", 1, 0.5, json!([1, 2, 2, 3])),
            ],
        );
        assert_eq!(merged.value, json!([1, 1, 2, 2, 3]));
    }

    // Policy: missing required properties → partial result plus a warning, never invented.
    #[test]
    fn missing_required_properties_give_a_partial_result_and_a_warning() {
        let schema = compile(json!({
            "type": "object",
            "required": ["title", "author"],
            "properties": {
                "title": {"type": "string"},
                "author": {"type": "object", "required": ["name", "email"], "properties": {
                    "name": {"type": "string"}, "email": {"type": "string"}}},
                "chapters": {"type": "array", "items": {"type": "object",
                    "required": ["heading"], "properties": {"heading": {"type": "string"},
                    "pages": {"type": "integer"}}}}
            }
        }));
        let merged = merge_fragments(
            Some(&schema),
            &[fragment(
                "https://a.example/",
                0,
                0.7,
                json!({
                "author": {"name": "Ada"}, "chapters": [{"pages": 3}]}),
            )],
        );
        assert_eq!(
            merged.value,
            json!({"author": {"name": "Ada"}, "chapters": [{"pages": 3}]}),
            "nothing may be invented to satisfy `required`"
        );
        assert!(merged.partial && !merged.valid);
        for missing in ["`/title`", "`/author/email`", "`/chapters/0/heading`"] {
            assert!(
                merged
                    .warnings
                    .iter()
                    .any(|w| w.contains(missing) && w.contains("required")),
                "no warning for {missing}: {:?}",
                merged.warnings
            );
        }
        // No fragments at all: still a typed, empty, partial result.
        let empty = merge_fragments(Some(&schema), &[]);
        assert_eq!(empty.value, json!({}));
        assert!(empty.partial);
    }

    // Policy: global constraints — `minItems` is judged after merging, not per chunk.
    #[test]
    fn min_items_applies_to_the_merged_array() {
        let schema = compile(json!({"type": "object", "properties": {"links": {
            "type": "array", "minItems": 2, "items": {"type": "string"}}}}));
        // Each chunk alone would fail minItems; together they satisfy it.
        let enough = merge_fragments(
            Some(&schema),
            &[
                fragment("u", 0, 0.5, json!({"links": ["a"]})),
                fragment("u", 1, 0.5, json!({"links": ["b"]})),
            ],
        );
        assert_eq!(enough.value, json!({"links": ["a", "b"]}));
        assert!(enough.valid && !enough.partial && enough.warnings.is_empty());
        // Still short after merging: warn, mark partial, do not pad.
        let short = merge_fragments(
            Some(&schema),
            &[fragment("u", 0, 0.5, json!({"links": ["a"]}))],
        );
        assert_eq!(short.value, json!({"links": ["a"]}));
        assert!(short.partial && !short.valid);
        assert!(
            short
                .warnings
                .iter()
                .any(|w| w.contains("`/links`") && w.contains("at least 2"))
        );
    }

    // Policy: global constraints — `uniqueItems` is enforced after merging.
    #[test]
    fn unique_items_applies_to_the_merged_array() {
        let unique =
            compile(json!({"type": "array", "uniqueItems": true, "items": {"type": "integer"}}));
        let merged = merge_fragments(
            Some(&unique),
            &[
                fragment("u", 0, 0.5, json!([1, 1, 2])),
                fragment("u", 1, 0.5, json!([2, 3, 3])),
            ],
        );
        assert_eq!(merged.value, json!([1, 2, 3]));
        assert!(merged.valid);
        // Without `uniqueItems`, in-fragment repeats survive (see the multiset test above).
        let plain = compile(json!({"type": "array", "items": {"type": "integer"}}));
        let merged = merge_fragments(Some(&plain), &[fragment("u", 0, 0.5, json!([1, 1, 2]))]);
        assert_eq!(merged.value, json!([1, 1, 2]));
    }

    // Policy: global constraints — `maxItems` trims in source order, with a warning.
    #[test]
    fn max_items_trims_the_merged_array_with_a_warning() {
        let schema = compile(json!({"type": "array", "maxItems": 2, "items": {"type": "string"}}));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment("u", 0, 0.5, json!(["a", "b"])),
                fragment("u", 1, 0.5, json!(["c"])),
            ],
        );
        assert_eq!(merged.value, json!(["a", "b"]));
        assert!(merged.valid);
        assert!(merged.warnings.iter().any(|w| w.contains("allows 2")));
    }

    // Policy: provenance — recorded per extracted record (URL + chunk).
    #[test]
    fn provenance_records_url_and_chunk_per_record() {
        let schema = compile(json!({"type": "object", "properties": {
            "company": {"type": "string"},
            "offices": {"type": "array", "x-ferrocrawl-key": "city", "items": {"type": "object",
                "properties": {"city": {"type": "string"}, "staff": {"type": "integer"}}}}}}));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment(
                    "https://a.example/about",
                    0,
                    0.9,
                    json!({"company": "Acme",
                    "offices": [{"city": "Paris"}]}),
                ),
                fragment(
                    "https://a.example/about",
                    3,
                    0.9,
                    json!({
                    "offices": [{"city": "Paris", "staff": 40}, {"city": "Oslo"}]}),
                ),
                fragment(
                    "https://a.example/contact",
                    0,
                    0.9,
                    json!({"company": "Acme",
                    "offices": [{"city": "Oslo", "staff": 7}]}),
                ),
            ],
        );
        assert_eq!(
            provenance_of(&merged, "/offices/0"),
            [
                source("https://a.example/about", 0),
                source("https://a.example/about", 3)
            ]
        );
        assert_eq!(
            provenance_of(&merged, "/offices/1"),
            [
                source("https://a.example/about", 3),
                source("https://a.example/contact", 0)
            ]
        );
        assert_eq!(
            provenance_of(&merged, "/offices/1/staff"),
            [source("https://a.example/contact", 0)]
        );
        assert_eq!(
            provenance_of(&merged, "/company"),
            [
                source("https://a.example/about", 0),
                source("https://a.example/contact", 0)
            ]
        );
        let sources = merged.sources_json();
        assert_eq!(
            sources["/offices/1"],
            json!(["https://a.example/about", "https://a.example/contact"])
        );
        assert_eq!(sources["/offices/0"], json!(["https://a.example/about"]));
    }

    // Policy: final validation — the merged result is validated, not just each chunk.
    #[test]
    fn the_final_merged_result_is_validated_against_the_schema() {
        // `phone` and `email` are mutually exclusive. Each chunk is valid on its own; only the
        // merged value breaks the rule, and only final validation can see that.
        let schema = compile(json!({
            "type": "object",
            "properties": {"phone": {"type": "string"}, "email": {"type": "string"}},
            "not": {"required": ["phone", "email"]}
        }));
        let chunks = [
            fragment("u", 0, 0.5, json!({"phone": "555-0100"})),
            fragment("u", 1, 0.5, json!({"email": "a@example.com"})),
        ];
        for chunk in &chunks {
            assert!(schema.violations(&chunk.value).is_empty());
        }
        let merged = merge_fragments(Some(&schema), &chunks);
        assert!(!merged.valid && merged.partial);
        assert_eq!(merged.violations.len(), 1);
        assert!(
            !merged.violations[0].contains("555-0100"),
            "no instance values in violations"
        );
        assert!(
            merged
                .warnings
                .iter()
                .any(|w| w.contains("does not satisfy the schema"))
        );
    }

    // Policy: `$ref` — local references are followed when merging; remote ones never compile.
    #[test]
    fn local_refs_guide_the_merge_and_remote_refs_are_refused() {
        let schema = compile(json!({
            "type": "object",
            "properties": {"team": {"$ref": "#/$defs/people"}},
            "$defs": {
                "people": {"type": "array", "items": {"$ref": "#/$defs/person"}},
                "person": {"type": "object", "x-ferrocrawl-key": "id", "required": ["id", "name"],
                    "properties": {"id": {"type": "integer"}, "name": {"type": "string"}}}
            }
        }));
        let merged = merge_fragments(
            Some(&schema),
            &[
                fragment("u", 0, 0.5, json!({"team": [{"id": 1}]})),
                fragment(
                    "u",
                    1,
                    0.5,
                    json!({"team": [{"id": 1, "name": "Ada"}, {"id": 2}]}),
                ),
            ],
        );
        assert_eq!(
            merged.value,
            json!({"team": [{"id": 1, "name": "Ada"}, {"id": 2}]})
        );
        assert!(merged.warnings.iter().any(|w| w.contains("`/team/1/name`")));

        let remote = json!({"type": "object",
            "properties": {"team": {"$ref": "https://schemas.example/people.json"}}});
        assert!(matches!(
            CompiledSchema::compile(&remote, &RefPolicy::local_only()),
            Err(LlmError::InvalidSchema(_))
        ));
    }

    #[test]
    fn mixed_shapes_are_resolved_as_whole_values() {
        let merged = merge_fragments(
            None,
            &[
                fragment("u", 0, 0.2, json!({"address": "1 Main St"})),
                fragment("u", 1, 0.8, json!({"address": {"street": "1 Main St"}})),
            ],
        );
        assert_eq!(merged.value, json!({"address": {"street": "1 Main St"}}));
        assert_eq!(merged.conflicts.len(), 1);
        // Root-level scalars and a root-level null.
        let scalar = merge_fragments(None, &[fragment("u", 0, 0.5, json!("just text"))]);
        assert_eq!(scalar.value, json!("just text"));
        assert_eq!(scalar.sources_json(), json!({"/": ["u"]}));
        let null = merge_fragments(None, &[fragment("u", 0, 0.5, Value::Null)]);
        assert_eq!(null.value, json!({}));
    }

    #[test]
    fn pointer_segments_are_escaped() {
        let merged = merge_fragments(None, &[fragment("u", 0, 0.5, json!({"a/b": {"c~d": 1}}))]);
        assert_eq!(merged.provenance[0].path, "/a~1b/c~0d");
    }
}
