//! Tool calls → REST requests, and REST responses → tool results.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use http::Method;
use serde_json::{Map, Value, json};

use super::{Call, ToolError, ToolOutput, format};
use crate::api::{ApiFailure, ApiRequest, Query, TERMINAL, collect_pages, segment, without_empty};

type Output = Result<ToolOutput, ToolError>;

/// Largest file `firecrawl_parse` reads (the documented upload limit).
const MAX_PARSE_BYTES: u64 = 50 * 1024 * 1024;
/// Largest screenshot returned inline.
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
/// Longest pause a rate-limited poll honors.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long a cancelled call waits to learn the ID of the job it was starting.
const START_GRACE: Duration = Duration::from_secs(3);

pub(super) async fn run(call: &Call<'_>) -> Output {
    match call.tool {
        "firecrawl_scrape" => scrape(call).await,
        "firecrawl_map" => {
            let body = Value::Object(without_empty(call.args.clone()));
            Ok(ToolOutput::json(
                call.json(ApiRequest::post("/v2/map", &body)).await?,
            ))
        }
        "firecrawl_search" => search(call).await,
        "firecrawl_crawl" => crawl(call).await,
        "firecrawl_check_crawl_status" => {
            let id = call.str("id").unwrap_or_default();
            let path = format!("/v2/crawl/{}", id_segment(id)?);
            let first = call.json(ApiRequest::get(path.as_str())).await?;
            pages(call, &path, id, first).await
        }
        "firecrawl_agent" => agent(call).await,
        "firecrawl_agent_status" => {
            let id = id_segment(call.str("id").unwrap_or_default())?;
            let status = call
                .json(ApiRequest::get(format!("/v2/agent/{id}")))
                .await?;
            Ok(agent_status(status))
        }
        "firecrawl_interact" => interact(call).await,
        "firecrawl_interact_stop" => {
            let id = id_segment(call.str("scrapeId").unwrap_or_default())?;
            let path = format!("/v2/scrape/{id}/interact");
            Ok(ToolOutput::json(call.json(ApiRequest::delete(path)).await?))
        }
        "firecrawl_parse" => parse(call).await,
        "firecrawl_monitor_create" => {
            let body = monitor_create_body(&call.args)?;
            send_json(call, ApiRequest::post("/v2/monitor", &body)).await
        }
        "firecrawl_monitor_list" => {
            let path = Query::default()
                .add("limit", call.arg("limit"))
                .add("offset", call.arg("offset"))
                .on("/v2/monitor");
            send_json(call, ApiRequest::get(path)).await
        }
        "firecrawl_monitor_get" => send_json(call, ApiRequest::get(monitor_path(call, "")?)).await,
        "firecrawl_monitor_update" => {
            let body = monitor_update_body(&call.args)?;
            let path = monitor_path(call, "")?;
            send_json(call, ApiRequest::with_json(Method::PATCH, path, &body)).await
        }
        "firecrawl_monitor_delete" => {
            send_json(call, ApiRequest::delete(monitor_path(call, "")?)).await
        }
        "firecrawl_monitor_run" => {
            send_json(call, ApiRequest::post_empty(monitor_path(call, "/run")?)).await
        }
        "firecrawl_monitor_checks" => {
            let path = Query::default()
                .add("limit", call.arg("limit"))
                .add("offset", call.arg("offset"))
                .add("status", call.arg("status"))
                .on(&monitor_path(call, "/checks")?);
            send_json(call, ApiRequest::get(path)).await
        }
        "firecrawl_monitor_check" => {
            let check = id_segment(call.str("checkId").unwrap_or_default())?;
            let path = Query::default()
                .add("limit", call.arg("limit"))
                .add("skip", call.arg("skip"))
                .add("status", call.arg("pageStatus"))
                .on(&monitor_path(call, &format!("/checks/{check}"))?);
            send_json(call, ApiRequest::get(path)).await
        }
        "firecrawl_research_search_papers" => {
            let mut query = Query::default();
            for key in ["query", "k", "authors", "categories", "from", "to", "sort"] {
                query = query.add(key, call.arg(key));
            }
            let path = query.on("/v2/search/research/papers");
            let found = call.json(ApiRequest::get(path)).await?;
            let results = list(&found, "results");
            Ok(ToolOutput::text(
                format::papers(&results),
                json!({ "results": results }),
            ))
        }
        "firecrawl_research_inspect_paper" => inspect_paper(call).await,
        "firecrawl_research_related_papers" => related_papers(call).await,
        "firecrawl_research_read_paper" => read_paper(call).await,
        "firecrawl_research_lookup_protein" => {
            let path = Query::default()
                .add("protein", call.arg("protein"))
                .add("organism", call.arg("organism"))
                .on("/v2/search/research/proteins");
            let found = call.json(ApiRequest::get(path)).await?;
            let name = call.str("protein").unwrap_or_default();
            Ok(ToolOutput::text(format::protein(name, &found), found))
        }
        "firecrawl_developer_search" => {
            let path = Query::default()
                .add("query", call.arg("query"))
                .add("k", call.arg("k"))
                .add("skills", call.arg("skills"))
                .on("/v2/search/developer");
            let found = call.json(ApiRequest::get(path)).await?;
            let results = list(&found, "results");
            Ok(ToolOutput::text(
                format::developer(&results),
                json!({ "results": results }),
            ))
        }
        "firecrawl_gov_search" => {
            let mut query = Query::default();
            for (key, value) in &call.args {
                query = query.add(key, Some(value));
            }
            let path = query
                .add("sources", Some(&json!("gov")))
                .on("/v2/search/gov");
            let found = call.json(ApiRequest::get(path)).await?;
            let groups = found.get("data").unwrap_or(&Value::Null);
            let results = if groups.get("gov").is_some() {
                list(groups, "gov")
            } else {
                list(groups, "web")
            };
            Ok(ToolOutput::text(
                format::gov(&results),
                json!({ "results": results }),
            ))
        }
        "firecrawl_credit_usage" => credit_usage(call).await,
        "firecrawl_search_feedback" => {
            let id = id_segment(call.str("searchId").unwrap_or_default())?;
            let mut body = without_empty(call.args.clone());
            body.remove("searchId");
            feedback(call, &format!("/v2/search/{id}/feedback"), body).await
        }
        "firecrawl_feedback" => {
            let mut body = without_empty(call.args.clone());
            if body.get("endpoint") != Some(&json!("alexandria")) {
                if !body.contains_key("jobId") {
                    return Err(ToolError::invalid("jobId is required for job feedback"));
                }
                if let Some(rationale) = body.remove("rationale") {
                    body.entry("note").or_insert(rationale);
                }
            }
            feedback(call, "/v2/feedback", body).await
        }
        "alexandria_library_search" => library_search(call).await,
        "alexandria_library_read" => library_read(call).await,
        "firecrawl_save_skill" => save_skill(call).await,
        "firecrawl_find_tools" => {
            let found = provider(
                call,
                json!({"provider": "firecrawl", "capability": "find-tools",
                       "options": Value::Object(call.args.clone())}),
            )
            .await?;
            Ok(ToolOutput::compact(found))
        }
        "people_company_search" => composite(call, "search/auto").await,
        "people_company_enrich" => composite(call, "enrich/auto").await,
        "jobs_search" => composite(call, "jobs/auto").await,
        other => Err(ToolError::invalid(format!("unknown tool {other}"))),
    }
}

