//! The catalogue: finding tools and rendering their contracts.

use std::collections::{BTreeMap, BTreeSet};

use fc_core::config_indexes::{CapabilitySpec, OptionSpec, ProviderSpec};
use fc_core::tools::ToolDetail;
use serde_json::{Map, Value, json};

use crate::Tools;

/// A tool and why it was found.
pub(crate) struct Found<'a> {
    pub(crate) provider: &'a ProviderSpec,
    pub(crate) capability: &'a CapabilitySpec,
    pub(crate) semantic: bool,
    pub(crate) urls: Vec<String>,
}

pub(crate) fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(|w| {
            let w = w.to_lowercase();
            // So that "packages" finds "package".
            w.strip_suffix('s')
                .filter(|s| s.len() > 2)
                .map_or(w.clone(), str::to_string)
        })
        .collect()
}

/// Whether `url`'s host is one of `domains` or under one.
fn covers(domains: &[String], url: &str) -> bool {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
    else {
        return false;
    };
    domains
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Tools that match `query` by its words (rarer words count more), best first, and tools whose
/// provider covers one of `urls`; up to `limit` of each.
// shortcut: lexical matching, not embeddings; upgrade if a local embedding model is configured.
pub(crate) fn discover<'a>(
    tools: &'a Tools,
    query: Option<&str>,
    urls: &[String],
    limit: usize,
) -> Vec<Found<'a>> {
    let all: Vec<(&ProviderSpec, &CapabilitySpec)> = tools.capabilities().collect();
    let texts: Vec<BTreeSet<String>> = all
        .iter()
        .map(|(p, c)| {
            let options: Vec<&str> = c.options.iter().map(|o| o.name.as_str()).collect();
            words(&format!(
                "{} {} {} {} {} {} {} {}",
                p.id,
                p.name,
                p.description,
                p.category,
                c.id,
                c.name,
                c.description,
                options.join(" ")
            ))
        })
        .collect();
    let mut scored: Vec<(f64, usize)> = Vec::new();
    if let Some(query) = query {
        let wanted = words(query);
        for (i, text) in texts.iter().enumerate() {
            let score: f64 = wanted
                .iter()
                .filter(|w| text.contains(*w))
                .map(|w| {
                    let having = texts.iter().filter(|t| t.contains(w)).count();
                    // Small counts: exact as floats.
                    (1.0 + texts.len() as f64 / having.max(1) as f64).ln()
                })
                .sum();
            if score > 0.0 {
                scored.push((score, i));
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.truncate(limit);
    }
    let mut found: Vec<Found<'a>> = scored
        .iter()
        .map(|&(_, i)| Found {
            provider: all[i].0,
            capability: all[i].1,
            semantic: true,
            urls: Vec::new(),
        })
        .collect();
    let mut by_domain = 0;
    for (provider, capability) in &all {
        let matched: Vec<String> = urls
            .iter()
            .filter(|u| covers(&provider.domains, u))
            .cloned()
            .collect();
        if matched.is_empty() {
            continue;
        }
        let same = |f: &Found<'_>| f.provider.id == provider.id && f.capability.id == capability.id;
        if let Some(known) = found.iter_mut().find(|f| same(f)) {
            known.urls = matched;
        } else if by_domain < limit {
            by_domain += 1;
            found.push(Found {
                provider,
                capability,
                semantic: false,
                urls: matched,
            });
        }
    }
    found
}

/// The typed value of an option given as request text.
fn typed(option: &OptionSpec, text: &str) -> Value {
    match option.kind.as_str() {
        "integer" | "number" | "boolean" => {
            serde_json::from_str(text).unwrap_or_else(|_| json!(text))
        }
        _ => json!(text),
    }
}

/// The options of the contract's example call.
pub(crate) fn example(c: &CapabilitySpec) -> Map<String, Value> {
    c.options
        .iter()
        .filter(|o| !o.example.is_empty())
        .map(|o| (o.name.clone(), typed(o, &o.example)))
        .collect()
}

fn kind(o: &OptionSpec) -> &str {
    if o.kind.is_empty() { "string" } else { &o.kind }
}

/// The contract's inputs, as `DiscoveredTool.options`.
pub(crate) fn options(c: &CapabilitySpec) -> Value {
    c.options
        .iter()
        .map(|o| {
            json!({
                "name": o.name, "type": kind(o), "required": o.required,
                "description": o.description,
            })
        })
        .collect()
}

/// The contract's output, as `DiscoveredTool.response`.
pub(crate) fn response(c: &CapabilitySpec) -> Value {
    let mut out = json!({ "about": c.response });
    if !c.key.is_empty() {
        out["key"] = json!(c.key);
    }
    out
}

/// The rules a call has to follow beyond single options.
pub(crate) fn rules(c: &CapabilitySpec) -> BTreeMap<&'static str, Value> {
    let mut out = BTreeMap::new();
    if !c.requires_one_of.is_empty() {
        out.insert("requiresOneOf", json!(c.requires_one_of));
    }
    if let Some(p) = &c.pagination {
        out.insert(
            "pagination",
            json!({ "limit": p.limit, "cursor": p.cursor, "style": p.style }),
        );
    }
    out
}

