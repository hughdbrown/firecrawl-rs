//! `ferrocrawl monitor`.

use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, anyhow, bail};
use fc_mcp::api::{ApiRequest, Query, segment};
use http::Method;
use serde_json::{Map, Value, json};

use super::{Ctx, Outcome, Output, list, put};

#[derive(Debug, clap::Args)]
pub struct MonitorArgs {
    #[command(subcommand)]
    command: MonitorCommand,
    /// Accepted for compatibility: the response is always JSON.
    #[arg(long, global = true, hide = true)]
    json: bool,
    /// Write output to a file instead of stdout.
    #[arg(long, short = 'o', global = true)]
    output: Option<PathBuf>,
    /// Pretty-print JSON output.
    #[arg(long, global = true)]
    pretty: bool,
}

#[derive(Debug, clap::Subcommand)]
enum MonitorCommand {
    /// Create a monitor from flags, or from a JSON file (`-` or piped stdin).
    Create(Box<CreateArgs>),
    List {
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        offset: Option<u32>,
    },
    Get {
        monitor_id: String,
    },
    /// Change a monitor with flags, or with a JSON file (`-` or piped stdin).
    Update(UpdateArgs),
    Delete {
        monitor_id: String,
    },
    /// Check now.
    Run {
        monitor_id: String,
    },
    /// List a monitor's checks.
    Checks {
        monitor_id: String,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        offset: Option<u32>,
        #[arg(long)]
        status: Option<String>,
    },
    /// Show one check and its pages.
    Check {
        monitor_id: String,
        check_id: String,
        /// Show pages with this status only, such as changed.
        #[arg(long)]
        page_status: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        skip: Option<u32>,
    },
}

#[derive(Debug, clap::Args)]
struct ScheduleArgs {
    /// Cron schedule, such as "*/30 * * * *".
    #[arg(long, conflicts_with = "schedule")]
    cron: Option<String>,
    /// Schedule in words, such as "every 30 minutes".
    #[arg(long)]
    schedule: Option<String>,
    #[arg(long)]
    timezone: Option<String>,
}

#[derive(Debug, clap::Args)]
struct CreateArgs {
    file: Option<PathBuf>,
    #[arg(long)]
    name: Option<String>,
    /// What changes to look for.
    #[arg(long)]
    goal: Option<String>,
    #[command(flatten)]
    when: ScheduleArgs,
    /// Page to scrape on each check.
    #[arg(long)]
    page: Option<String>,
    /// Comma-separated pages to scrape on each check.
    #[arg(long)]
    scrape_urls: Option<String>,
    /// Site to crawl on each check.
    #[arg(long)]
    crawl_url: Option<String>,
    /// Comma-separated search queries to run on each check; needs --goal.
    #[arg(long, requires = "goal")]
    queries: Option<String>,
    /// How far back searches look: 5m, 15m, 1h, 6h, 24h, 7d.
    #[arg(long, requires = "queries")]
    search_window: Option<String>,
    #[arg(long, requires = "queries", value_parser = clap::value_parser!(u32).range(1..=50))]
    max_results: Option<u32>,
    #[arg(long, requires = "queries")]
    include_domains: Option<String>,
    #[arg(long, requires = "queries")]
    exclude_domains: Option<String>,
    #[arg(long)]
    webhook_url: Option<String>,
    /// Comma-separated: monitor.page, monitor.check.completed.
    #[arg(long, requires = "webhook_url")]
    webhook_events: Option<String>,
    /// Comma-separated email recipients.
    #[arg(long)]
    email: Option<String>,
    #[arg(long)]
    retention_days: Option<u32>,
}

#[derive(Debug, clap::Args)]
struct UpdateArgs {
    monitor_id: String,
    file: Option<PathBuf>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    goal: Option<String>,
    #[command(flatten)]
    when: ScheduleArgs,
    #[arg(long, value_parser = ["active", "paused"])]
    state: Option<String>,
    #[arg(long)]
    retention_days: Option<u32>,
}

impl ScheduleArgs {
    fn value(&self) -> Option<Value> {
        let mut schedule = Map::new();
        put(&mut schedule, "cron", self.cron.clone());
        put(&mut schedule, "text", self.schedule.clone());
        if schedule.is_empty() && self.timezone.is_none() {
            return None;
        }
        put(&mut schedule, "timezone", self.timezone.clone());
        Some(Value::Object(schedule))
    }
}