fn id_segment(id: &str) -> Result<String, ToolError> {
    segment(id.trim()).map_err(ToolError::invalid)
}

async fn send_json(call: &Call<'_>, request: ApiRequest) -> Output {
    Ok(ToolOutput::json(call.json(request).await?))
}

fn list(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

// --- scrape -------------------------------------------------------------------------------------

/// The scrape tool's flat options → the REST option objects.
fn scrape_options(mut args: Map<String, Value>) -> Result<Map<String, Value>, ToolError> {
    let json_options = args.remove("jsonOptions");
    let query_options = args.remove("queryOptions");
    let screenshot_options = args.remove("screenshotOptions");
    let pdf_options = args.remove("pdfOptions");
    let typed = |kind: &str, options: &Option<Value>| {
        let mut object = Map::new();
        object.insert("type".into(), json!(kind));
        if let Some(Value::Object(options)) = options {
            object.extend(options.clone());
        }
        Value::Object(object)
    };
    if let Some(Value::Array(formats)) = args.get_mut("formats") {
        for format in formats {
            *format = match format.as_str() {
                Some("json") => typed("json", &json_options),
                Some("query") => typed("query", &query_options),
                Some("screenshot") if screenshot_options.is_some() => {
                    typed("screenshot", &screenshot_options)
                }
                _ => continue,
            };
        }
    }
    for format in args
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match format.get("type").and_then(Value::as_str) {
            Some("json") if format.get("prompt").is_none() && format.get("schema").is_none() => {
                return Err(ToolError::invalid(
                    "formats \"json\" needs jsonOptions with a prompt or a schema.",
                ));
            }
            Some("query")
                if format
                    .get("prompt")
                    .and_then(Value::as_str)
                    .is_none_or(|p| p.trim().is_empty()) =>
            {
                return Err(ToolError::invalid(
                    "formats \"query\" needs queryOptions with a non-empty prompt.",
                ));
            }
            _ => {}
        }
    }
    if let Some(Value::Object(pdf)) = pdf_options
        && !pdf.is_empty()
    {
        let mut parsers = vec![typed("pdf", &Some(Value::Object(pdf)))];
        if let Some(Value::Array(given)) = args.remove("parsers") {
            parsers.extend(given.into_iter().filter(|p| p != "pdf"));
        }
        args.insert("parsers".into(), Value::Array(parsers));
    }
    Ok(without_empty(args))
}

/// The same for a nested `scrapeOptions` argument.
fn nested_scrape_options(args: &mut Map<String, Value>) -> Result<(), ToolError> {
    if let Some(Value::Object(options)) = args.remove("scrapeOptions") {
        let options = scrape_options(options)?;
        args.insert("scrapeOptions".into(), Value::Object(options));
    }
    Ok(())
}

async fn scrape(call: &Call<'_>) -> Output {
    let mut args = call.args.clone();
    if let Some(calls) = args.remove("alexandria") {
        if args.contains_key("url") {
            return Err(ToolError::invalid(
                "Provide exactly one of url or alexandria",
            ));
        }
        return run_calls(call, calls).await;
    }
    args.remove("requestId");
    if !args.contains_key("url") {
        return Err(ToolError::invalid("Provide a url"));
    }
    let body = Value::Object(scrape_options(args)?);
    let mut response = call.json(ApiRequest::post("/v2/scrape", &body)).await?;
    let document = match response.get_mut("data") {
        Some(data) if data.is_object() => data.take(),
        _ => response,
    };
    let image = if call.local_files {
        inline_image(document.get("screenshot").and_then(Value::as_str)).await
    } else {
        None
    };
    let mut output = ToolOutput::json(document);
    output.images.extend(image);
    Ok(output)
}

