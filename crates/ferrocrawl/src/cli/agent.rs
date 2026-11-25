//! `ferrocrawl agent`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use fc_mcp::api::{ApiRequest, segment};
use serde_json::{Map, Value, json};

use super::jobs::WaitArgs;
use super::{Ctx, Failure, Outcome, Output, is_job_id, json_arg, list, put, webhook};

#[derive(Debug, clap::Args)]
pub struct AgentArgs {
    /// What to research, or a job ID to read; `thread ID` shows a thread.
    #[arg(required = true)]
    input: Vec<String>,
    /// Comma-separated URLs to focus on.
    #[arg(long)]
    urls: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// JSON schema of the result.
    #[arg(long)]
    schema: Option<String>,
    #[arg(long)]
    schema_file: Option<PathBuf>,
    /// Budget in compute units.
    #[arg(long)]
    max_credits: Option<u64>,
    /// Webhook URL, or a webhook object as JSON.
    #[arg(long)]
    webhook: Option<String>,
    #[arg(long)]
    status: bool,
    #[arg(long, conflicts_with = "status")]
    cancel: bool,
    #[command(flatten)]
    wait: WaitArgs,
    /// Continue a thread.
    #[arg(long)]
    thread: Option<String>,
    #[arg(long, value_parser = ["extract", "chat"])]
    mode: Option<String>,
    #[arg(long, value_parser = ["low", "medium", "high"])]
    effort: Option<String>,
    /// Let the agent call library providers.
    #[arg(long, overrides_with = "no_alexandria")]
    alexandria: bool,
    /// Keep the agent off library providers.
    #[arg(long, overrides_with = "alexandria")]
    no_alexandria: bool,
    /// Comma-separated provider slugs the agent may use (at most 5).
    #[arg(long)]
    toolkits: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=30))]
    max_calls: Option<u32>,
    #[arg(long)]
    require_approval: bool,
    /// Approve the thread's pending approval.
    #[arg(long, requires = "thread", conflicts_with = "decline")]
    approve: Option<String>,
    /// With --approve: comma-separated call IDs.
    #[arg(long, requires = "approve")]
    call_ids: Option<String>,
    /// With --approve: stop asking for the rest of the thread.
    #[arg(long, requires = "approve")]
    always: bool,
    /// Decline the thread's pending approval.
    #[arg(long, requires = "thread")]
    decline: Option<String>,
    #[arg(long, value_parser = ["skip", "ask"])]
    on_terms_required: Option<String>,
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

fn exchange(args: &AgentArgs) -> Option<Value> {
    let mut exchange = Map::new();
    if args.alexandria || args.no_alexandria {
        exchange.insert("enabled".into(), json!(args.alexandria));
    }
    put(
        &mut exchange,
        "toolkits",
        args.toolkits.as_deref().map(|t| json!(list(t))),
    );
    put(&mut exchange, "maxCalls", args.max_calls);
    if args.require_approval {
        exchange.insert("requireApproval".into(), json!(true));
    }
    if let Some(id) = &args.approve {
        let mut approve = json!({ "approvalId": id });
        if let Some(ids) = &args.call_ids {
            approve["callIds"] = json!(list(ids));
        }
        if args.always {
            approve["always"] = json!(true);
        }
        exchange.insert("approve".into(), approve);
    }
    if let Some(id) = &args.decline {
        exchange.insert("decline".into(), json!({ "approvalId": id }));
    }
    put(
        &mut exchange,
        "onTermsRequired",
        args.on_terms_required.clone(),
    );
    (!exchange.is_empty()).then_some(Value::Object(exchange))
}

fn body(args: &AgentArgs, prompt: &str) -> anyhow::Result<Value> {
    let mut body = Map::new();
    body.insert("prompt".into(), json!(prompt));
    put(
        &mut body,
        "urls",
        args.urls.as_deref().map(|u| json!(list(u))),
    );
    put(
        &mut body,
        "schema",
        json_arg(
            args.schema.as_deref(),
            args.schema_file.as_deref(),
            "schema",
        )?,
    );
    put(&mut body, "model", args.model.clone());
    put(&mut body, "effort", args.effort.clone());
    put(&mut body, "threadId", args.thread.clone());
    put(&mut body, "mode", args.mode.clone());
    put(&mut body, "maxCredits", args.max_credits);
    put(&mut body, "webhook", webhook(args.webhook.as_deref())?);
    put(&mut body, "exchange", exchange(args));
    Ok(Value::Object(body))
}