pub(crate) fn call_of(p: &ProviderSpec, c: &CapabilitySpec) -> Value {
    json!({ "provider": p.id, "capability": c.id, "options": example(c) })
}

/// A wire `DiscoveredTool` at `detail`.
pub(crate) fn tool(found: &Found<'_>, detail: ToolDetail) -> Value {
    let (p, c) = (found.provider, found.capability);
    let mut out = json!({ "provider": p.id, "capability": c.id, "description": c.description });
    if detail == ToolDetail::Compact {
        return out;
    }
    out["id"] = json!(format!("{}/{}", p.id, c.id));
    out["name"] = json!(c.name);
    out["creditsCost"] = json!(0);
    out["perRecord"] = json!(false);
    let mut by = Vec::new();
    if found.semantic {
        by.push("semantic");
    }
    if !found.urls.is_empty() {
        by.push("domain");
        out["matchedUrls"] = json!(found.urls);
    }
    out["matchedBy"] = json!(by);
    if detail == ToolDetail::Full {
        out["options"] = options(c);
        out["response"] = response(c);
        out["examples"] = json!([call_of(p, c)]);
        for (key, value) in rules(c) {
            out[key] = value;
        }
    }
    out
}

/// The capability's contract as the library's Markdown file.
pub(crate) fn contract(p: &ProviderSpec, c: &CapabilitySpec) -> String {
    let mut out = format!(
        "# {}\n\n{}\n\n- Provider: `{}` ({})\n- Capability: `{}`\n- Cost: free\n\n## Options\n\n",
        c.name, c.description, p.id, p.name, c.id
    );
    if c.options.is_empty() {
        out.push_str("None.\n");
    } else {
        out.push_str("| name | type | required | description |\n|---|---|---|---|\n");
    }
    for o in &c.options {
        let required = if o.required { "yes" } else { "no" };
        let line = format!(
            "| `{}` | {} | {required} | {} |\n",
            o.name,
            kind(o),
            o.description
        );
        out.push_str(&line);
    }
    for group in &c.requires_one_of {
        out.push_str(&format!(
            "\nrequiresOneOf: set at least one of `{}`.\n",
            group.join("`, `")
        ));
    }
    if let Some(page) = &c.pagination {
        let cursor = if page.style == "offset" {
            "the number of records to skip"
        } else {
            "the page number"
        };
        out.push_str(&format!(
            "\n## Pagination\n\n`{}` is the page size and `{}` is {cursor}. Keep the other \
             options the same to page through the results.\n",
            page.limit, page.cursor
        ));
    }
    out.push_str(&format!("\n## Response\n\n{}\n", c.response));
    if !c.key.is_empty() {
        out.push_str("`data` holds the records themselves.\n");
    }
    let call = serde_json::to_string_pretty(&call_of(p, c)).unwrap_or_default();
    out.push_str(&format!(
        "\n## Call\n\nRun it with alexandria_library_read (or `alexandria` on scrape):\n\n\
         ```json\n{call}\n```\n"
    ));
    out
}
