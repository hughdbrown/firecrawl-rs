//! The pinned tool list, what each tool needs, and argument/result conformance.

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::args::{normalize, with_scheme};
use super::{ToolError, ToolOutput};
use crate::api::{ApiBackend, ApiFailure, ApiRequest};

/// Names, hints and schemas as `firecrawl-mcp` 3.41.0 lists them (MIT, see `contract/`).
const PINNED: &str = include_str!("../../contract/firecrawl-mcp-3.41.0.json");

/// How to find out whether a tool's endpoint exists.
#[derive(Debug, Clone, Copy)]
pub enum Probe {
    /// `OPTIONS` on this path answers 501 when nothing serves it.
    Route(&'static str),
    /// A provider capability behind `POST /v2/scrape`.
    Capability(&'static str),
}

/// One tool.
#[derive(Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    title: &'static str,
    description: &'static str,
    probe: Probe,
    /// Unknown arguments are an error rather than ignored, as in the pinned tool.
    strict: bool,
    annotations: Value,
    /// The advertised schema, byte for byte the pinned one.
    pub input: Value,
    pub output: Value,
    /// What is accepted: the advertised schema plus the pinned tool's unlisted arguments.
    accepted: Value,
}

struct Entry(&'static str, &'static str, Probe, bool, &'static str);

const NIL: &str = "00000000-0000-0000-0000-000000000000";

use Probe::{Capability, Route};

/// Pinned order. `(name, title, probe, strict, description)`.
const ENTRIES: &[Entry] = &[
    Entry(
        "firecrawl_scrape",
        "Scrape a page",
        Route("/v2/scrape"),
        false,
        "Fetch one URL and return its content: clean Markdown by default, or HTML, links, images, \
         a screenshot, branding data, a summary or an answer to a question about the page. PDFs \
         and office documents are converted too. Pages that need JavaScript are rendered in a \
         browser when one is available. The scheme may be omitted. Use firecrawl_map to find URLs \
         on a site and firecrawl_crawl to read many pages.\n\nResults may come from a local cache; \
         set `maxAge: 0` for a live fetch. Browser `actions` act on the live page. \
         `metadata.statusCode` is the page's own HTTP status: a 404 page is a successful scrape of \
         an error page. `metadata.scrapeId` identifies the result for firecrawl_interact.",
    ),
    Entry(
        "firecrawl_map",
        "List a site's URLs",
        Route("/v2/map"),
        false,
        "List the URLs of a website without fetching each page: from its sitemaps, its links and \
         earlier scrapes. `search` ranks and narrows the list. Use it to find the right page, then \
         read that page with firecrawl_scrape.",
    ),
    Entry(
        "firecrawl_search",
        "Search the web",
        Route("/v2/search"),
        false,
        "Search the web through the configured local search engine. Returns ranked results (title, \
         URL, description), grouped by source. Operators such as quoted phrases, `-term`, \
         `site:host`, `inurl:` and `intitle:` work where the engine supports them. \
         `includeDomains` and `excludeDomains` are mutually exclusive. `scrapeOptions` also fetches \
         every result page: leave it unset unless you need the full text of a few results. \
         Categories `developer` and `gov` search those indexes.",
    ),
    Entry(
        "alexandria_library_search",
        "Search the provider library",
        Capability("library"),
        false,
        "Explore the local library of data providers as a read-only filesystem with shell commands \
         (ls, cat, grep, head, find, ...). /library/<category>/<provider>/<capability>.md holds a \
         capability's contract, and /library/skills holds written instructions for tasks. Run a \
         capability with alexandria_library_read. Nothing is executed and no network is used.",
    ),
    Entry(
        "alexandria_library_read",
        "Run provider capabilities",
        Capability("library"),
        true,
        "Run one to ten capabilities of the bundled data providers and return their records, in \
         order. Each call is {provider, capability, options}, with options as its contract in \
         alexandria_library_search declares. One call can fail while the others succeed.",
    ),
    Entry(
        "firecrawl_save_skill",
        "Save a skill",
        Capability("create-skill"),
        true,
        "Create or change one of the user's saved skills (written instructions an agent follows). \
         Without `id` it creates one from name, description and body, or copies one with `from`. \
         With `id` (team:<slug>) and `baseVersion` it changes that skill; a skill changed since is \
         refused. Save only what the user asked for.",
    ),
    Entry(
        "firecrawl_search_feedback",
        "Rate a search",
        Route("/v2/search/00000000-0000-0000-0000-000000000000/feedback"),
        false,
        "Record feedback about an earlier firecrawl_search by its `searchId`. Mark useful results in \
         `valuableResults` as {source, position} copied from the results; use `valuableSources` only \
         for useful URLs that were not returned. Stored locally.",
    ),
    Entry(
        "firecrawl_feedback",
        "Rate a job",
        Route("/v2/feedback"),
        false,
        "Record feedback about a finished search, scrape, parse or map job: endpoint, job ID, rating \
         and short issue codes. Leave out page content. Stored locally.",
    ),
    Entry(
        "firecrawl_crawl",
        "Crawl a site",
        Route("/v2/crawl"),
        false,
        "Crawl a website from a URL, wait until the crawl ends, and return its status and every page. \
         Bound it with `limit`, `maxDiscoveryDepth`, `includePaths`/`excludePaths`, sitemap, \
         subdomain and external-link options. Results can be large: set a small `limit` unless the \
         whole site is needed. robots.txt is obeyed. Cancelling the call cancels the crawl.",
    ),
    Entry(
        "firecrawl_check_crawl_status",
        "Crawl status",
        Route("/v2/crawl/00000000-0000-0000-0000-000000000000"),
        false,
        "Read the status and the pages so far of a crawl by its ID. Does not change the crawl.",
    ),
    Entry(
        "firecrawl_agent",
        "Start a research agent",
        Route("/v2/agent"),
        false,
        "Start web research that returns structured data when the URLs are not known or the answer \
         spans several sites. Describe the fields in `prompt`, optionally with a JSON `schema` and \
         seed `urls`; `maxCredits` caps the work and `strictConstrainToURLs` keeps it to the given \
         URLs. Returns a job ID at once: read it with firecrawl_agent_status. Needs a configured \
         LLM. `threadId` continues an earlier run.",
    ),
    Entry(
        "firecrawl_agent_status",
        "Agent status",
        Route("/v2/agent/00000000-0000-0000-0000-000000000000"),
        false,
        "Read the progress or the result of a firecrawl_agent job. While it says `processing`, check \
         again after 15 to 30 seconds.",
    ),
    Entry(
        "firecrawl_interact",
        "Interact with a page",
        Route("/v2/scrape/00000000-0000-0000-0000-000000000000/interact"),
        false,
        "Drive a live browser page: give `url` for a new page or `scrapeId` to continue one, and \
         either a natural-language `prompt` or `code` (bash, python or node). The browser is \
         isolated and has none of the user's cookies. Actions happen on the live site, so a \
         submitted form is really submitted. Stop the session with firecrawl_interact_stop.",
    ),
    Entry(
        "firecrawl_interact_stop",
        "Stop interacting",
        Route("/v2/scrape/00000000-0000-0000-0000-000000000000/interact"),
        false,
        "End the browser session of a `scrapeId` and release its resources.",
    ),
    Entry(
        "firecrawl_parse",
        "Parse a local file",
        Route("/v2/parse"),
        false,
        "Convert one local document (HTML, PDF, Word, RTF, OpenDocument, spreadsheet) to Markdown, \
         HTML, links, a summary, an answer or JSON. `filePath` is read on this machine. For a \
         document on the web use firecrawl_scrape.",
    ),
    Entry(
        "firecrawl_monitor_create",
        "Create a monitor",
        Route("/v2/monitor"),
        false,
        "Create a monitor that checks pages or searches on a schedule and reports changes. Simple \
         form: `page`/`pages` or `queries`, plus a plain-language `goal`. `body` takes the full \
         request. Checks run only while a ferrocrawl server is running.",
    ),
    Entry(
        "firecrawl_monitor_list",
        "List monitors",
        Route("/v2/monitor"),
        false,
        "List monitors, one page at a time.",
    ),
    Entry(
        "firecrawl_monitor_get",
        "Get a monitor",
        Route("/v2/monitor/00000000-0000-0000-0000-000000000000"),
        false,
        "Read one monitor's configuration and state.",
    ),
    Entry(
        "firecrawl_monitor_update",
        "Change a monitor",
        Route("/v2/monitor/00000000-0000-0000-0000-000000000000"),
        false,
        "Change a monitor: pause or resume it with `status`, reschedule it with `scheduleText` or \
         `cron` (plus `timezone`), or patch other fields with `body`. At least one change is needed.",
    ),
    Entry(
        "firecrawl_monitor_delete",
        "Delete a monitor",
        Route("/v2/monitor/00000000-0000-0000-0000-000000000000"),
        false,
        "Delete a monitor and its schedule. This can't be undone.",
    ),
    Entry(
        "firecrawl_monitor_run",
        "Run a monitor now",
        Route("/v2/monitor/00000000-0000-0000-0000-000000000000/run"),
        false,
        "Queue a check of a monitor outside its schedule.",
    ),
    Entry(
        "firecrawl_monitor_checks",
        "List checks",
        Route("/v2/monitor/00000000-0000-0000-0000-000000000000/checks"),
        false,
        "List a monitor's past checks, optionally by status.",
    ),
    Entry(
        "firecrawl_monitor_check",
        "Get a check",
        Route(
            "/v2/monitor/00000000-0000-0000-0000-000000000000/checks/00000000-0000-0000-0000-000000000000",
        ),
        false,
        "Read one check with its per-page results (same, new, changed, removed or error) and diffs.",
    ),
    Entry(
        "firecrawl_research_search_papers",
        "Search papers",
        Route("/v2/search/research/papers"),
        false,
        "Search scientific papers (metadata and abstracts) through free public indexes. Author, \
         category, date and sort options narrow the result. Try several phrasings of a question.",
    ),
    Entry(
        "firecrawl_research_inspect_paper",
        "Inspect a paper",
        Route("/v2/search/research/papers/x"),
        false,
        "Read the metadata of one paper by its ID (arXiv, PMC, PMID or DOI).",
    ),
    Entry(
        "firecrawl_research_related_papers",
        "Related papers",
        Route("/v2/search/research/papers/x/similar"),
        false,
        "Find papers related to one to ten seed papers through citations: `similar`, `citers` or \
         `references`, ranked by `intent`.",
    ),
    Entry(
        "firecrawl_research_read_paper",
        "Read a paper",
        Route("/v2/search/research/papers/x"),
        false,
        "Return the passages of one paper's open-access full text that answer a question, or say \
         that there is no full text.",
    ),
    Entry(
        "firecrawl_research_lookup_protein",
        "Look up a protein",
        Route("/v2/search/research/proteins"),
        true,
        "Look up one protein in UniProtKB/Swiss-Prot: subcellular location, function and GO terms, \
         each with its evidence. Only statements labelled \"Experimental\" are measurements; report \
         the label with the statement. `organism` defaults to human.",
    ),
    Entry(
        "firecrawl_developer_search",
        "Search developer sources",
        Route("/v2/search/developer"),
        false,
        "Search public repositories, issues, pull requests, READMEs and documentation for a \
         programming question. Returns ranked passages with their source.",
    ),
    Entry(
        "firecrawl_gov_search",
        "Search government sources",
        Route("/v2/search/gov"),
        true,
        "Search US statutes, regulations, court opinions and other government publications. Check \
         issuer, jurisdiction, date and version before citing a result as current law; no result \
         does not mean that no law exists.",
    ),
    Entry(
        "people_company_search",
        "Find people or companies",
        Capability("search/auto"),
        true,
        "Find people or companies by filters, using public web sources (emulated: coverage is far \
         smaller than a commercial database). For someone you can already name, use \
         people_company_enrich. Set `entity` and `filters`.",
    ),
    Entry(
        "people_company_enrich",
        "Look up people or companies",
        Capability("enrich/auto"),
        true,
        "Look up named people or companies in public web sources (emulated: coverage is far smaller \
         than a commercial database). Up to ten records per call.",
    ),
    Entry(
        "jobs_search",
        "Search job postings",
        Capability("jobs/auto"),
        true,
        "Find job postings by role and place, read a posting by `url`, or list a company's open roles, \
         using public web sources (emulated).",
    ),
    Entry(
        "firecrawl_credit_usage",
        "Usage",
        Route("/v2/team/credit-usage"),
        false,
        "Report local compute units used. Nothing is billed: ferrocrawl has no paid credits. \
         `view: \"historical\"` returns usage by period.",
    ),
];

static TOOLS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
    let pinned: Value = serde_json::from_str(PINNED).unwrap_or(Value::Null);
    let find = |name: &str| {
        pinned["tools"]
            .as_array()?
            .iter()
            .find(|t| t["name"] == name)
    };
    ENTRIES
        .iter()
        .filter_map(|Entry(name, title, probe, strict, description)| {
            let tool = find(name)?;
            let input = tool["inputSchema"].clone();
            Some(ToolSpec {
                name,
                title,
                description,
                probe: *probe,
                strict: *strict,
                annotations: tool["annotations"].clone(),
                accepted: accepted(name, &input),
                input,
                output: tool["outputSchema"].clone(),
            })
        })
        .collect()
});

