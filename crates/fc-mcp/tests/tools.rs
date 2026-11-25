//! Every tool: the exact REST request it sends and the result it returns.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::sync::Arc;

use common::{Client, Fake, settings};
use fc_mcp::tools::pinned_tools;
use serde_json::{Value, json};

/// Call `tool` against `endpoint` answering `answer`; return the request body and the result.
async fn run(endpoint: &str, answer: Value, tool: &str, args: Value) -> (Value, Value) {
    let fake = Arc::new(Fake::default());
    fake.on(endpoint, 200, answer);
    let mut client = Client::start(&fake, settings());
    let result = client.tool(tool, args).await;
    let body = fake.last(endpoint).body;
    (body, result)
}

/// Like [`run`], for a call without a body: `endpoint` is the exact method, path and query.
async fn get(endpoint: &str, answer: Value, tool: &str, args: Value) -> Value {
    let (body, result) = run(endpoint, answer, tool, args).await;
    assert_eq!(body, Value::Null, "{tool} sent a body");
    fits(tool, &result);
    result
}

/// The structured content fits the pinned output schema, as clients check.
fn fits(tool: &str, result: &Value) {
    assert_eq!(result["isError"], false, "{tool}: {result}");
    let spec = pinned_tools().iter().find(|t| t.name == tool).unwrap();
    let content = &result["structuredContent"];
    let errors: Vec<String> = jsonschema::validator_for(&spec.output)
        .unwrap()
        .iter_errors(content)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{tool}: {errors:?} in {content}");
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

#[tokio::test]
async fn scrape_returns_the_document() {
    let (body, result) = run(
        "POST /v2/scrape",
        json!({"success": true, "data": {"markdown": "# Hi", "metadata": {"statusCode": 200}, "x-extra": 1}}),
        "firecrawl_scrape",
        json!({"url": "example.com", "formats": ["markdown"], "onlyMainContent": true, "maxAge": 0}),
    )
    .await;
    fits("firecrawl_scrape", &result);
    assert_eq!(
        body,
        json!({"url": "https://example.com", "formats": ["markdown"], "onlyMainContent": true, "maxAge": 0})
    );
    assert_eq!(result["structuredContent"]["markdown"], "# Hi");
    assert!(
        text(&result).contains("x-extra"),
        "the text carries everything"
    );
}

#[tokio::test]
async fn scrape_attaches_a_local_screenshot() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("shot.png");
    std::fs::write(&file, b"\x89PNG").unwrap();
    let url = url::Url::from_file_path(&file).unwrap().to_string();
    let answer = json!({"success": true, "data": {"screenshot": url}});
    let (_, result) = run(
        "POST /v2/scrape",
        answer.clone(),
        "firecrawl_scrape",
        json!({"url": "x.test", "formats": ["screenshot"]}),
    )
    .await;
    assert_eq!(result["content"][1]["type"], "image");
    assert_eq!(result["content"][1]["mimeType"], "image/png");
    // Over a network transport no local file is ever read.
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/scrape", 200, answer);
    let mut remote = settings();
    remote.tools.local_files = false;
    let mut client = Client::start(&fake, remote);
    let result = client
        .tool("firecrawl_scrape", json!({"url": "x.test"}))
        .await;
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn api_errors_become_tool_errors() {
    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/scrape",
        403,
        json!({"success": false, "code": "ROBOTS_BLOCKED", "error": "robots.txt disallows it"}),
    );
    let mut client = Client::start(&fake, settings());
    let result = client
        .tool("firecrawl_scrape", json!({"url": "x.test"}))
        .await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("[ROBOTS_BLOCKED] robots.txt disallows it"));
    assert_eq!(
        result["structuredContent"]["error"],
        json!({"code": "ROBOTS_BLOCKED", "status": 403, "message": "robots.txt disallows it", "retryable": false})
    );
    let result = client.tool("firecrawl_scrape", json!({})).await;
    assert_eq!(text(&result), "Provide a url");
}