/// A screenshot saved on this machine, for clients that can show images but not read files.
async fn inline_image(screenshot: Option<&str>) -> Option<(String, String)> {
    let path = url::Url::parse(screenshot?).ok()?;
    let path = (path.scheme() == "file").then(|| path.to_file_path().ok())??;
    let mime = match path.extension()?.to_str()? {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => return None,
    };
    let size = tokio::fs::metadata(&path).await.ok()?.len();
    if size > MAX_IMAGE_BYTES {
        return None;
    }
    let bytes = tokio::fs::read(&path).await.ok()?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some((mime.to_string(), data))
}

// --- search -------------------------------------------------------------------------------------

async fn search(call: &Call<'_>) -> Output {
    let mut args = call.args.clone();
    if args.contains_key("includeDomains") && args.contains_key("excludeDomains") {
        return Err(ToolError::invalid(
            "includeDomains and excludeDomains cannot be used together.",
        ));
    }
    let categories = list(&Value::Object(args.clone()), "categories");
    if categories.len() > 1 && categories.contains(&json!("gov")) {
        return Err(ToolError::invalid(
            "The gov category cannot be combined with other categories.",
        ));
    }
    nested_scrape_options(&mut args)?;
    if let Some(Value::Array(sources)) = args.get_mut("sources") {
        for source in sources.iter_mut() {
            if let Value::String(kind) = source {
                *source = json!({ "type": kind });
            }
        }
        let library = |s: &Value| s["type"] == "alexandria" || s["type"] == "exchange";
        if sources.iter().any(library) {
            let mixed = !sources.iter().all(library);
            args.entry("domainTools").or_insert(json!(mixed));
            args.entry("toolDetail").or_insert(json!("compact"));
        }
    }
    let body = Value::Object(without_empty(args));
    let mut found = call.json(ApiRequest::post("/v2/search", &body)).await?;
    // Feedback refers to results by group and position.
    for source in ["web", "images", "news"] {
        if let Some(Value::Array(results)) = found.pointer_mut(&format!("/data/{source}")) {
            for (i, result) in results.iter_mut().enumerate() {
                if let Value::Object(result) = result {
                    result.insert("source".into(), json!(source));
                    result.insert("position".into(), json!(i + 1));
                }
            }
        }
    }
    Ok(ToolOutput::compact(found))
}

// --- crawl --------------------------------------------------------------------------------------

async fn crawl(call: &Call<'_>) -> Output {
    let mut args = call.args.clone();
    nested_scrape_options(&mut args)?;
    let headers = args.remove("webhookHeaders");
    if let (Some(webhook), Some(Value::Object(headers))) = (args.get("webhook").cloned(), headers)
        && !headers.is_empty()
    {
        args.insert(
            "webhook".into(),
            json!({ "url": webhook, "headers": headers }),
        );
    }
    let body = Value::Object(without_empty(args));
    let started = start_job(call, "/v2/crawl", &body).await?;
    let Some(id) = started.get("id").and_then(Value::as_str) else {
        return Ok(ToolOutput::json(started));
    };
    let path = format!("/v2/crawl/{}", id_segment(id)?);
    match wait(call, &path).await {
        Ok(last) => pages(call, &path, id, last).await,
        Err(ToolError::Cancelled) => {
            stop_job(call, &path).await;
            Err(ToolError::Cancelled)
        }
        Err(ToolError::Api(mut e)) => {
            e.message = format!(
                "{} (crawl {id} may still be running: check it with firecrawl_check_crawl_status)",
                e.message
            );
            Err(ToolError::Api(e))
        }
        Err(e) => Err(e),
    }
}

/// Start a job, or make sure that it is not left running when the call is cancelled meanwhile.
async fn start_job(call: &Call<'_>, path: &str, body: &Value) -> Result<Value, ToolError> {
    let request = ApiRequest::post(path, body).as_caller(call.bearer);
    let mut starting = call.backend.json(request);
    tokio::select! {
        started = &mut starting => return Ok(started?),
        () = call.cancel.cancelled() => {}
    }
    let started = tokio::time::timeout(START_GRACE, starting).await;
    if let Ok(Ok(started)) = started
        && let Some(id) = started.get("id").and_then(Value::as_str)
    {
        stop_job(call, &format!("{path}/{}", id_segment(id)?)).await;
    }
    Err(ToolError::Cancelled)
}

/// Nobody else knows the job's ID, so leaving it running would only waste work.
async fn stop_job(call: &Call<'_>, path: &str) {
    let stop = ApiRequest::delete(path).as_caller(call.bearer);
    if let Err(e) = call.backend.json(stop).await {
        tracing::warn!(path, "cancelling the job failed: {e}");
    }
}