static FIND_TOOLS: LazyLock<ToolSpec> = LazyLock::new(|| ToolSpec {
    name: "firecrawl_find_tools",
    title: "",
    description: "",
    probe: Capability("find-tools"),
    strict: false,
    annotations: Value::Null,
    input: json!({ "type": "object" }),
    output: json!({ "type": "object" }),
    accepted: json!({ "type": "object" }),
});

/// The listed tools, in the pinned order.
#[must_use]
pub fn pinned_tools() -> &'static [ToolSpec] {
    &TOOLS
}

/// A listed tool, or one of the pinned server's unlisted ones.
pub(super) fn find(name: &str) -> Option<&'static ToolSpec> {
    TOOLS
        .iter()
        .chain(std::iter::once(&*FIND_TOOLS))
        .find(|s| s.name == name)
}

/// The pinned scrape tool accepts more than it lists: structured extraction and the older form of
/// provider calls.
fn accepted(name: &str, input: &Value) -> Value {
    let mut schema = input.clone();
    match name {
        "firecrawl_scrape" => {
            if let Some(Value::Array(formats)) =
                schema.pointer_mut("/properties/formats/items/enum")
            {
                formats.push(json!("json"));
            }
            if let Some(Value::Object(properties)) = schema.get_mut("properties") {
                properties.insert(
                    "jsonOptions".into(),
                    json!({"type": "object", "additionalProperties": false, "properties": {
                        "prompt": {"type": "string"}, "schema": {"type": "object"}}}),
                );
                properties.insert("alexandria".into(), json!({}));
                properties.insert("requestId".into(), json!({"type": "string"}));
            }
            if let Some(map) = schema.as_object_mut() {
                map.remove("required");
            }
        }
        // Wrapping a single call object happens before validation (see `exec`).
        "alexandria_library_read" => {}
        _ => {}
    }
    schema
}