#[tokio::test]
async fn map_search_and_status() {
    let (body, result) = run(
        "POST /v2/map",
        json!({"success": true, "links": [{"url": "https://x.test/a"}]}),
        "firecrawl_map",
        json!({"url": "x.test", "search": "a", "limit": 5, "includeSubdomains": false}),
    )
    .await;
    fits("firecrawl_map", &result);
    assert_eq!(
        body,
        json!({"url": "https://x.test", "search": "a", "limit": 5, "includeSubdomains": false})
    );

    let (body, result) = run(
        "POST /v2/search",
        json!({"success": true, "id": "s", "data": {"web": [{"url": "a"}, {"url": "b"}], "news": [{"url": "c"}]}}),
        "firecrawl_search",
        json!({"query": "q", "sources": ["web", {"type": "news"}], "scrapeOptions": {"formats": [{"type": "json", "prompt": "p"}]}}),
    )
    .await;
    fits("firecrawl_search", &result);
    assert_eq!(
        body,
        json!({"query": "q", "sources": [{"type": "web"}, {"type": "news"}],
               "scrapeOptions": {"formats": [{"type": "json", "prompt": "p"}]}})
    );
    let data = &result["structuredContent"]["data"];
    assert_eq!(
        data["web"][1],
        json!({"url": "b", "source": "web", "position": 2})
    );
    assert_eq!(data["news"][0]["position"], 1);

    let (body, _) = run(
        "POST /v2/search",
        json!({"success": true, "data": {}}),
        "firecrawl_search",
        json!({"query": "q", "sources": ["web", "alexandria"]}),
    )
    .await;
    assert_eq!(
        (&body["domainTools"], &body["toolDetail"]),
        (&json!(true), &json!("compact"))
    );

    let result = get(
        "GET /v2/crawl/abc",
        json!({"success": true, "status": "scraping", "completed": 1, "total": 2, "data": [{"markdown": "x"}]}),
        "firecrawl_check_crawl_status",
        json!({"id": "abc"}),
    )
    .await;
    assert_eq!(
        result["structuredContent"]["data"],
        json!([{"markdown": "x"}])
    );
}

