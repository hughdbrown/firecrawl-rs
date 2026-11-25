//! `ferrocrawl interact`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::anyhow;
use fc_mcp::api::{ApiRequest, segment};
use serde_json::{Map, Value, json};

use super::{Ctx, Outcome, Output, is_job_id, put, state_dir, write_file};

#[derive(Debug, clap::Args)]
pub struct InteractArgs {
    /// `[SCRAPE-ID] PROMPT...`, or `stop [SCRAPE-ID]`.
    args: Vec<String>,
    /// Code to run in the browser sandbox.
    #[arg(long, short = 'c', conflicts_with = "prompt")]
    code: Option<String>,
    /// Prompt (alternative to the positional argument).
    #[arg(long, short = 'p')]
    prompt: Option<String>,
    /// Scrape to continue (default: the last one).
    #[arg(long, short = 's')]
    scrape_id: Option<String>,
    /// Run the code with Node.js (the default).
    #[arg(long, conflicts_with_all = ["python", "bash"])]
    node: bool,
    /// Run the code with Python.
    #[arg(long, conflicts_with = "bash")]
    python: bool,
    /// Run the code with Bash.
    #[arg(long)]
    bash: bool,
    /// Time limit in seconds (1-300).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=300))]
    timeout: Option<u32>,
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

fn session_file() -> Option<PathBuf> {
    Some(state_dir()?.join("interact-session.json"))
}

/// Remember the last scrape, so `interact` can continue it without an ID.
pub fn remember(scrape_id: &str, url: &str) {
    let Some(file) = session_file() else {
        return;
    };
    crate::engine::private_parent(&file.display().to_string());
    let session = json!({ "scrapeId": scrape_id, "url": url });
    if let Err(e) = write_file(&file, session.to_string().as_bytes()) {
        tracing::debug!("remembering the scrape: {e:#}");
    }
}

fn last_scrape() -> Option<String> {
    let text = std::fs::read_to_string(session_file()?).ok()?;
    let session: Value = serde_json::from_str(&text).ok()?;
    Some(session.get("scrapeId")?.as_str()?.to_string())
}

fn forget() {
    if let Some(file) = session_file() {
        let _ = std::fs::remove_file(file);
    }
}

pub async fn run(ctx: &Ctx, args: InteractArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: InteractArgs) -> Outcome {
    let mut words = args.args.as_slice();
    let stop = words.first().is_some_and(|w| w == "stop") && words.len() <= 2;
    if stop {
        words = &words[1..];
    }
    let positional = words.first().filter(|w| is_job_id(w)).cloned();
    if positional.is_some() || stop {
        words = words.get(1..).unwrap_or_default();
    }
    let given = args.scrape_id.or(positional);
    let Some(id) = given.or_else(last_scrape) else {
        return Err(
            anyhow!("no scrape to continue: scrape a URL first, or pass --scrape-id").into(),
        );
    };
    let path = format!(
        "/v2/scrape/{}/interact",
        segment(&id).map_err(anyhow::Error::msg)?
    );
    if stop {
        let response = ctx.call(ApiRequest::delete(path)).await?;
        if last_scrape().as_deref() == Some(id.as_str()) {
            forget();
        }
        if args.json {
            args.out.json(&response)?;
        } else {
            args.out.write(&format!("Session stopped ({id})"))?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let prompt = args
        .prompt
        .or_else(|| (!words.is_empty()).then(|| words.join(" ")));
    let mut body = Map::new();
    match (args.code, prompt) {
        (Some(code), _) => {
            body.insert("code".into(), json!(code));
            let language = match (args.python, args.bash) {
                (true, _) => "python",
                (_, true) => "bash",
                _ => "node",
            };
            body.insert("language".into(), json!(language));
        }
        (None, Some(prompt)) => {
            body.insert("prompt".into(), json!(prompt));
        }
        (None, None) => return Err(anyhow!("give a prompt, or --code").into()),
    }
    put(&mut body, "timeout", args.timeout);
    eprintln!("Using scrape {id}");
    let response = ctx
        .call(ApiRequest::post(path, &Value::Object(body)))
        .await?;
    if args.json {
        args.out.json(&response)?;
        return Ok(ExitCode::SUCCESS);
    }
    let text = |key: &str| response.get(key).and_then(Value::as_str);
    for (label, key) in [
        ("Live View", "liveViewUrl"),
        ("Interactive Live View", "interactiveLiveViewUrl"),
    ] {
        if let Some(url) = text(key) {
            eprintln!("{label}: {url}");
        }
    }
    if let Some(stderr) = text("stderr").filter(|s| !s.is_empty()) {
        eprintln!("{}", stderr.trim_end());
    }
    let output = ["output", "stdout", "result"]
        .iter()
        .find_map(|key| text(key).filter(|s| !s.is_empty()));
    if let Some(output) = output {
        args.out.write(output)?;
    }
    Ok(ExitCode::SUCCESS)
}