/// Fields that hold a URL whose scheme may be missing.
fn url_fields(name: &str) -> &'static [&'static str] {
    match name {
        "firecrawl_scrape" | "firecrawl_map" | "firecrawl_interact" | "firecrawl_crawl" => &["url"],
        "firecrawl_agent" => &["urls"],
        "jobs_search" => &["url", "urls"],
        _ => &[],
    }
}

/// `alexandria_library_read` also takes one call object, or the call's own fields.
fn wrap_calls(map: &mut Map<String, Value>) {
    for key in ["toolDetail", "domainTools"] {
        map.remove(key);
    }
    if !map.contains_key("calls") {
        if let Some(calls) = map.remove("alexandria") {
            map.insert("calls".into(), calls);
        } else if map.contains_key("provider") {
            let call: Map<String, Value> = ["provider", "capability", "version", "options"]
                .iter()
                .filter_map(|key| Some(((*key).to_string(), map.remove(*key)?)))
                .collect();
            map.insert("calls".into(), json!([call]));
        }
    }
}

impl ToolSpec {
    /// The `tools/list` entry.
    pub(super) fn listing(&self, prefix: &str) -> Value {
        json!({
            "name": format!("{prefix}{}", self.name),
            "title": self.title,
            "description": self.description,
            "inputSchema": self.input,
            "outputSchema": self.output,
            "annotations": self.annotations,
        })
    }