/// Poll a job until it ends.
async fn wait(call: &Call<'_>, path: &str) -> Result<Value, ToolError> {
    let mut reported = -1.0;
    loop {
        let mut pause = call.poll;
        match call.json(ApiRequest::get(path)).await {
            Ok(status) => {
                let state = status
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let number = |key: &str| status.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                let (done, total) = (number("completed"), number("total"));
                // Progress values must increase.
                if done > reported {
                    reported = done;
                    call.progress
                        .report(done, total, &format!("{done}/{total} pages ({state})"));
                }
                if TERMINAL.contains(&state) {
                    return Ok(status);
                }
            }
            Err(ToolError::Api(ApiFailure {
                status: Some(429),
                retry_after,
                ..
            })) => {
                let asked = retry_after.unwrap_or(Duration::from_secs(10));
                pause = pause.max(asked).min(MAX_BACKOFF);
            }
            Err(e) => return Err(e),
        }
        tokio::select! {
            () = call.cancel.cancelled() => return Err(ToolError::Cancelled),
            () = tokio::time::sleep(pause) => {}
        }
    }
}

async fn pages(call: &Call<'_>, path: &str, id: &str, first: Value) -> Output {
    tokio::select! {
        () = call.cancel.cancelled() => Err(ToolError::Cancelled),
        all = collect_pages(call.backend, call.bearer, path, id, first) => {
            Ok(ToolOutput::json(all?))
        }
    }
}

// --- agent and interact -------------------------------------------------------------------------

async fn agent(call: &Call<'_>) -> Output {
    let has = |key: &str| call.args.contains_key(key);
    let exchange = |key: &str| call.arg("exchange").is_some_and(|e| e.get(key).is_some());
    if call.arg("zeroDataRetention") == Some(&Value::Bool(true)) && has("threadId") {
        return Err(ToolError::invalid(
            "zeroDataRetention cannot continue a thread: remove threadId to start a new run.",
        ));
    }
    if exchange("approve") && exchange("decline") {
        return Err(ToolError::invalid(
            "Send exchange.approve or exchange.decline, not both.",
        ));
    }
    if (exchange("approve") || exchange("decline")) && !has("threadId") {
        return Err(ToolError::invalid(
            "exchange.approve and exchange.decline need that thread's threadId.",
        ));
    }
    let body = Value::Object(without_empty(call.args.clone()));
    Ok(ToolOutput::json(start_job(call, "/v2/agent", &body).await?))
}

fn agent_status(status: Value) -> ToolOutput {
    if status["status"] != "failed" || status["stopReason"] != "credit_limit_reached" {
        return ToolOutput::json(status);
    }
    let mut notice =
        "This agent run stopped at its credit limit (maxCredits) before finishing.".to_string();
    if status.get("partial").is_some_and(|p| !p.is_null()) {
        notice.push_str(" `partial` is an incomplete, best-effort result.");
    }
    notice.push_str(" Start a new firecrawl_agent run with a higher maxCredits");
    if let Some(thread) = status.get("threadId").and_then(Value::as_str) {
        notice.push_str(&format!(", or continue with threadId \"{thread}\""));
    }
    notice.push('.');
    let mut output = ToolOutput::json(status);
    output.text = format!("{notice}\n\n{}", output.text);
    if let Some(Value::Object(map)) = &mut output.structured {
        map.insert("notice".into(), json!(notice));
    }
    output
}

async fn interact(call: &Call<'_>) -> Output {
    let mut args = call.args.clone();
    let url = args.remove("url");
    let given = args.remove("scrapeId");
    let options = args.remove("scrapeOptions");
    if url.is_some() == given.is_some() {
        return Err(ToolError::invalid(
            "Provide either 'url' (interact directly) or 'scrapeId' (reuse a previous scrape), not both.",
        ));
    }
    if options.is_some() && url.is_none() {
        return Err(ToolError::invalid(
            "scrapeOptions can only be used with 'url' mode.",
        ));
    }
    if !args.contains_key("code") && !args.contains_key("prompt") {
        return Err(ToolError::invalid(
            "Either 'code' or 'prompt' must be provided.",
        ));
    }
    let opened = url.is_some();
    let scrape_id = match (url, given) {
        (Some(url), _) => {
            let mut body = match options {
                Some(Value::Object(options)) => scrape_options(options)?,
                _ => Map::new(),
            };
            body.insert("url".into(), url);
            let scraped = call
                .json(ApiRequest::post("/v2/scrape", &Value::Object(body)))
                .await?;
            match scraped
                .pointer("/data/metadata/scrapeId")
                .and_then(Value::as_str)
            {
                Some(id) => id.to_string(),
                None => {
                    return Err(ToolError::invalid(
                        "Could not open an interact session: the scrape returned no scrapeId.",
                    ));
                }
            }
        }
        (None, Some(Value::String(id))) => id,
        _ => return Err(ToolError::invalid("scrapeId must be a string")),
    };
    let path = format!("/v2/scrape/{}/interact", id_segment(&scrape_id)?);
    let mut result = call
        .json(ApiRequest::post(path, &Value::Object(without_empty(args))))
        .await?;
    if let Value::Object(map) = &mut result {
        // A CDP URL is full control of the browser: not for a model's context.
        map.remove("cdpUrl");
        if opened {
            map.insert("scrapeId".into(), json!(scrape_id));
        }
    }
    Ok(ToolOutput::json(result))
}

// --- parse --------------------------------------------------------------------------------------

fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    crate::content_type(&extension)
}

