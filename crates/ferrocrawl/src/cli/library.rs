//! Provider calls (`scrape provider/capability`).

use anyhow::{Context as _, bail};
use fc_mcp::api::ApiRequest;
use serde_json::{Value, json};

use super::{Ctx, Failure};

/// The call objects for capability addresses (or JSON call objects) and their options, in order.
pub fn calls(capabilities: &[String], options: &[String]) -> anyhow::Result<Value> {
    if options.len() > capabilities.len() {
        bail!("more --options than provider calls");
    }
    let mut calls = Vec::new();
    for (i, raw) in capabilities.iter().enumerate() {
        let mut call = if raw.trim_start().starts_with('{') {
            serde_json::from_str(raw).context("--alexandria is not valid JSON")?
        } else {
            let Some((provider, capability)) = raw.split_once('/') else {
                bail!("`{raw}` is not a provider/capability address");
            };
            json!({ "provider": provider, "capability": capability })
        };
        if let Some(raw) = options.get(i) {
            let value: Value = serde_json::from_str(raw).context("--options is not valid JSON")?;
            if !value.is_object() {
                bail!("--options must be a JSON object");
            }
            call["options"] = value;
        }
        calls.push(call);
    }
    Ok(Value::Array(calls))
}

/// Run provider calls. The response carries the idempotency key it ran under.
pub async fn send(ctx: &Ctx, calls: Value, request_id: Option<&str>) -> Result<Value, Failure> {
    let id = request_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let request = ApiRequest::post("/v2/scrape", &json!({ "alexandria": calls }))
        .header("x-request-id", id.clone());
    let mut answer = ctx.call(request).await?;
    if let Value::Object(map) = &mut answer {
        map.insert("requestId".into(), json!(id));
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_become_calls() {
        let made = |c: &[&str], o: &[&str]| {
            let own = |s: &[&str]| s.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
            calls(&own(c), &own(o))
        };
        assert_eq!(
            made(
                &[
                    "benzinga/news/search",
                    "{\"provider\":\"p\",\"capability\":\"c\"}"
                ],
                &["{\"n\":1}"]
            )
            .unwrap(),
            json!([{"provider": "benzinga", "capability": "news/search", "options": {"n": 1}},
                {"provider": "p", "capability": "c"}])
        );
        for (c, o) in [
            (vec!["amazon"], vec![]),
            (vec!["a/b"], vec!["[]"]),
            (vec!["a/b"], vec!["{"]),
            (vec!["a/b"], vec!["{}", "{}"]),
            (vec!["{"], vec![]),
        ] {
            assert!(made(&c, &o).is_err(), "{c:?} {o:?}");
        }
    }
}
