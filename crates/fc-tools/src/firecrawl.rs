//! The built-in `firecrawl` provider: browsing the catalogue (`find-tools`), the library
//! command (`library`) and the caller's skills (`create-skill`, `update-skill`).

use std::collections::BTreeMap;

use fc_core::PrincipalId;
use fc_core::config_indexes::{CapabilitySpec, ProviderSpec};
use fc_core::tools::{Skill, SkillChange, SkillWrite, ToolCall};
use serde_json::{Map, Value, json};

use crate::catalog::{self, Found};
use crate::library::{self, Fs};
use crate::{Done, Failure, Tools};

/// The skills that ship with ferrocrawl, as their `SKILL.md`.
const BUNDLED_SKILLS: &[&str] = &[
    include_str!("skills/find-and-run-a-tool.md"),
    include_str!("skills/research-a-us-public-company.md"),
];

pub(crate) async fn call(tools: &Tools, p: &PrincipalId, call: &ToolCall) -> Result<Done, Failure> {
    let o = &call.options;
    match call.capability.as_str() {
        "find-tools" => find_tools(tools, o).map(Done::local),
        "library" => {
            only(o, &["command"])?;
            let command = text(o, "command", 4096)?.ok_or_else(|| required("command"))?;
            let out = library::run(&tree(tools, &skills(tools, p).await?), &command);
            Ok(Done::local(json!({
                "stdout": out.stdout, "stderr": out.stderr, "exitCode": out.exit_code,
                "truncated": out.truncated,
            })))
        }
        "create-skill" => create_skill(tools, p, o).await.map(Done::local),
        "update-skill" => update_skill(tools, p, o).await.map(Done::local),
        other => Err(Failure::new(
            "unknown_capability",
            format!("Provider `firecrawl` has no capability `{other}`."),
        )),
    }
}

// --- options ------------------------------------------------------------------------------------

fn required(name: &str) -> Failure {
    Failure::options(format!("Option `{name}` is required."))
}

fn only(o: &Map<String, Value>, known: &[&str]) -> Result<(), Failure> {
    match o.keys().find(|k| !known.contains(&k.as_str())) {
        Some(unknown) => Err(Failure::options(format!(
            "Unknown option `{unknown}`. This capability takes: {}.",
            known.join(", ")
        ))),
        None => Ok(()),
    }
}

/// A non-blank string option of at most `max` characters.
fn text(o: &Map<String, Value>, name: &str, max: usize) -> Result<Option<String>, Failure> {
    match o.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= max => {
            Ok(Some(s.clone()))
        }
        Some(_) => Err(Failure::options(format!(
            "Option `{name}` must be a non-empty string of at most {max} characters."
        ))),
    }
}

fn flag(o: &Map<String, Value>, name: &str) -> Result<Option<bool>, Failure> {
    match o.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Failure::options(format!(
            "Option `{name}` must be true or false."
        ))),
    }
}

fn number(o: &Map<String, Value>, name: &str, min: u64) -> Result<Option<u64>, Failure> {
    match o.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().filter(|n| *n >= min).map(Some).ok_or_else(|| {
            Failure::options(format!(
                "Option `{name}` must be an integer of at least {min}."
            ))
        }),
    }
}

fn list(o: &Map<String, Value>, name: &str) -> Result<Option<Vec<String>>, Failure> {
    let wrong = || Failure::options(format!("Option `{name}` must be a list of strings."));
    match o.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_string).ok_or_else(wrong))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(wrong()),
    }
}

// --- find-tools ---------------------------------------------------------------------------------

/// The group of a capability: its provider and the first part of its address.
fn group(p: &ProviderSpec, c: &CapabilitySpec) -> String {
    match c.id.split_once('/') {
        Some((first, _)) => format!("{}/{first}", p.id),
        None => p.id.clone(),
    }
}

