//! `ferrocrawl credit-usage`.

use std::process::ExitCode;

use fc_mcp::api::ApiRequest;
use serde_json::Value;

use super::{Ctx, Outcome, Output};

#[derive(Debug, clap::Args)]
pub struct UsageArgs {
    /// Print the REST response as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

pub async fn run(ctx: &Ctx, args: UsageArgs) -> (Outcome, bool) {
    let as_json = args.json;
    (run_inner(ctx, args).await, as_json)
}

async fn run_inner(ctx: &Ctx, args: UsageArgs) -> Outcome {
    let response = ctx.call(ApiRequest::get("/v2/team/credit-usage")).await?;
    if args.json || args.out.pretty || args.out.wants_json() {
        args.out.json(&response)?;
    } else {
        args.out
            .write(&readable(response.get("data").unwrap_or(&response)))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn readable(data: &Value) -> String {
    [
        ("remainingCredits", "Remaining"),
        ("planCredits", "Plan"),
        ("billingPeriodStart", "Period start"),
        ("billingPeriodEnd", "Period end"),
    ]
    .iter()
    .filter_map(|(key, label)| {
        let value = data.get(*key).filter(|v| !v.is_null())?;
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_string);
        Some(format!("{label}: {text}"))
    })
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
    #[test]
    fn usage_is_readable() {
        let data = serde_json::json!({"remainingCredits": 5, "planCredits": 10,
            "billingPeriodStart": "2026-11-01T00:00:00Z", "billingPeriodEnd": null});
        assert_eq!(
            super::readable(&data),
            "Remaining: 5\nPlan: 10\nPeriod start: 2026-11-01T00:00:00Z"
        );
    }
}