#[tokio::test]
async fn contradictory_arguments_are_refused_before_any_request() {
    let fake = Arc::new(Fake::default());
    let mut client = Client::start(&fake, settings());
    for (tool, args) in [
        (
            "firecrawl_search",
            json!({"query": "q", "includeDomains": ["a.test"], "excludeDomains": ["b.test"]}),
        ),
        (
            "firecrawl_search",
            json!({"query": "q", "categories": ["gov", "pdf"]}),
        ),
        (
            "firecrawl_search",
            json!({"query": "q", "scrapeOptions": {"zeroDataRetention": true}}),
        ),
        ("firecrawl_interact", json!({"prompt": "p"})),
        (
            "firecrawl_interact",
            json!({"url": "x.test", "scrapeId": "a", "prompt": "p"}),
        ),
        ("firecrawl_interact", json!({"scrapeId": "a"})),
        (
            "firecrawl_interact",
            json!({"scrapeId": "a", "prompt": "p", "scrapeOptions": {"mobile": true}}),
        ),
        (
            "firecrawl_agent",
            json!({"prompt": "p", "threadId": "0197a000-0000-7000-8000-000000000000", "zeroDataRetention": true}),
        ),
        ("firecrawl_check_crawl_status", json!({"id": ".."})),
        ("firecrawl_monitor_get", json!({"id": ""})),
        (
            "firecrawl_feedback",
            json!({"endpoint": "scrape", "rating": "good"}),
        ),
        (
            "firecrawl_credit_usage",
            json!({"view": "current", "bin": "day"}),
        ),
        (
            "firecrawl_credit_usage",
            json!({"byApiKey": true, "byEndpoint": true}),
        ),
        ("firecrawl_save_skill", json!({"name": "n"})),
        ("firecrawl_save_skill", json!({"id": "team:a", "name": "n"})),
        (
            "alexandria_library_read",
            json!({"calls": [{"provider": "p", "capability": "terms/accept"}]}),
        ),
        (
            "firecrawl_parse",
            json!({"filePath": "/nonexistent/file.pdf"}),
        ),
    ] {
        let result = client.tool(tool, args.clone()).await;
        assert_eq!(result["isError"], true, "{tool} {args}");
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[tokio::test]
async fn agent_and_interact() {
    let (body, result) = run(
        "POST /v2/agent",
        json!({"success": true, "id": "a1"}),
        "firecrawl_agent",
        json!({"prompt": "p", "urls": ["x.test"], "schema": {"type": "object"}, "maxCredits": 5}),
    )
    .await;
    fits("firecrawl_agent", &result);
    assert_eq!(
        body,
        json!({"prompt": "p", "urls": ["https://x.test"], "schema": {"type": "object"}, "maxCredits": 5})
    );
    let result = get(
        "GET /v2/agent/a1",
        json!({"success": true, "status": "completed", "data": {"x": 1}}),
        "firecrawl_agent_status",
        json!({"id": "a1"}),
    )
    .await;
    assert_eq!(result["structuredContent"]["status"], "completed");

    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/scrape",
        200,
        json!({"success": true, "data": {"metadata": {"scrapeId": "s1"}}}),
    );
    fake.on(
        "POST /v2/scrape/s1/interact",
        200,
        json!({"success": true, "output": "done", "cdpUrl": "ws://secret"}),
    );
    fake.on(
        "DELETE /v2/scrape/s1/interact",
        200,
        json!({"success": true}),
    );
    let mut client = Client::start(&fake, settings());
    let result = client
        .tool(
            "firecrawl_interact",
            json!({"url": "x.test", "prompt": "click", "scrapeOptions": {"mobile": true}}),
        )
        .await;
    fits("firecrawl_interact", &result);
    assert!(
        !result.to_string().contains("secret"),
        "the CDP URL stays out of the model's context"
    );
    assert_eq!(result["structuredContent"]["scrapeId"], "s1");
    assert_eq!(
        fake.last("POST /v2/scrape").body,
        json!({"mobile": true, "url": "https://x.test"})
    );
    assert_eq!(
        fake.last("POST /v2/scrape/s1/interact").body,
        json!({"prompt": "click"})
    );
    let result = client
        .tool(
            "firecrawl_interact",
            json!({"scrapeId": "s1", "code": "1", "language": "node", "timeout": 5}),
        )
        .await;
    fits("firecrawl_interact", &result);
    assert_eq!(
        fake.last("POST /v2/scrape/s1/interact").body,
        json!({"code": "1", "language": "node", "timeout": 5})
    );
    let result = client
        .tool("firecrawl_interact_stop", json!({"scrapeId": "s1"}))
        .await;
    fits("firecrawl_interact_stop", &result);
}

#[tokio::test]
async fn parse_uploads_the_file_and_is_local_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("doc.html");
    std::fs::write(&file, "<h1>Doc</h1>").unwrap();
    let args = json!({"filePath": file.to_str().unwrap(), "formats": ["markdown"], "pdfOptions": {"maxPages": 2}});
    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/parse",
        200,
        json!({"success": true, "data": {"markdown": "# Doc"}}),
    );
    let mut client = Client::start(&fake, settings());
    let result = client.tool("firecrawl_parse", args.clone()).await;
    fits("firecrawl_parse", &result);
    assert!(text(&result).contains("# Doc"));

    let mut remote = settings();
    remote.tools.local_files = false;
    remote.tools.hide_unavailable = false;
    let mut client = Client::start(&fake, remote);
    let before = fake.calls().len();
    let result = client.tool("firecrawl_parse", args).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("stdio"));
    assert_eq!(fake.calls().len(), before);
    let list = client.request(1, "tools/list", json!({})).await;
    assert!(!list.to_string().contains("\"firecrawl_parse\""));
}