fn find_tools(tools: &Tools, o: &Map<String, Value>) -> Result<Value, Failure> {
    only(
        o,
        &[
            "query",
            "urls",
            "providers",
            "categories",
            "groups",
            "capabilities",
            "level",
            "expand",
            "limit",
            "offset",
        ],
    )?;
    let query = text(o, "query", 500)?;
    let urls = list(o, "urls")?.unwrap_or_default();
    let selectors = [
        list(o, "providers")?,
        list(o, "categories")?,
        list(o, "groups")?,
        list(o, "capabilities")?,
    ];
    let expand = list(o, "expand")?.unwrap_or_default();
    if let Some(bad) = expand
        .iter()
        .find(|e| !matches!(e.as_str(), "options" | "response" | "examples"))
    {
        return Err(Failure::options(format!(
            "Unknown expand `{bad}`: use options, response or examples."
        )));
    }
    let limit = usize::try_from(number(o, "limit", 1)?.unwrap_or(20)).unwrap_or(usize::MAX);
    let limit = limit.min(100);
    let offset = usize::try_from(number(o, "offset", 0)?.unwrap_or(0)).unwrap_or(usize::MAX);
    let narrowed = query.is_some() || !urls.is_empty() || selectors.iter().any(Option::is_some);
    let level = match text(o, "level", 16)?.as_deref() {
        None if narrowed => "tools",
        None | Some("providers") => "providers",
        Some("groups") => "groups",
        Some("tools") => "tools",
        Some(other) => {
            return Err(Failure::options(format!(
                "Unknown level `{other}`: use providers, groups or tools."
            )));
        }
    };

    // By meaning or website when asked, otherwise the whole catalogue in its own order.
    let mut found: Vec<Found<'_>> = if query.is_some() || !urls.is_empty() {
        catalog::discover(tools, query.as_deref(), &urls, usize::MAX)
    } else {
        tools
            .capabilities()
            .map(|(provider, capability)| Found {
                provider,
                capability,
                semantic: false,
                urls: Vec::new(),
            })
            .collect()
    };
    let [providers, categories, groups, capabilities] = &selectors;
    let chosen = |wanted: &Option<Vec<String>>, value: &str| {
        wanted.as_ref().is_none_or(|w| w.iter().any(|x| x == value))
    };
    found.retain(|f| {
        let (p, c) = (f.provider, f.capability);
        chosen(providers, &p.id)
            && chosen(categories, &p.category)
            && chosen(groups, &group(p, c))
            && chosen(capabilities, &format!("{}/{}", p.id, c.id))
    });

    let next_for = |options: Value| json!({ "provider": "firecrawl", "capability": "find-tools", "options": options });
    let items: Vec<Value> = match level {
        "tools" => found
            .iter()
            .map(|f| {
                let (p, c) = (f.provider, f.capability);
                let mut item = catalog::tool(f, fc_core::tools::ToolDetail::Summary);
                item["execute"] = json!({ "provider": p.id, "capability": c.id });
                for part in &expand {
                    match part.as_str() {
                        "options" => {
                            item["options"] = catalog::options(c);
                            for (key, value) in catalog::rules(c) {
                                item[key] = value;
                            }
                        }
                        "response" => item["response"] = catalog::response(c),
                        _ => item["examples"] = json!([catalog::call_of(p, c)]),
                    }
                }
                item
            })
            .collect(),
        _ => {
            // Providers or groups, each with how many of the matching tools it holds.
            let mut entries: BTreeMap<String, (Value, usize)> = BTreeMap::new();
            for f in &found {
                let (p, c) = (f.provider, f.capability);
                let entry = if level == "providers" {
                    json!({
                        "id": p.id, "name": p.name, "description": p.description,
                        "category": p.category, "next": next_for(json!({"providers": [p.id]})),
                    })
                } else {
                    let id = group(p, c);
                    json!({
                        "id": id, "name": id, "provider": p.id,
                        "next": next_for(json!({"groups": [id]})),
                    })
                };
                let id = entry["id"].as_str().unwrap_or_default().to_string();
                entries.entry(id).or_insert((entry, 0)).1 += 1;
            }
            let counted = entries.into_values().map(|(mut entry, tools)| {
                entry["tools"] = json!(tools);
                entry
            });
            counted.collect()
        }
    };
    let total = items.len();
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    let next = if offset.saturating_add(page.len()) < total {
        let mut options = o.clone();
        options.insert("offset".into(), json!(offset + page.len()));
        next_for(Value::Object(options))
    } else {
        Value::Null
    };
    Ok(json!({ "level": level, "items": page, "total": total, "next": next }))
}

// --- skills -------------------------------------------------------------------------------------

async fn skills(tools: &Tools, p: &PrincipalId) -> Result<Vec<Skill>, Failure> {
    let listed = tools.inner.skills.list_skills(p).await;
    listed.map_err(|_| Failure::new("internal_error", "The skills could not be read."))
}