async fn parse(call: &Call<'_>) -> Output {
    if !call.local_files {
        return Err(ToolError::invalid(
            "firecrawl_parse reads files on the machine that runs ferrocrawl, so it is only \
             available over stdio. Use POST /v2/parse to upload a file.",
        ));
    }
    let mut args = call.args.clone();
    let path = match args.remove("filePath") {
        Some(Value::String(path)) => std::path::PathBuf::from(path),
        _ => return Err(ToolError::invalid("filePath must be a string")),
    };
    let kind = match args.remove("contentType") {
        Some(Value::String(kind)) if !kind.trim().is_empty() => kind,
        _ => content_type(&path).to_string(),
    };
    if kind.contains(['\r', '\n']) {
        return Err(ToolError::invalid("contentType must be one line"));
    }
    let options = Value::Object(scrape_options(args)?);
    let file = read_document(&path).await.map_err(ToolError::invalid)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document");
    let request = ApiRequest::upload("/v2/parse", name, &kind, &file, &options);
    send_json(call, request).await
}

/// Read a regular file within the upload limit. Devices, pipes and directories are refused, so a
/// path can't make the server hang.
pub(crate) async fn read_document(path: &Path) -> Result<Vec<u8>, String> {
    let shown = path.display();
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("cannot read {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    if meta.len() > MAX_PARSE_BYTES {
        return Err(format!("{shown} is larger than 50 MB"));
    }
    tokio::fs::read(path)
        .await
        .map_err(|e| format!("cannot read {shown}: {e}"))
}

// --- monitors -----------------------------------------------------------------------------------

fn monitor_path(call: &Call<'_>, rest: &str) -> Result<String, ToolError> {
    let id = id_segment(call.str("id").unwrap_or_default())?;
    Ok(format!("/v2/monitor/{id}{rest}"))
}