#[tokio::test]
async fn monitors() {
    let (body, result) = run(
        "POST /v2/monitor",
        json!({"success": true, "data": {"id": "m"}}),
        "firecrawl_monitor_create",
        json!({"page": "https://x.test", "goal": "g"}),
    )
    .await;
    fits("firecrawl_monitor_create", &result);
    assert_eq!(body["goal"], "g");
    for (endpoint, tool, args) in [
        (
            "GET /v2/monitor?limit=2&offset=4",
            "firecrawl_monitor_list",
            json!({"limit": 2, "offset": 4}),
        ),
        (
            "GET /v2/monitor/m",
            "firecrawl_monitor_get",
            json!({"id": "m"}),
        ),
        (
            "DELETE /v2/monitor/m",
            "firecrawl_monitor_delete",
            json!({"id": "m"}),
        ),
        (
            "POST /v2/monitor/m/run",
            "firecrawl_monitor_run",
            json!({"id": "m"}),
        ),
        (
            "GET /v2/monitor/m/checks?limit=2&status=failed",
            "firecrawl_monitor_checks",
            json!({"id": "m", "limit": 2, "status": "failed"}),
        ),
        (
            "GET /v2/monitor/m/checks/c?skip=1&status=changed",
            "firecrawl_monitor_check",
            json!({"id": "m", "checkId": "c", "skip": 1, "pageStatus": "changed"}),
        ),
    ] {
        get(endpoint, json!({"success": true, "data": {}}), tool, args).await;
    }
    let (body, result) = run(
        "PATCH /v2/monitor/m",
        json!({"success": true, "data": {}}),
        "firecrawl_monitor_update",
        json!({"id": "m", "status": "paused"}),
    )
    .await;
    fits("firecrawl_monitor_update", &result);
    assert_eq!(body, json!({"status": "paused"}));
}

#[tokio::test]
async fn research_and_indexes() {
    let paper = json!({"primaryId": "arxiv:1", "paperId": "1", "title": "T", "abstract": "a"});
    let result = get(
        "GET /v2/search/research/papers?query=q&k=3&authors=A&authors=B&sort=date_desc",
        json!({"success": true, "results": [paper]}),
        "firecrawl_research_search_papers",
        json!({"query": "q", "k": 3, "authors": ["A", "B"], "sort": "date_desc"}),
    )
    .await;
    assert!(text(&result).starts_with("## [arxiv:1] T"));
    get(
        "GET /v2/search/research/papers/doi%3A10.1%2Fx",
        json!({"success": true, "paper": paper}),
        "firecrawl_research_inspect_paper",
        json!({"paperId": "doi:10.1/x"}),
    )
    .await;
    let result = get(
        "GET /v2/search/research/papers/a/similar?intent=i&anchor=b&anchor=c",
        json!({"success": true, "results": [paper], "poolSize": 9, "note": "n"}),
        "firecrawl_research_related_papers",
        json!({"seed_ids": ["a", "b", "c"], "intent": "i"}),
    )
    .await;
    assert!(text(&result).ends_with("(poolSize=9)\nnote: n"));
    let result = get(
        "GET /v2/search/research/papers/a?query=why&k=2",
        json!({"success": true, "passages": [{"text": "one"}, {"text": "two"}]}),
        "firecrawl_research_read_paper",
        json!({"paperId": "a", "question": "why", "k": 2}),
    )
    .await;
    assert_eq!(text(&result), "one\n---\ntwo");
    let result = get(
        "GET /v2/search/research/proteins?protein=PRKCB&organism=Mouse",
        json!({"success": true, "match": "not_found"}),
        "firecrawl_research_lookup_protein",
        json!({"protein": "PRKCB", "organism": "Mouse"}),
    )
    .await;
    assert!(text(&result).contains("PRKCB"));
    let result = get(
        "GET /v2/search/developer?query=q&k=1",
        json!({"success": true, "results": [{"id": "doc:1", "title": "D", "passages": []}]}),
        "firecrawl_developer_search",
        json!({"query": "q", "k": 1}),
    )
    .await;
    assert!(text(&result).contains("(no content)"));
    let result = get(
        "GET /v2/search/gov?query=q&court=ca9&sources=gov",
        json!({"success": true, "data": {"gov": [{"title": "G", "url": "u", "position": 1}]}}),
        "firecrawl_gov_search",
        json!({"query": "q", "court": "ca9"}),
    )
    .await;
    assert!(text(&result).starts_with("## 1. G"));
}

#[tokio::test]
async fn a_missing_paper_is_an_answer() {
    let fake = Arc::new(Fake::default());
    fake.on(
        "GET /v2/search/research/papers/x",
        404,
        json!({"success": false, "code": "NOT_FOUND", "error": "paper metadata not found"}),
    );
    let mut client = Client::start(&fake, settings());
    for (tool, args) in [
        ("firecrawl_research_inspect_paper", json!({"paperId": "x"})),
        (
            "firecrawl_research_read_paper",
            json!({"paperId": "x", "question": "q"}),
        ),
    ] {
        let result = client.tool(tool, args).await;
        fits(tool, &result);
        assert!(text(&result).contains("paper not found"), "{result}");
    }
}

