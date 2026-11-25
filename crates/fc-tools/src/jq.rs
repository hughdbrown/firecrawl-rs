//! The part of `jq` the library offers: paths, iteration, pipes, `keys` and `length`.
// shortcut: no select/map/arithmetic; upgrade (the `jaq` crate) if agents need real filters.

use serde_json::{Value, json};

enum Step {
    Field(String),
    Index(i64),
    Iterate,
    Keys,
    Length,
}

fn parse_path(text: &str, steps: &mut Vec<(Step, bool)>) -> Result<(), String> {
    let bad = || format!("jq: unsupported filter `{text}`");
    let mut rest = text;
    if rest == "." {
        return Ok(());
    }
    while !rest.is_empty() {
        let step;
        if let Some(inner) = rest.strip_prefix('[').or_else(|| rest.strip_prefix(".[")) {
            let (inside, after) = inner.split_once(']').ok_or_else(bad)?;
            rest = after;
            step = if inside.is_empty() {
                Step::Iterate
            } else if let Ok(n) = inside.parse() {
                Step::Index(n)
            } else {
                let name = inside.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
                Step::Field(name.ok_or_else(bad)?.to_string())
            };
        } else if let Some(quoted) = rest.strip_prefix(".\"") {
            let (name, after) = quoted.split_once('"').ok_or_else(bad)?;
            rest = after;
            step = Step::Field(name.to_string());
        } else if let Some(name) = rest.strip_prefix('.') {
            let end = name
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(name.len());
            if end == 0 {
                return Err(bad());
            }
            rest = &name[end..];
            step = Step::Field(name[..end].to_string());
        } else {
            return Err(bad());
        }
        let optional = rest.starts_with('?');
        rest = rest.strip_prefix('?').unwrap_or(rest);
        steps.push((step, optional));
    }
    Ok(())
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn apply(step: &Step, v: Value) -> Result<Vec<Value>, String> {
    Ok(match (step, v) {
        (Step::Field(_) | Step::Index(_), Value::Null) => vec![Value::Null],
        (Step::Field(k), Value::Object(mut m)) => vec![m.remove(k).unwrap_or(Value::Null)],
        (Step::Index(n), Value::Array(mut a)) => {
            let len = i64::try_from(a.len()).unwrap_or(i64::MAX);
            let at = if *n < 0 { len + n } else { *n };
            match usize::try_from(at) {
                Ok(i) if i < a.len() => vec![a.swap_remove(i)],
                _ => vec![Value::Null],
            }
        }
        (Step::Iterate, Value::Array(a)) => a,
        (Step::Iterate, Value::Object(m)) => m.into_iter().map(|(_, v)| v).collect(),
        (Step::Keys, Value::Object(m)) => {
            let mut keys: Vec<String> = m.keys().cloned().collect();
            keys.sort();
            vec![json!(keys)]
        }
        (Step::Keys, Value::Array(a)) => vec![json!((0..a.len()).collect::<Vec<_>>())],
        (Step::Length, Value::Array(a)) => vec![json!(a.len())],
        (Step::Length, Value::Object(m)) => vec![json!(m.len())],
        (Step::Length, Value::String(s)) => vec![json!(s.chars().count())],
        (Step::Length, Value::Null) => vec![json!(0)],
        (Step::Field(k), v) => return Err(format!("jq: cannot index {} with \"{k}\"", kind(&v))),
        (Step::Index(_), v) => return Err(format!("jq: cannot index {} with a number", kind(&v))),
        (Step::Iterate, v) => return Err(format!("jq: cannot iterate over {}", kind(&v))),
        (Step::Keys, v) => return Err(format!("jq: {} has no keys", kind(&v))),
        (Step::Length, v) => return Err(format!("jq: {} has no length", kind(&v))),
    })
}

/// Apply `filter` to `input`.
pub(crate) fn eval(filter: &str, input: Value) -> Result<Vec<Value>, String> {
    let mut steps = Vec::new();
    for part in filter.split('|').map(str::trim) {
        match part {
            "keys" => steps.push((Step::Keys, false)),
            "length" => steps.push((Step::Length, false)),
            path => parse_path(path, &mut steps)?,
        }
    }
    let mut values = vec![input];
    for (step, optional) in &steps {
        let mut next = Vec::new();
        for v in values {
            match apply(step, v) {
                Ok(out) => next.extend(out),
                Err(_) if *optional => {}
                Err(e) => return Err(e),
            }
        }
        values = next;
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_iteration_pipes_keys_and_length() {
        let v = json!({"a": {"b": [{"n": 1}, {"n": 2}]}, "s": "héé", "k-1": true});
        let run = |f: &str| eval(f, v.clone());
        assert_eq!(run("."), Ok(vec![v.clone()]));
        assert_eq!(run(".a.b[].n"), Ok(vec![json!(1), json!(2)]));
        assert_eq!(run(".a.b | .[-1] | .n"), Ok(vec![json!(2)]));
        assert_eq!(run(".a.b[5].n"), Ok(vec![Value::Null]));
        assert_eq!(run(".[\"k-1\"]"), Ok(vec![json!(true)]));
        assert_eq!(run(".\"k-1\""), Ok(vec![json!(true)]));
        assert_eq!(run("keys"), Ok(vec![json!(["a", "k-1", "s"])]));
        assert_eq!(run(".a.b | length"), Ok(vec![json!(2)]));
        assert_eq!(run(".s | length"), Ok(vec![json!(3)]));
        assert_eq!(run(".s.x?"), Ok(vec![]));
        assert!(run(".s.x").unwrap_err().contains("cannot index string"));
        assert!(run(".s[]").unwrap_err().contains("cannot iterate"));
        for unsupported in ["select(.a)", ".a + 1", "..", ".[", ".a.\"b"] {
            assert!(
                run(unsupported).unwrap_err().contains("unsupported"),
                "{unsupported}"
            );
        }
    }
}