fn trimmed<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn strings(args: &Map<String, Value>, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn monitor_create_body(args: &Map<String, Value>) -> Result<Value, ToolError> {
    if let Some(body @ Value::Object(_)) = args.get("body") {
        return Ok(body.clone());
    }
    let mut urls: Vec<String> = trimmed(args, "page")
        .map(str::to_string)
        .into_iter()
        .collect();
    urls.extend(strings(args, "pages"));
    let queries = strings(args, "queries");
    if urls.is_empty() && queries.is_empty() {
        return Err(ToolError::invalid(
            "firecrawl_monitor_create requires either `body`, `page`/`pages`, or `queries`.",
        ));
    }
    let Some(goal) = trimmed(args, "goal") else {
        return Err(ToolError::invalid(
            "firecrawl_monitor_create shorthand requires `goal`. Use `body` for requests without one.",
        ));
    };
    let first = queries
        .first()
        .or(urls.first())
        .cloned()
        .unwrap_or_default();
    let target = if queries.is_empty() {
        json!({ "type": "scrape", "urls": urls })
    } else {
        let mut target = Map::new();
        target.insert("type".into(), json!("search"));
        target.insert("queries".into(), json!(queries));
        for key in [
            "searchWindow",
            "maxResults",
            "includeDomains",
            "excludeDomains",
        ] {
            if let Some(value) = args.get(key) {
                target.insert(key.into(), value.clone());
            }
        }
        Value::Object(without_empty(target))
    };
    let mut body = json!({
        "name": trimmed(args, "name").map_or_else(|| format!("Monitor {first}"), str::to_string),
        "schedule": {
            "text": trimmed(args, "scheduleText").unwrap_or("every 30 minutes"),
            "timezone": trimmed(args, "timezone").unwrap_or("UTC"),
        },
        "goal": goal,
        "targets": [target],
    });
    if let Some(email) = trimmed(args, "email") {
        let diffs = args.get("includeDiffs") == Some(&Value::Bool(true));
        body["notification"] = json!({ "email": {
            "enabled": true, "recipients": [email], "includeDiffs": diffs } });
    }
    if let Some(url) = trimmed(args, "webhookUrl") {
        body["webhook"] =
            json!({ "url": url, "events": ["monitor.page", "monitor.check.completed"] });
    }
    Ok(body)
}

fn monitor_update_body(args: &Map<String, Value>) -> Result<Value, ToolError> {
    let mut body = match args.get("body") {
        Some(Value::Object(body)) => body.clone(),
        _ => Map::new(),
    };
    let (text, cron, zone) = (
        trimmed(args, "scheduleText"),
        trimmed(args, "cron"),
        trimmed(args, "timezone"),
    );
    if text.is_some() && cron.is_some() {
        return Err(ToolError::invalid(
            "firecrawl_monitor_update takes either `scheduleText` or `cron`, not both.",
        ));
    }
    if let Some(status) = trimmed(args, "status") {
        body.insert("status".into(), json!(status));
    }
    if text.is_some() || cron.is_some() || zone.is_some() {
        let mut schedule = match body.remove("schedule") {
            Some(Value::Object(schedule)) => schedule,
            _ => Map::new(),
        };
        if let Some(text) = text {
            schedule.remove("cron");
            schedule.insert("text".into(), json!(text));
        }
        if let Some(cron) = cron {
            schedule.remove("text");
            schedule.insert("cron".into(), json!(cron));
        }
        if let Some(zone) = zone {
            schedule.insert("timezone".into(), json!(zone));
        }
        body.insert("schedule".into(), Value::Object(schedule));
    }
    if let Some(Value::Object(schedule)) = body.get("schedule") {
        match (trimmed(schedule, "text"), trimmed(schedule, "cron")) {
            (Some(_), Some(_)) => {
                return Err(ToolError::invalid(
                    "A schedule takes either `text` or `cron`, not both.",
                ));
            }
            (None, None) => {
                return Err(ToolError::invalid(
                    "An update replaces the whole schedule, so `timezone` needs `scheduleText` or \
                     `cron` with it.",
                ));
            }
            _ => {}
        }
    }
    if body.is_empty() {
        return Err(ToolError::invalid(
            "firecrawl_monitor_update needs at least one change: `status`, `scheduleText`, `cron`, \
             `timezone`, or `body`.",
        ));
    }
    Ok(Value::Object(body))
}

// --- research -----------------------------------------------------------------------------------

/// A paper lookup, with "no such paper" as `None`.
async fn paper(call: &Call<'_>, path: String) -> Result<Option<Value>, ToolError> {
    match call.json(ApiRequest::get(path)).await {
        Ok(found) => Ok(Some(found)),
        Err(ToolError::Api(e)) if e.status == Some(404) => Ok(None),
        Err(e) => Err(e),
    }
}

fn paper_path(id: &str) -> Result<String, ToolError> {
    Ok(format!("/v2/search/research/papers/{}", id_segment(id)?))
}

fn no_paper(id: &str) -> String {
    format!(
        "(paper not found: no indexed paper has the ID \"{id}\". Use an ID from \
         firecrawl_research_search_papers.)"
    )
}

async fn inspect_paper(call: &Call<'_>) -> Output {
    let id = call.str("paperId").unwrap_or_default();
    let Some(found) = paper(call, paper_path(id)?).await? else {
        return Ok(ToolOutput::text(no_paper(id), json!({})));
    };
    let Some(paper) = found.get("paper") else {
        return Ok(ToolOutput::text("(paper not found)", json!({})));
    };
    Ok(ToolOutput::text(
        format::paper(paper),
        json!({ "paper": paper }),
    ))
}

async fn related_papers(call: &Call<'_>) -> Output {
    let seeds = strings(&call.args, "seed_ids");
    let Some((primary, anchors)) = seeds.split_first() else {
        return Err(ToolError::invalid("seed_ids needs at least one ID"));
    };
    let path = Query::default()
        .add("intent", call.arg("intent"))
        .add("mode", call.arg("mode"))
        .add("k", call.arg("k"))
        .add("rerank", call.arg("rerank"))
        .add("anchor", Some(&json!(anchors)))
        .on(&format!("{}/similar", paper_path(primary)?));
    let found = call.json(ApiRequest::get(path)).await?;
    let results = list(&found, "results");
    let pool = found.get("poolSize").cloned().unwrap_or(json!(0));
    let mut text = format!("{}\n(poolSize={pool})", format::papers(&results));
    let mut structured = json!({ "results": results, "poolSize": pool });
    if let Some(note) = found.get("note").filter(|n| !n.is_null()) {
        text.push_str(&format!(
            "\nnote: {}",
            note.as_str()
                .map_or_else(|| note.to_string(), str::to_string)
        ));
        structured["note"] = note.clone();
    }
    Ok(ToolOutput::text(text, structured))
}

async fn read_paper(call: &Call<'_>) -> Output {
    let id = call.str("paperId").unwrap_or_default();
    let path = Query::default()
        .add("query", call.arg("question"))
        .add("k", call.arg("k"))
        .on(&paper_path(id)?);
    let Some(found) = paper(call, path).await? else {
        return Ok(ToolOutput::text(no_paper(id), json!({ "passages": [] })));
    };
    let passages = list(&found, "passages");
    let text = passages
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n---\n");
    let text = if text.is_empty() {
        "(no full-text passages available for this paper)".to_string()
    } else {
        text
    };
    Ok(ToolOutput::text(text, json!({ "passages": passages })))
}

// --- account ------------------------------------------------------------------------------------

async fn credit_usage(call: &Call<'_>) -> Output {
    let flag = |key: &str| call.arg(key) == Some(&Value::Bool(true));
    let (by_key, by_endpoint) = (flag("byApiKey"), flag("byEndpoint"));
    let bin = call.str("bin");
    let historical_option = by_key || by_endpoint || bin.is_some();
    if call.str("view") == Some("current") && historical_option {
        return Err(ToolError::invalid(
            "byApiKey, byEndpoint and bin need view \"historical\" (or view omitted).",
        ));
    }
    if by_key && by_endpoint {
        return Err(ToolError::invalid(
            "byApiKey and byEndpoint cannot be combined.",
        ));
    }
    if call.str("view") == Some("historical") || historical_option {
        let mut query = Query::default();
        for (key, on) in [("byApiKey", by_key), ("byEndpoint", by_endpoint)] {
            if on {
                query = query.add(key, Some(&json!(true)));
            }
        }
        let wanted = match bin {
            Some("day") => Some("day"),
            _ if by_endpoint => Some("month"),
            _ => None,
        };
        query = query.add("bin", wanted.map(|w| json!(w)).as_ref());
        let path = query.on("/v2/team/credit-usage/historical");
        return send_json(call, ApiRequest::get(path)).await;
    }
    let usage = call.json(ApiRequest::get("/v2/team/credit-usage")).await?;
    let data = usage.get("data").unwrap_or(&usage);
    let field = |camel: &str, snake: &str| {
        data.get(camel)
            .or_else(|| data.get(snake))
            .cloned()
            .unwrap_or(Value::Null)
    };
    Ok(ToolOutput::json(json!({
        "remainingCredits": field("remainingCredits", "remaining_credits"),
        "planCredits": field("planCredits", "plan_credits"),
        "billingPeriodStart": field("billingPeriodStart", "billing_period_start"),
        "billingPeriodEnd": field("billingPeriodEnd", "billing_period_end"),
    })))
}

/// Rejected feedback is an answer, not a failure: the caller can correct or drop it.
async fn feedback(call: &Call<'_>, path: &str, body: Map<String, Value>) -> Output {
    match call
        .json(ApiRequest::post(path, &Value::Object(body)))
        .await
    {
        Ok(saved) => Ok(ToolOutput::json(saved)),
        Err(ToolError::Api(e)) if e.status.is_some() && !e.is_not_implemented() => {
            let code = e.body.as_ref().and_then(|b| b.get("feedbackErrorCode"));
            let mut out = json!({
                "success": false, "status": e.status, "error": e.message,
                "retryable": e.status >= Some(500),
            });
            if let Some(code) = code {
                out["feedbackErrorCode"] = code.clone();
            }
            Ok(ToolOutput::json(out))
        }
        Err(e) => Err(e),
    }
}

// --- provider library ---------------------------------------------------------------------------

async fn provider(call: &Call<'_>, calls: Value) -> Result<Value, ToolError> {
    let mut body = Map::new();
    body.insert("alexandria".into(), calls);
    if let Some(timeout) = call.arg("timeout") {
        body.insert("timeout".into(), timeout.clone());
    }
    let id = call
        .str("requestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let mut answer = call
        .json(
            ApiRequest::post("/v2/scrape", &Value::Object(body)).header("x-request-id", id.clone()),
        )
        .await?;
    if let Value::Object(map) = &mut answer {
        map.insert("requestId".into(), json!(id));
    }
    Ok(answer)
}

/// The one result of a single-capability call, with its error as a refusal.
async fn capability(call: &Call<'_>, name: &str, options: Value) -> Result<Value, ToolError> {
    let answer = provider(
        call,
        json!({ "provider": "firecrawl", "capability": name, "options": options }),
    )
    .await?;
    let entry = answer.pointer("/data/alexandria/0");
    if let Some(error) = entry.and_then(|e| e.get("error")).filter(|e| !e.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("The call failed.");
        return Err(ToolError::Refused {
            message: message.to_string(),
            extras: Box::new(json!({ "success": false, "error": error })),
        });
    }
    entry
        .and_then(|e| e.get("data"))
        .cloned()
        .ok_or_else(|| ToolError::invalid("The provider library returned no result."))
}

async fn library_search(call: &Call<'_>) -> Output {
    let data = capability(
        call,
        "library",
        json!({ "command": call.str("command").unwrap_or_default() }),
    )
    .await?;
    let read = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default();
    let (out, err) = (read("stdout").trim_end_matches('\n'), read("stderr").trim());
    let exit = data.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
    let mut text = match (out.is_empty(), err.is_empty()) {
        (true, true) => format!("[no output; exit code {exit}]"),
        (false, true) => out.to_string(),
        (true, false) => format!("[stderr] {err}"),
        (false, false) => format!("{out}\n[stderr] {err}"),
    };
    if data.get("truncated") == Some(&Value::Bool(true)) {
        text.push_str("\n[output truncated]");
    }
    Ok(ToolOutput::text(text, data))
}

async fn library_read(call: &Call<'_>) -> Output {
    let calls = call.arg("calls").cloned().unwrap_or(json!([]));
    run_calls(call, calls).await
}

async fn run_calls(call: &Call<'_>, calls: Value) -> Output {
    let accepts_terms = |c: &Value| c.get("capability") == Some(&json!("terms/accept"));
    let many = calls.as_array();
    if accepts_terms(&calls) || many.is_some_and(|c| c.iter().any(accepts_terms)) {
        return Err(ToolError::invalid(
            "Accepting a provider's terms is the user's decision and is not available to tools.",
        ));
    }
    Ok(ToolOutput::compact(provider(call, calls).await?))
}

async fn save_skill(call: &Call<'_>) -> Output {
    let has = |key: &str| call.args.contains_key(key);
    let name = if has("id") {
        if has("from") || has("slug") {
            return Err(ToolError::invalid(
                "Only a create takes from and slug: omit id to create a skill.",
            ));
        }
        if !has("baseVersion") {
            return Err(ToolError::invalid(
                "An update needs baseVersion: the version: in the skill's SKILL.md.",
            ));
        }
        "update-skill"
    } else {
        if has("baseVersion") || has("enabled") || has("discoverable") {
            return Err(ToolError::invalid(
                "Only an update takes baseVersion, enabled and discoverable: give the skill's id too.",
            ));
        }
        if !has("from") && !(has("name") && has("description") && has("body")) {
            return Err(ToolError::invalid(
                "To create a skill, give name, description and body, or from to copy one.",
            ));
        }
        "create-skill"
    };
    let mut saved = capability(call, name, Value::Object(call.args.clone())).await?;
    if let Some(id) = saved.get("id").and_then(Value::as_str) {
        let path = match id.strip_prefix("team:") {
            Some(slug) => format!("/library/skills/team/{slug}/SKILL.md"),
            None => format!("/library/skills/firecrawl/{id}/SKILL.md"),
        };
        saved["path"] = json!(path);
    }
    Ok(ToolOutput::compact(json!({
        "success": true, "data": { "alexandria": [{
            "provider": "firecrawl", "capability": name, "data": saved }] },
    })))
}

async fn composite(call: &Call<'_>, name: &str) -> Output {
    if call.args.is_empty() {
        return Err(ToolError::invalid(format!(
            "{} needs something to look for.",
            call.tool
        )));
    }
    let data = capability(call, name, Value::Object(call.args.clone())).await?;
    Ok(ToolOutput::compact(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    fn refusal(e: ToolError) -> String {
        match e {
            ToolError::Refused { message, .. } => message,
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn flat_options_become_rest_objects() {
        let got = scrape_options(map(json!({
            "url": "https://x.test", "formats": ["markdown", "json", "query", "screenshot"],
            "jsonOptions": {"schema": {"type": "object"}}, "queryOptions": {"prompt": "why"},
            "screenshotOptions": {"fullPage": true}, "parsers": ["pdf"],
            "pdfOptions": {"maxPages": 3}, "includeTags": [], "waitFor": 0
        })))
        .unwrap();
        assert_eq!(
            Value::Object(got),
            json!({
                "url": "https://x.test",
                "formats": ["markdown", {"type": "json", "schema": {"type": "object"}},
                    {"type": "query", "prompt": "why"}, {"type": "screenshot", "fullPage": true}],
                "waitFor": 0, "parsers": [{"type": "pdf", "maxPages": 3}]
            })
        );
        for (formats, needle) in [("json", "jsonOptions"), ("query", "queryOptions")] {
            let e = scrape_options(map(json!({"formats": [formats]}))).unwrap_err();
            assert!(refusal(e).contains(needle));
        }
    }

    #[test]
    fn monitor_shorthand_builds_the_documented_body() {
        let body = monitor_create_body(&map(json!({
            "page": " https://x.test ", "goal": "g", "email": "a@x.test", "webhookUrl": "https://h.test"
        })))
        .unwrap();
        assert_eq!(
            body["targets"],
            json!([{"type": "scrape", "urls": ["https://x.test"]}])
        );
        assert_eq!(
            body["schedule"],
            json!({"text": "every 30 minutes", "timezone": "UTC"})
        );
        assert_eq!(
            body["notification"]["email"]["recipients"],
            json!(["a@x.test"])
        );
        assert_eq!(body["webhook"]["events"].as_array().unwrap().len(), 2);
        let body = monitor_create_body(&map(json!({
            "queries": ["q"], "goal": "g", "maxResults": 3, "page": "https://ignored.test"
        })))
        .unwrap();
        assert_eq!(
            body["targets"],
            json!([{"type": "search", "queries": ["q"], "maxResults": 3}])
        );
        assert_eq!(body["name"], "Monitor q");
        for bad in [json!({}), json!({"page": "https://x.test"})] {
            assert!(monitor_create_body(&map(bad)).is_err());
        }
        assert_eq!(
            monitor_create_body(&map(json!({"body": {"name": "n"}}))).unwrap(),
            json!({"name": "n"})
        );
    }

    #[test]
    fn monitor_updates_never_send_half_a_schedule() {
        let body = monitor_update_body(&map(json!({
            "cron": "0 * * * *", "timezone": "UTC", "body": {"schedule": {"text": "daily"}, "name": "n"}
        })))
        .unwrap();
        assert_eq!(
            body,
            json!({"name": "n", "schedule": {"cron": "0 * * * *", "timezone": "UTC"}})
        );
        for bad in [
            json!({}),
            json!({"timezone": "UTC"}),
            json!({"cron": "a", "scheduleText": "b"}),
            json!({"body": {"schedule": {"cron": "a", "text": "b"}}}),
        ] {
            assert!(monitor_update_body(&map(bad.clone())).is_err(), "{bad}");
        }
        assert_eq!(
            monitor_update_body(&map(json!({"status": "paused"}))).unwrap(),
            json!({"status": "paused"})
        );
    }

    #[test]
    fn a_credit_limit_stop_is_explained() {
        let out = agent_status(
            json!({"status": "failed", "stopReason": "credit_limit_reached",
            "partial": {"a": 1}, "threadId": "t"}),
        );
        assert!(out.text.contains("incomplete") && out.text.contains("\"t\""));
        assert!(out.structured.unwrap()["notice"].is_string());
        assert!(
            !agent_status(json!({"status": "completed"}))
                .text
                .contains("limit")
        );
    }

    #[tokio::test]
    async fn only_regular_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            read_document(dir.path())
                .await
                .unwrap_err()
                .contains("not a regular file")
        );
        assert!(read_document(&dir.path().join("none.pdf")).await.is_err());
        #[cfg(unix)]
        assert!(read_document(Path::new("/dev/zero")).await.is_err());
        let file = dir.path().join("a.html");
        std::fs::write(&file, "<p>x</p>").unwrap();
        assert_eq!(read_document(&file).await.unwrap(), b"<p>x</p>");
        let big = std::fs::File::create(dir.path().join("big.pdf")).unwrap();
        big.set_len(MAX_PARSE_BYTES + 1).unwrap();
        assert!(
            read_document(&dir.path().join("big.pdf"))
                .await
                .unwrap_err()
                .contains("50 MB")
        );
    }
}