#[tokio::test]
async fn usage_and_feedback() {
    let result = get(
        "GET /v2/team/credit-usage",
        json!({"success": true, "data": {"remainingCredits": 5, "planCredits": 10, "billingPeriodStart": null, "billingPeriodEnd": null}}),
        "firecrawl_credit_usage",
        json!({}),
    )
    .await;
    assert_eq!(result["structuredContent"]["remainingCredits"], 5);
    get(
        "GET /v2/team/credit-usage/historical?byEndpoint=true&bin=month",
        json!({"success": true, "periods": []}),
        "firecrawl_credit_usage",
        json!({"byEndpoint": true}),
    )
    .await;
    let id = "0197a000-0000-7000-8000-000000000000";
    let (body, result) = run(
        &format!("POST /v2/search/{id}/feedback"),
        json!({"success": true, "feedbackId": "f"}),
        "firecrawl_search_feedback",
        json!({"searchId": id, "rating": "good", "valuableResults": [{"source": "web", "position": 1}], "missingContent": []}),
    )
    .await;
    fits("firecrawl_search_feedback", &result);
    assert_eq!(
        body,
        json!({"rating": "good", "valuableResults": [{"source": "web", "position": 1}]})
    );

    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/feedback",
        400,
        json!({"success": false, "error": "no", "feedbackErrorCode": "INVALID_BODY"}),
    );
    let mut client = Client::start(&fake, settings());
    let result = client
        .tool(
            "firecrawl_feedback",
            json!({"endpoint": "scrape", "jobId": id, "rating": "bad", "rationale": "r"}),
        )
        .await;
    fits("firecrawl_feedback", &result);
    assert_eq!(
        result["structuredContent"]["feedbackErrorCode"],
        "INVALID_BODY"
    );
    assert_eq!(
        fake.last("POST /v2/feedback").body,
        json!({"endpoint": "scrape", "jobId": id, "rating": "bad", "note": "r"})
    );
}

#[tokio::test]
async fn provider_tools_use_the_pinned_capabilities() {
    let entry = |data: Value| json!({"success": true, "data": {"alexandria": [{"data": data}]}});
    let (body, result) = run(
        "POST /v2/scrape",
        entry(json!({"stdout": "a\nb\n", "stderr": "warn", "exitCode": 0})),
        "alexandria_library_search",
        json!({"command": "ls /library"}),
    )
    .await;
    fits("alexandria_library_search", &result);
    assert_eq!(text(&result), "a\nb\n[stderr] warn");
    assert_eq!(
        body,
        json!({"alexandria": {"provider": "firecrawl", "capability": "library", "options": {"command": "ls /library"}}})
    );

    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/scrape", 200, entry(json!({"name": "serde"})));
    let mut client = Client::start(&fake, settings());
    let calls =
        json!([{"provider": "crates-io", "capability": "crate", "options": {"name": "serde"}}]);
    let result = client
        .tool(
            "alexandria_library_read",
            json!({"calls": calls, "requestId": "r1", "timeout": 500}),
        )
        .await;
    fits("alexandria_library_read", &result);
    let seen = fake.last("POST /v2/scrape");
    assert_eq!(seen.body, json!({"alexandria": calls, "timeout": 500}));
    assert!(seen.headers.contains(&("x-request-id", "r1".to_string())));
    assert_eq!(result["structuredContent"]["requestId"], "r1");
    // The older form, on the scrape tool and the unlisted catalog tool.
    client
        .tool("firecrawl_scrape", json!({"alexandria": calls}))
        .await;
    assert_eq!(
        fake.last("POST /v2/scrape").body,
        json!({"alexandria": calls})
    );
    client
        .tool("firecrawl_find_tools", json!({"query": "x"}))
        .await;
    assert_eq!(
        fake.last("POST /v2/scrape").body["alexandria"]["capability"],
        "find-tools"
    );

    for (tool, args, capability) in [
        (
            "people_company_search",
            json!({"entity": "company", "filters": {"keywords": ["x"]}}),
            "search/auto",
        ),
        (
            "people_company_enrich",
            json!({"companies": [{"domain": "x.test"}]}),
            "enrich/auto",
        ),
        ("jobs_search", json!({"query": "engineer"}), "jobs/auto"),
    ] {
        let (body, result) = run(
            "POST /v2/scrape",
            entry(json!({"results": []})),
            tool,
            args.clone(),
        )
        .await;
        fits(tool, &result);
        assert_eq!(body["alexandria"]["capability"], capability);
        assert_eq!(body["alexandria"]["options"], args);
    }
    let (body, result) = run(
        "POST /v2/scrape",
        entry(json!({"id": "team:a", "version": 1})),
        "firecrawl_save_skill",
        json!({"name": "n", "description": "d", "body": "b"}),
    )
    .await;
    fits("firecrawl_save_skill", &result);
    assert_eq!(body["alexandria"]["capability"], "create-skill");
    assert!(text(&result).contains("/library/skills/team/a/SKILL.md"));
}