pub async fn run(ctx: &Ctx, args: AgentArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

fn path(id: &str) -> anyhow::Result<String> {
    Ok(format!(
        "/v2/agent/{}",
        segment(id).map_err(anyhow::Error::msg)?
    ))
}

async fn run_inner(ctx: &Ctx, args: AgentArgs) -> Outcome {
    if let [word, id] = args.input.as_slice()
        && word == "thread"
    {
        let query = fc_mcp::api::Query::default().add("threadId", Some(&json!(id)));
        let response = ctx.call(ApiRequest::get(query.on("/v2/agent"))).await?;
        args.out.json(&response)?;
        return Ok(ExitCode::SUCCESS);
    }
    let input = args.input.join(" ");
    if args.cancel {
        let response = ctx.call(ApiRequest::delete(path(&input)?)).await?;
        args.out.json(&response)?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.status || is_job_id(&input) {
        let response = if args.wait.wait {
            follow(ctx, &input, &args.wait).await?
        } else {
            ctx.call(ApiRequest::get(path(&input)?)).await?
        };
        return finish(&args, &response);
    }
    let started = ctx
        .call(ApiRequest::post("/v2/agent", &body(&args, &input)?))
        .await?;
    let id = started.get("id").and_then(Value::as_str);
    let (Some(id), true) = (id, args.wait.wait || ctx.in_process()) else {
        args.out.json(&started)?;
        if let Some(id) = id {
            eprintln!("Check status: ferrocrawl agent {id}");
        }
        return Ok(ExitCode::SUCCESS);
    };
    eprintln!("Job ID: {id}");
    match follow(ctx, id, &args.wait).await {
        Ok(response) => finish(&args, &response),
        Err(failure) => {
            if ctx.in_process() {
                let _ = ctx.api.json(ApiRequest::delete(path(id)?)).await;
            }
            Err(failure)
        }
    }
}

async fn follow(ctx: &Ctx, id: &str, wait: &WaitArgs) -> Result<Value, Failure> {
    let path = path(id)?;
    let pause = Duration::from_secs_f64(wait.poll_interval.clamp(0.1, 3600.0));
    let started = Instant::now();
    loop {
        let response = ctx.call(ApiRequest::get(path.as_str())).await?;
        let state = response
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(state, "completed" | "failed" | "cancelled") {
            return Ok(response);
        }
        if wait.progress || ctx.in_process() {
            eprintln!("Agent {state} ({}s)", started.elapsed().as_secs());
        }
        if wait
            .timeout
            .is_some_and(|t| started.elapsed().as_secs_f64() > t)
        {
            return Err(anyhow!("the agent did not finish in time (job {id})").into());
        }
        tokio::select! {
            () = ctx.stop.cancelled() => return Err(Failure::Interrupted),
            () = tokio::time::sleep(pause) => {}
        }
    }
}

fn finish(args: &AgentArgs, response: &Value) -> Outcome {
    args.out.json(response)?;
    if response.get("status") == Some(&json!("failed")) {
        let why = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the agent failed");
        eprintln!("error: {why}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Agent {
        #[command(flatten)]
        args: AgentArgs,
    }

    #[test]
    fn flags_become_the_rest_body() {
        let parsed = Agent::try_parse_from([
            "x",
            "find",
            "founders",
            "--urls",
            "https://a.test,https://b.test",
            "--schema",
            "{\"type\":\"object\"}",
            "--max-credits",
            "9",
            "--effort",
            "low",
            "--toolkits",
            "npm",
            "--max-calls",
            "3",
            "--thread",
            "t",
            "--approve",
            "a1",
            "--call-ids",
            "c1,c2",
            "--always",
        ])
        .unwrap();
        assert_eq!(
            body(&parsed.args, "find founders").unwrap(),
            json!({"prompt": "find founders", "urls": ["https://a.test", "https://b.test"],
                "schema": {"type": "object"}, "effort": "low", "threadId": "t", "maxCredits": 9,
                "exchange": {"toolkits": ["npm"], "maxCalls": 3,
                    "approve": {"approvalId": "a1", "callIds": ["c1", "c2"], "always": true}}})
        );
        assert!(Agent::try_parse_from(["x", "p", "--approve", "a"]).is_err());
        assert!(Agent::try_parse_from(["x"]).is_err());
    }
}