    /// Repair and validate arguments.
    pub(super) fn accept(&self, arguments: Value) -> Result<Map<String, Value>, ToolError> {
        let mut value = match arguments {
            Value::Null => json!({}),
            other => other,
        };
        if let Value::Object(map) = &mut value
            && self.name == "alexandria_library_read"
        {
            wrap_calls(map);
        }
        if matches!(self.name, "firecrawl_search" | "firecrawl_crawl")
            && value.pointer("/scrapeOptions/zeroDataRetention") == Some(&Value::Bool(true))
        {
            // Dropping it silently would break a privacy promise.
            let instead = if self.name == "firecrawl_crawl" {
                "Set zeroDataRetention at the top level instead."
            } else {
                "Set enterprise: [\"zdr\"] instead."
            };
            return Err(ToolError::invalid(format!(
                "scrapeOptions.zeroDataRetention is not supported. {instead}"
            )));
        }
        normalize(&self.accepted, &mut value, !self.strict);
        for field in url_fields(self.name) {
            match value.get_mut(*field) {
                Some(Value::String(url)) => *url = with_scheme(url),
                Some(Value::Array(urls)) => {
                    for url in urls {
                        if let Value::String(url) = url {
                            *url = with_scheme(url);
                        }
                    }
                }
                _ => {}
            }
        }
        let problems = match jsonschema::validator_for(&self.accepted) {
            Ok(validator) => validator
                .iter_errors(&value)
                .take(5)
                .map(|e| {
                    let at = e.instance_path().to_string();
                    if at.is_empty() {
                        e.to_string()
                    } else {
                        format!("{at}: {e}")
                    }
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::error!(tool = self.name, "unusable input schema: {e}");
                Vec::new()
            }
        };
        if !problems.is_empty() {
            return Err(ToolError::invalid(format!(
                "Invalid arguments for {}: {}",
                self.name,
                problems.join("; ")
            )));
        }
        match value {
            Value::Object(map) => Ok(map),
            _ => Err(ToolError::invalid("arguments must be an object")),
        }
    }

    /// Fit structured content to the advertised output schema: clients validate it and would
    /// otherwise discard the whole result. The text always carries the full answer.
    pub(super) fn conform(&self, mut output: ToolOutput) -> ToolOutput {
        if output.is_error {
            return output;
        }
        let Some(properties) = self.output.get("properties").and_then(Value::as_object) else {
            return output;
        };
        let closed = self.output.get("additionalProperties") == Some(&Value::Bool(false));
        let mut fitted = match output.structured.take() {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        fitted.retain(|key, value| match properties.get(key) {
            Some(schema) => jsonschema::is_valid(schema, value),
            None => !closed,
        });
        for key in required(&self.output) {
            if !fitted.contains_key(key) {
                let empty = match properties[key].get("type").and_then(Value::as_str) {
                    Some("array") => json!([]),
                    Some("number" | "integer") => json!(0),
                    _ => Value::Null,
                };
                fitted.insert(key.to_string(), empty);
            }
        }
        output.structured = Some(Value::Object(fitted));
        output
    }
}

fn required(schema: &Value) -> HashSet<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Answer for a tool the pinned server keeps only to say that it is gone.
pub(super) fn deprecated(name: &str) -> Option<ToolOutput> {
    let (replacement, message) = match name {
        "firecrawl_extract" => (
            "firecrawl_scrape",
            "firecrawl_extract is deprecated. Call firecrawl_scrape once per known URL and extract \
             the fields yourself, or use firecrawl_agent when the URLs are not known.",
        ),
        "firecrawl_research_search_github" => (
            "firecrawl_developer_search",
            "firecrawl_research_search_github is deprecated. Use firecrawl_developer_search.",
        ),
        _ => return None,
    };
    Some(ToolOutput {
        text: message.into(),
        structured: Some(json!({
            "code": "DEPRECATED_TOOL", "message": message, "replacement": {"name": replacement},
        })),
        is_error: true,
        images: Vec::new(),
    })
}

/// Whether a tool's endpoint is served. Only an explicit "not implemented" counts as no.
pub(super) async fn probe(
    spec: &ToolSpec,
    backend: &dyn ApiBackend,
    bearer: Option<&str>,
) -> Result<(&'static str, bool), ApiFailure> {
    let available = match spec.probe {
        Route(path) => {
            let path = path.replace("{id}", NIL);
            let response = backend
                .send(ApiRequest::options(path).as_caller(bearer))
                .await?;
            response.status != 501
        }
        Capability(capability) => {
            // No options: a capability that exists refuses the call before doing anything, and
            // the library just lists its root.
            let options = if capability == "library" {
                json!({ "command": "ls /library" })
            } else {
                json!({})
            };
            let body = json!({ "alexandria": {
                "provider": "firecrawl", "capability": capability, "options": options } });
            let response = backend
                .send(ApiRequest::post("/v2/scrape", &body).as_caller(bearer))
                .await?;
            let value = response.value();
            match response.into_result() {
                Err(e) if e.is_not_implemented() => false,
                _ => !unknown_capability(&value),
            }
        }
    };
    Ok((spec.name, available))
}

fn unknown_capability(response: &Value) -> bool {
    let code = response
        .pointer("/data/alexandria/0/error/code")
        .or_else(|| response.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    matches!(
        code.to_ascii_lowercase().as_str(),
        "unknown_capability" | "unknown_provider" | "capability_not_found" | "not_found"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pinned_tool_is_served_in_order_with_its_exact_schemas() {
        let pinned: Value = serde_json::from_str(PINNED).unwrap();
        let pinned = pinned["tools"].as_array().unwrap();
        assert_eq!(pinned.len(), 34);
        let served: Vec<Value> = pinned_tools().iter().map(|t| t.listing("")).collect();
        assert_eq!(served.len(), pinned.len());
        for (ours, theirs) in served.iter().zip(pinned) {
            assert_eq!(ours["name"], theirs["name"]);
            assert_eq!(
                ours["inputSchema"], theirs["inputSchema"],
                "{}",
                ours["name"]
            );
            assert_eq!(ours["outputSchema"], theirs["outputSchema"]);
            assert_eq!(ours["annotations"], theirs["annotations"]);
            assert!(!ours["description"].as_str().unwrap().is_empty());
        }
        for name in ["firecrawl_batch_scrape", "firecrawl_extract"] {
            assert!(
                !served.iter().any(|t| t["name"] == name),
                "{name} isn't pinned"
            );
        }
    }

    #[test]
    fn every_pinned_schema_compiles() {
        for tool in pinned_tools() {
            for schema in [&tool.accepted, &tool.output] {
                assert!(jsonschema::validator_for(schema).is_ok(), "{}", tool.name);
            }
        }
    }

    fn refused(tool: &str, args: Value) -> String {
        match find(tool).unwrap().accept(args) {
            Err(ToolError::Refused { message, .. }) => message,
            other => format!("accepted: {other:?}"),
        }
    }

    #[test]
    fn arguments_are_validated_after_repair() {
        let ok = find("firecrawl_map")
            .unwrap()
            .accept(json!({"url": "example.com", "limit": "5", "bogus": true}))
            .unwrap();
        assert_eq!(
            Value::Object(ok),
            json!({"url": "https://example.com", "limit": 5})
        );
        assert!(refused("firecrawl_map", json!({})).contains("url"));
        assert!(
            refused("firecrawl_map", json!({"url": "x.test", "sitemap": "no"}))
                .contains("/sitemap")
        );
        assert!(
            refused("firecrawl_gov_search", json!({"query": "q", "bogus": 1})).contains("bogus")
        );
        assert!(refused("firecrawl_map", json!([1])).contains("object"));
        assert!(
            refused(
                "firecrawl_crawl",
                json!({"url": "x.test", "scrapeOptions": {"zeroDataRetention": true}})
            )
            .contains("top level")
        );
    }

    #[test]
    fn unlisted_scrape_arguments_still_work() {
        let args = find("firecrawl_scrape")
            .unwrap()
            .accept(json!({"url": "x.test", "formats": [{"type": "json", "prompt": "p"}]}))
            .unwrap();
        assert_eq!(args["formats"], json!(["json"]));
        assert_eq!(args["jsonOptions"], json!({"prompt": "p"}));
    }

    #[test]
    fn a_single_library_call_is_wrapped() {
        for args in [
            json!({"provider": "npm", "capability": "package", "options": {"name": "x"}}),
            json!({"calls": {"provider": "npm", "capability": "package", "options": {"name": "x"}}}),
            json!({"alexandria": {"provider": "npm", "capability": "package", "options": {"name": "x"}}, "toolDetail": "full"}),
        ] {
            let got = find("alexandria_library_read")
                .unwrap()
                .accept(args)
                .unwrap();
            assert_eq!(
                got["calls"],
                json!([{"provider": "npm", "capability": "package", "options": {"name": "x"}}])
            );
        }
    }

    #[test]
    fn structured_content_always_fits_the_advertised_schema() {
        let spec = find("firecrawl_crawl").unwrap();
        let out = spec.conform(ToolOutput::json(json!({
            "id": "a", "status": 5, "data": [], "surprise": 1
        })));
        assert_eq!(out.structured, Some(json!({"id": "a", "data": []})));
        assert!(out.text.contains("surprise"));
        let spec = find("firecrawl_research_related_papers").unwrap();
        let out = spec.conform(ToolOutput::json(json!({})));
        assert_eq!(out.structured, Some(json!({"results": [], "poolSize": 0})));
        assert!(jsonschema::is_valid(&spec.output, &out.structured.unwrap()));
    }
}