impl CreateArgs {
    fn body(&self) -> anyhow::Result<Map<String, Value>> {
        let mut body = Map::new();
        put(&mut body, "name", self.name.clone());
        put(&mut body, "goal", self.goal.clone());
        put(&mut body, "schedule", self.when.value());
        put(&mut body, "retentionDays", self.retention_days);
        let mut targets = Vec::new();
        let mut pages: Vec<String> = self.page.iter().cloned().collect();
        pages.extend(self.scrape_urls.iter().flat_map(|raw| list(raw)));
        if !pages.is_empty() {
            targets.push(json!({ "type": "scrape", "urls": pages }));
        }
        if let Some(url) = &self.crawl_url {
            targets.push(json!({ "type": "crawl", "url": url }));
        }
        if let Some(queries) = &self.queries {
            let mut search = Map::new();
            search.insert("type".into(), json!("search"));
            search.insert("queries".into(), json!(list(queries)));
            put(&mut search, "searchWindow", self.search_window.clone());
            put(&mut search, "maxResults", self.max_results);
            for (key, raw) in [
                ("includeDomains", &self.include_domains),
                ("excludeDomains", &self.exclude_domains),
            ] {
                put(&mut search, key, raw.as_deref().map(list));
            }
            targets.push(Value::Object(search));
        }
        if !targets.is_empty() {
            body.insert("targets".into(), Value::Array(targets));
        }
        if let Some(url) = &self.webhook_url {
            let mut hook = Map::new();
            hook.insert("url".into(), json!(url));
            put(
                &mut hook,
                "events",
                self.webhook_events.as_deref().map(list),
            );
            body.insert("webhook".into(), Value::Object(hook));
        }
        if let Some(raw) = &self.email {
            let email = json!({ "enabled": true, "recipients": list(raw) });
            body.insert("notification".into(), json!({ "email": email }));
        }
        if !body.is_empty() && !body.contains_key("targets") {
            bail!("give a target: --page, --scrape-urls, --crawl-url or --queries");
        }
        Ok(body)
    }
}

impl UpdateArgs {
    fn body(&self) -> Map<String, Value> {
        let mut body = Map::new();
        put(&mut body, "name", self.name.clone());
        put(&mut body, "goal", self.goal.clone());
        put(&mut body, "schedule", self.when.value());
        put(&mut body, "status", self.state.clone());
        put(&mut body, "retentionDays", self.retention_days);
        body
    }
}

/// The payload from flags, from `file`, or piped in when there is neither.
fn payload(flags: Map<String, Value>, file: Option<&Path>) -> anyhow::Result<Value> {
    if !flags.is_empty() {
        if file.is_some() {
            bail!("use either flags or a JSON file, not both");
        }
        return Ok(Value::Object(flags));
    }
    let text = match file {
        Some(path) if path.as_os_str() != "-" => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
        None if std::io::stdin().is_terminal() => {
            bail!("give flags, a JSON file, or JSON on stdin")
        }
        _ => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading stdin")?;
            text
        }
    };
    serde_json::from_str(&text).context("the monitor is not valid JSON")
}

fn at(monitor: &str, rest: &str) -> anyhow::Result<String> {
    let id = segment(monitor).map_err(|e| anyhow!(e))?;
    Ok(format!("/v2/monitor/{id}{rest}"))
}

fn paged(path: &str, parameters: &[(&str, Option<Value>)]) -> ApiRequest {
    let query = parameters.iter().fold(Query::default(), |q, (key, value)| {
        q.add(key, value.as_ref())
    });
    ApiRequest::get(query.on(path))
}

fn request(command: &MonitorCommand) -> anyhow::Result<ApiRequest> {
    let n = |value: &Option<u32>| value.map(|v| json!(v));
    let s = |value: &Option<String>| value.as_ref().map(|v| json!(v));
    Ok(match command {
        MonitorCommand::Create(args) => {
            let body = payload(args.body()?, args.file.as_deref())?;
            ApiRequest::post("/v2/monitor", &body)
        }
        MonitorCommand::List { limit, offset } => {
            paged("/v2/monitor", &[("limit", n(limit)), ("offset", n(offset))])
        }
        MonitorCommand::Get { monitor_id } => ApiRequest::get(at(monitor_id, "")?),
        MonitorCommand::Update(args) => {
            let path = at(&args.monitor_id, "")?;
            let body = payload(args.body(), args.file.as_deref())?;
            ApiRequest::with_json(Method::PATCH, path, &body)
        }
        MonitorCommand::Delete { monitor_id } => ApiRequest::delete(at(monitor_id, "")?),
        MonitorCommand::Run { monitor_id } => ApiRequest::post_empty(at(monitor_id, "/run")?),
        MonitorCommand::Checks {
            monitor_id,
            limit,
            offset,
            status,
        } => paged(
            &at(monitor_id, "/checks")?,
            &[
                ("limit", n(limit)),
                ("offset", n(offset)),
                ("status", s(status)),
            ],
        ),
        MonitorCommand::Check {
            monitor_id,
            check_id,
            page_status,
            limit,
            skip,
        } => {
            let check = segment(check_id).map_err(|e| anyhow!(e))?;
            paged(
                &at(monitor_id, &format!("/checks/{check}"))?,
                &[
                    ("limit", n(limit)),
                    ("skip", n(skip)),
                    ("status", s(page_status)),
                ],
            )
        }
    })
}