/// `key: value` lines between the `---` lines of a `SKILL.md`, and the text after them.
fn front_matter(file: &str) -> (BTreeMap<&str, &str>, &str) {
    let Some((head, body)) = file
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
    else {
        return (BTreeMap::new(), file);
    };
    let fields = head.lines().filter_map(|l| l.split_once(": "));
    (fields.collect(), body.trim_start_matches('\n'))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn skill_file(s: &Skill) -> String {
    format!(
        "---\nid: team:{}\nname: {}\ndescription: {}\nversion: {}\nenabled: {}\n\
         discoverable: {}\n---\n\n{}\n",
        s.slug,
        one_line(&s.name),
        one_line(&s.description),
        s.version,
        s.enabled,
        s.discoverable,
        s.body.trim_end()
    )
}

fn skill_json(s: &Skill) -> Value {
    json!({
        "id": format!("team:{}", s.slug), "slug": s.slug, "version": s.version, "name": s.name,
        "description": s.description, "enabled": s.enabled, "discoverable": s.discoverable,
    })
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn written(write: SkillWrite, max: usize) -> Result<Value, Failure> {
    match write {
        SkillWrite::Saved(saved) => Ok(skill_json(&saved)),
        SkillWrite::Conflict => Err(Failure::new(
            "conflict",
            "A skill with this slug exists, or the skill changed since baseVersion: read it \
             again and reapply.",
        )),
        SkillWrite::NotFound => Err(Failure::new("skill_not_found", "There is no such skill.")),
        SkillWrite::Full => Err(Failure::new(
            "skill_limit_reached",
            format!("At most {max} skills can be saved."),
        )),
    }
}

async fn create_skill(
    tools: &Tools,
    p: &PrincipalId,
    o: &Map<String, Value>,
) -> Result<Value, Failure> {
    only(o, &["name", "description", "body", "slug", "from"])?;
    let (mut name, mut description, mut body) = (
        text(o, "name", 1000)?,
        text(o, "description", 5000)?,
        text(o, "body", 200_000)?,
    );
    if let Some(from) = text(o, "from", 100)? {
        let copied = match from.strip_prefix("team:") {
            Some(slug) => skills(tools, p)
                .await?
                .into_iter()
                .find(|s| s.slug == slug)
                .map(|s| (s.name, s.description, s.body)),
            None => BUNDLED_SKILLS.iter().find_map(|file| {
                let (fields, body) = front_matter(file);
                let field = |k: &str| fields.get(k).copied().unwrap_or_default().to_string();
                (fields.get("id") == Some(&from.as_str()))
                    .then(|| (field("name"), field("description"), body.to_string()))
            }),
        };
        let Some(copied) = copied else {
            return Err(Failure::new(
                "skill_not_found",
                format!("There is no skill `{from}` to copy."),
            ));
        };
        name = name.or(Some(copied.0));
        description = description.or(Some(copied.1));
        body = body.or(Some(copied.2));
    }
    let name = name.ok_or_else(|| required("name"))?;
    let slug = match o.get("slug") {
        None | Some(Value::Null) => {
            // Lowercase words of the name, joined by hyphens.
            let lower = name.to_lowercase();
            let words = lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty());
            let mut slug = words.collect::<Vec<_>>().join("-");
            slug.truncate(64);
            slug.trim_end_matches('-').to_string()
        }
        Some(v) => v.as_str().unwrap_or_default().to_string(),
    };
    if !is_slug(&slug) {
        return Err(Failure::options(
            "Option `slug` must be lowercase words joined by hyphens, at most 64 characters \
             (give one when the name has no letters or digits).",
        ));
    }
    let skill = Skill {
        slug,
        version: 1,
        name,
        description: description.ok_or_else(|| required("description"))?,
        body: body.ok_or_else(|| required("body"))?,
        enabled: true,
        discoverable: true,
        updated_at: tools.inner.clock.now_utc(),
    };
    let max = tools.inner.max_skills;
    let write = tools.inner.skills.create_skill(p, &skill, max).await;
    written(
        write.map_err(|_| Failure::new("internal_error", "The skill could not be saved."))?,
        max,
    )
}

async fn update_skill(
    tools: &Tools,
    p: &PrincipalId,
    o: &Map<String, Value>,
) -> Result<Value, Failure> {
    only(
        o,
        &[
            "id",
            "baseVersion",
            "name",
            "description",
            "body",
            "enabled",
            "discoverable",
        ],
    )?;
    let id = text(o, "id", 100)?.ok_or_else(|| required("id"))?;
    let Some(slug) = id.strip_prefix("team:").filter(|s| is_slug(s)) else {
        return Err(Failure::options(
            "Option `id` must be team:<slug>; the skills under /library/skills/firecrawl can \
             only be copied (create with `from`).",
        ));
    };
    let base = number(o, "baseVersion", 1)?.ok_or_else(|| required("baseVersion"))?;
    let change = SkillChange {
        name: text(o, "name", 1000)?,
        description: text(o, "description", 5000)?,
        body: text(o, "body", 200_000)?,
        enabled: flag(o, "enabled")?,
        discoverable: flag(o, "discoverable")?,
    };
    if change == SkillChange::default() {
        return Err(Failure::options("Give at least one field to change."));
    }
    let now = tools.inner.clock.now_utc();
    let write = tools
        .inner
        .skills
        .update_skill(p, slug, base, &change, now)
        .await;
    written(
        write.map_err(|_| Failure::new("internal_error", "The skill could not be saved."))?,
        tools.inner.max_skills,
    )
}

/// Skill cards that share a word with `query`, by how many. A principal's own skills are
/// listed with the source `provider` and the provider `team`.
pub(crate) async fn cards(tools: &Tools, p: &PrincipalId, query: &str, limit: usize) -> Vec<Value> {
    let wanted = catalog::words(query);
    let mut all: Vec<(String, String, String, bool)> = BUNDLED_SKILLS
        .iter()
        .map(|file| {
            let (fields, _) = front_matter(file);
            let field = |k: &str| fields.get(k).copied().unwrap_or_default().to_string();
            (field("id"), field("name"), field("description"), true)
        })
        .collect();
    let team = skills(tools, p).await.unwrap_or_default();
    let listed = team.into_iter().filter(|s| s.enabled && s.discoverable);
    all.extend(listed.map(|s| (format!("team:{}", s.slug), s.name, s.description, false)));
    let mut scored: Vec<(usize, Value)> = all
        .into_iter()
        .filter_map(|(id, name, description, official)| {
            let text = catalog::words(&format!("{name} {description}"));
            let score = wanted.iter().filter(|w| text.contains(*w)).count();
            let mut card = json!({ "id": id, "name": name, "description": description,
                "source": if official { "official" } else { "provider" } });
            if !official {
                card["provider"] = json!("team");
            }
            (score > 0).then_some((score, card))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, card)| card)
        .collect()
}

// --- the library tree ---------------------------------------------------------------------------

/// The library as `p` sees it: every configured provider's contracts, the bundled skills and
/// the principal's own.
fn tree(tools: &Tools, team: &[Skill]) -> Fs {
    let mut fs = Fs::default();
    let mut categories: BTreeMap<&str, Vec<&ProviderSpec>> = BTreeMap::new();
    for provider in &tools.inner.providers {
        let p = &provider.spec;
        categories.entry(&p.category).or_default().push(p);
        let mut readme = format!(
            "# {}\n\n{}\n\nProvider: `{}`\n\n## Capabilities\n\n",
            p.name, p.description, p.id
        );
        for c in &p.capabilities {
            let dir = format!("/library/{}/{}", p.category, p.id);
            readme.push_str(&format!("- `{}` ({}.md): {}\n", c.id, c.id, c.description));
            fs.add(&format!("{dir}/{}.md", c.id), catalog::contract(p, c));
            let example = serde_json::to_string_pretty(&catalog::call_of(p, c)).unwrap_or_default();
            fs.add(
                &format!("/examples/{}/{}.json", p.id, c.id),
                format!("{example}\n"),
            );
        }
        fs.add(
            &format!("/library/{}/{}/README.md", p.category, p.id),
            readme,
        );
    }
    let mut root = String::from(
        "# Library\n\nData providers on free public APIs, and skills.\n\n\
         - `/library/<category>/<provider>/<capability>.md`: a capability's contract (options, \
         paging, response, an example call).\n\
         - `/examples/<provider>/<capability>.json`: the example call on its own.\n\
         - `/library/skills/INDEX`: written instructions for whole tasks, one per line.\n\n\
         Run a capability with alexandria_library_read: `{provider, capability, options}`.\n\n\
         ## Categories\n\n",
    );
    for (category, providers) in &categories {
        let names: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        root.push_str(&format!("- `{category}/`: {}\n", names.join(", ")));
        let mut readme = format!("# {category}\n\n");
        for p in providers {
            readme.push_str(&format!("- `{}/`: {}. {}\n", p.id, p.name, p.description));
        }
        fs.add(&format!("/library/{category}/README.md"), readme);
    }
    fs.add("/library/README.md", root);

    let mut index = String::new();
    for file in BUNDLED_SKILLS {
        let (fields, _) = front_matter(file);
        let field = |k: &str| fields.get(k).copied().unwrap_or_default();
        let path = format!("/library/skills/firecrawl/{}/SKILL.md", field("id"));
        index.push_str(&format!(
            "{path}\t{}: {}\n",
            field("name"),
            field("description")
        ));
        fs.add(&path, (*file).to_string());
    }
    for s in team {
        let path = format!("/library/skills/team/{}/SKILL.md", s.slug);
        if s.enabled && s.discoverable {
            index.push_str(&format!(
                "{path}\t{}: {}\n",
                one_line(&s.name),
                one_line(&s.description)
            ));
        }
        fs.add(&path, skill_file(s));
    }
    fs.add("/library/skills/INDEX", index);
    fs
}