#[tokio::test]
async fn a_failed_provider_call_is_a_tool_error() {
    let (_, result) = run(
        "POST /v2/scrape",
        json!({"success": true, "data": {"alexandria": [{"error": {"code": "invalid_input", "message": "bad command"}}]}}),
        "alexandria_library_search",
        json!({"command": "rm"}),
    )
    .await;
    assert_eq!(result["isError"], true);
    assert_eq!(text(&result), "bad command");
}

#[tokio::test]
async fn every_tool_translates_to_some_endpoint() {
    // With nothing served, every call reaches the API and says so; none is a dead end.
    let fake = Arc::new(Fake::default());
    let mut client = Client::start(&fake, settings());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("d.html");
    std::fs::write(&file, "x").unwrap();
    let id = "0197a000-0000-7000-8000-000000000000";
    for spec in pinned_tools() {
        let args = match spec.name {
            "firecrawl_parse" => json!({"filePath": file.to_str().unwrap()}),
            "firecrawl_interact" => json!({"scrapeId": id, "prompt": "p"}),
            "firecrawl_interact_stop" => json!({"scrapeId": id}),
            "firecrawl_search_feedback" => json!({"searchId": id, "rating": "good"}),
            "firecrawl_feedback" => json!({"endpoint": "scrape", "jobId": id, "rating": "good"}),
            "firecrawl_agent" => json!({"prompt": "p"}),
            "alexandria_library_search" => json!({"command": "ls"}),
            "alexandria_library_read" => json!({"calls": [{"provider": "p", "capability": "c"}]}),
            "firecrawl_save_skill" => json!({"from": "x"}),
            "firecrawl_monitor_create" => json!({"page": "https://x.test", "goal": "g"}),
            "firecrawl_monitor_update" => json!({"id": id, "status": "paused"}),
            "firecrawl_monitor_check" => json!({"id": id, "checkId": id}),
            "firecrawl_research_inspect_paper" => json!({"paperId": "x"}),
            "firecrawl_research_read_paper" => json!({"paperId": "x", "question": "q"}),
            "firecrawl_research_related_papers" => json!({"seed_ids": ["x"], "intent": "i"}),
            "firecrawl_research_lookup_protein" => json!({"protein": "x"}),
            "people_company_search" => json!({"entity": "company"}),
            "people_company_enrich" => json!({"companies": [{"domain": "x.test"}]}),
            "jobs_search" => json!({"query": "q"}),
            "firecrawl_credit_usage" | "firecrawl_monitor_list" => json!({}),
            name if name.contains("search") => json!({"query": "q"}),
            name if name.contains("monitor") || name.contains("status") => json!({"id": id}),
            _ => json!({"url": "x.test"}),
        };
        let before = fake.calls().len();
        let result = client.tool(spec.name, args).await;
        assert_eq!(result["isError"], true, "{}: {result}", spec.name);
        assert!(
            text(&result).contains("FEATURE_NOT_IMPLEMENTED"),
            "{}: {result}",
            spec.name
        );
        assert_eq!(fake.calls().len(), before + 1, "{}", spec.name);
    }
}