pub async fn run(ctx: &Ctx, args: MonitorArgs) -> (Outcome, bool) {
    let as_json = args.json;
    let outcome = async {
        let request = ctx.blocking(move || request(&args.command)).await?;
        let response = ctx.call(request).await?;
        let out = Output {
            output: args.output,
            pretty: args.pretty,
        };
        out.json(&response)?;
        Ok(ExitCode::SUCCESS)
    }
    .await;
    (outcome, as_json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Monitor {
        #[command(flatten)]
        args: MonitorArgs,
    }

    fn parse(args: &[&str]) -> Result<MonitorCommand, clap::Error> {
        Monitor::try_parse_from(std::iter::once("x").chain(args.iter().copied()))
            .map(|m| m.args.command)
    }

    fn made(args: &[&str]) -> (String, String, Value) {
        let request = request(&parse(args).unwrap()).unwrap();
        let body = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        (request.method.to_string(), request.path, body)
    }

    #[test]
    fn create_flags_become_the_rest_body() {
        let (method, path, body) = made(&[
            "create",
            "--name",
            "n",
            "--goal",
            "g",
            "--schedule",
            "every 30 minutes",
            "--timezone",
            "UTC",
            "--page",
            "https://a.test",
            "--scrape-urls",
            "https://b.test,https://c.test",
            "--crawl-url",
            "https://d.test",
            "--queries",
            "x,y",
            "--max-results",
            "5",
            "--webhook-url",
            "https://h.test",
            "--webhook-events",
            "monitor.page",
            "--email",
            "a@x.test",
            "--retention-days",
            "7",
        ]);
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/v2/monitor"));
        assert_eq!(
            body,
            json!({"name": "n", "goal": "g", "schedule": {"text": "every 30 minutes", "timezone": "UTC"},
                "targets": [{"type": "scrape", "urls": ["https://a.test", "https://b.test", "https://c.test"]},
                    {"type": "crawl", "url": "https://d.test"},
                    {"type": "search", "queries": ["x", "y"], "maxResults": 5}],
                "webhook": {"url": "https://h.test", "events": ["monitor.page"]},
                "notification": {"email": {"enabled": true, "recipients": ["a@x.test"]}},
                "retentionDays": 7})
        );
    }

    #[test]
    fn every_command_uses_its_pinned_operation() {
        for (args, method, path) in [
            (
                &["list", "--limit", "20"][..],
                "GET",
                "/v2/monitor?limit=20",
            ),
            (&["get", "m"][..], "GET", "/v2/monitor/m"),
            (
                &["update", "m", "--state", "paused"][..],
                "PATCH",
                "/v2/monitor/m",
            ),
            (&["delete", "m"][..], "DELETE", "/v2/monitor/m"),
            (&["run", "m"][..], "POST", "/v2/monitor/m/run"),
            (
                &["checks", "m", "--offset", "2"][..],
                "GET",
                "/v2/monitor/m/checks?offset=2",
            ),
            (
                &["check", "m", "c", "--page-status", "changed"][..],
                "GET",
                "/v2/monitor/m/checks/c?status=changed",
            ),
        ] {
            let (got_method, got_path, _) = made(args);
            assert_eq!((got_method.as_str(), got_path.as_str()), (method, path));
        }
        assert_eq!(
            made(&["update", "m", "--state", "paused"]).2,
            json!({"status": "paused"})
        );
    }

    #[test]
    fn mistakes_are_refused() {
        for args in [
            &["create", "--cron", "* * * * *", "--schedule", "daily"][..],
            &["create", "--queries", "x"][..],
            &["update", "m", "--state", "gone"][..],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        assert!(request(&parse(&["create", "--name", "n"]).unwrap()).is_err());
        assert!(request(&parse(&["get", ".."]).unwrap()).is_err());
        assert!(request(&parse(&["update", "m", "f.json", "--name", "n"]).unwrap()).is_err());
    }
}
