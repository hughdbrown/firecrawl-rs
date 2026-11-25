//! `ferrocrawl feedback` and `ferrocrawl search-feedback`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, anyhow, bail};
use fc_mcp::api::{ApiRequest, segment};
use serde_json::{Map, Value, json};

use super::{Ctx, Outcome, Output, json_arg, list, put};

#[derive(Debug, clap::Args)]
pub struct FeedbackArgs {
    /// Endpoint the job ran on.
    #[arg(value_parser = ["search", "scrape", "parse", "map"])]
    endpoint: String,
    job_id: String,
    #[command(flatten)]
    rating: RatingArgs,
    /// Comma-separated issue codes, or a JSON array.
    #[arg(long)]
    issues: Option<String>,
    /// Comma-separated tags, or a JSON array.
    #[arg(long)]
    tags: Option<String>,
    /// Short feedback in words.
    #[arg(long)]
    note: Option<String>,
    /// Relevant URL, for scrape or parse.
    #[arg(long)]
    url: Option<String>,
    /// Comma-separated page numbers, or a JSON array.
    #[arg(long)]
    page_numbers: Option<String>,
    /// Small JSON object with extra context.
    #[arg(long)]
    metadata: Option<String>,
    /// File with the metadata object.
    #[arg(long)]
    metadata_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct SearchFeedbackArgs {
    /// The `id` of a search response.
    search_id: String,
    #[command(flatten)]
    rating: RatingArgs,
}

#[derive(Debug, clap::Args)]
pub struct RatingArgs {
    #[arg(long, value_parser = ["good", "partial", "bad"])]
    rating: String,
    /// Useful results as source:position (web:1,news:2), or a JSON array.
    #[arg(long)]
    valuable_results: Option<String>,
    /// Comma-separated URLs, or a JSON array of {url, reason}.
    #[arg(long)]
    valuable_sources: Option<String>,
    /// Missing topics (repeatable), or a JSON array of {topic, description}.
    #[arg(long, num_args = 1..)]
    missing_content: Vec<String>,
    /// How the query or the search could be better.
    #[arg(long)]
    query_suggestions: Option<String>,
    /// Print nothing.
    #[arg(long)]
    silent: bool,
    /// Accepted for compatibility: the response is always JSON.
    #[arg(long, hide = true)]
    json: bool,
    #[command(flatten)]
    out: Output,
}

/// A JSON array, or `each` applied to comma-separated text.
fn array(
    raw: &str,
    name: &str,
    each: impl Fn(&str) -> anyhow::Result<Value>,
) -> anyhow::Result<Value> {
    if raw.trim_start().starts_with('[') {
        return serde_json::from_str(raw).with_context(|| format!("--{name} is not valid JSON"));
    }
    list(raw).iter().map(|item| each(item)).collect()
}

fn text(item: &str) -> anyhow::Result<Value> {
    Ok(json!(item))
}

fn number(item: &str) -> anyhow::Result<Value> {
    let n: u32 = item
        .parse()
        .with_context(|| format!("`{item}` is not a number"))?;
    Ok(json!(n))
}

fn position(item: &str) -> anyhow::Result<Value> {
    let Some((source, at)) = item.split_once(':') else {
        bail!("`{item}` is not source:position, such as web:1");
    };
    Ok(json!({ "source": source, "position": number(at)? }))
}

impl RatingArgs {
    fn body(&self) -> anyhow::Result<Map<String, Value>> {
        let mut body = Map::new();
        body.insert("rating".into(), json!(self.rating));
        if let Some(raw) = &self.valuable_results {
            body.insert(
                "valuableResults".into(),
                array(raw, "valuable-results", position)?,
            );
        }
        if let Some(raw) = &self.valuable_sources {
            let source = |url: &str| Ok(json!({ "url": url }));
            body.insert(
                "valuableSources".into(),
                array(raw, "valuable-sources", source)?,
            );
        }
        match self.missing_content.as_slice() {
            [] => {}
            [raw] if raw.trim_start().starts_with('[') => {
                body.insert(
                    "missingContent".into(),
                    array(raw, "missing-content", text)?,
                );
            }
            topics => {
                let topics: Vec<Value> = topics.iter().map(|t| json!({ "topic": t })).collect();
                body.insert("missingContent".into(), Value::Array(topics));
            }
        }
        put(
            &mut body,
            "querySuggestions",
            self.query_suggestions.clone(),
        );
        Ok(body)
    }
}

impl FeedbackArgs {
    fn body(&self) -> anyhow::Result<Value> {
        let mut body = self.rating.body()?;
        body.insert("endpoint".into(), json!(self.endpoint));
        body.insert("jobId".into(), json!(self.job_id));
        for (key, name, raw) in [
            ("issues", "issues", &self.issues),
            ("tags", "tags", &self.tags),
        ] {
            if let Some(raw) = raw {
                body.insert(key.into(), array(raw, name, text)?);
            }
        }
        if let Some(raw) = &self.page_numbers {
            body.insert("pageNumbers".into(), array(raw, "page-numbers", number)?);
        }
        put(&mut body, "note", self.note.clone());
        put(&mut body, "url", self.url.clone());
        let metadata = json_arg(
            self.metadata.as_deref(),
            self.metadata_file.as_deref(),
            "metadata",
        )?;
        if metadata.as_ref().is_some_and(|m| !m.is_object()) {
            bail!("--metadata must be a JSON object");
        }
        put(&mut body, "metadata", metadata);
        Ok(Value::Object(body))
    }
}

fn opted_out() -> bool {
    std::env::var("FIRECRAWL_NO_ENDPOINT_FEEDBACK").is_ok_and(|v| v == "1")
}

pub async fn run(ctx: &Ctx, args: FeedbackArgs) -> (Outcome, bool) {
    if opted_out() {
        return (Ok(ExitCode::SUCCESS), false);
    }
    let outcome = match args.body() {
        Ok(body) => send(ctx, "/v2/feedback", &body, &args.rating).await,
        Err(e) => Err(e.into()),
    };
    (outcome, args.rating.json)
}

pub async fn search(ctx: &Ctx, args: SearchFeedbackArgs) -> (Outcome, bool) {
    if opted_out() {
        return (Ok(ExitCode::SUCCESS), false);
    }
    let outcome = async {
        let id = segment(&args.search_id).map_err(|e| anyhow!(e))?;
        let body = Value::Object(args.rating.body()?);
        send(
            ctx,
            &format!("/v2/search/{id}/feedback"),
            &body,
            &args.rating,
        )
        .await
    }
    .await;
    (outcome, args.rating.json)
}

async fn send(ctx: &Ctx, path: &str, body: &Value, args: &RatingArgs) -> Outcome {
    let response = ctx.call(ApiRequest::post(path, body)).await?;
    if !args.silent {
        args.out.json(&response)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Feedback {
        #[command(flatten)]
        args: FeedbackArgs,
    }

    fn parse(args: &[&str]) -> Result<FeedbackArgs, clap::Error> {
        Feedback::try_parse_from(std::iter::once("x").chain(args.iter().copied())).map(|f| f.args)
    }

    #[test]
    fn flags_become_the_rest_body() {
        let args = parse(&[
            "scrape",
            "ID",
            "--rating",
            "partial",
            "--issues",
            "missing_markdown",
            "--tags",
            "[\"docs\"]",
            "--note",
            "n",
            "--page-numbers",
            "1,2",
            "--valuable-results",
            "web:1,news:2",
            "--valuable-sources",
            "https://a.test",
            "--missing-content",
            "prices",
            "--metadata",
            "{\"a\":1}",
        ])
        .unwrap();
        assert_eq!(
            args.body().unwrap(),
            json!({"endpoint": "scrape", "jobId": "ID", "rating": "partial",
                "issues": ["missing_markdown"], "tags": ["docs"], "note": "n", "pageNumbers": [1, 2],
                "valuableResults": [{"source": "web", "position": 1}, {"source": "news", "position": 2}],
                "valuableSources": [{"url": "https://a.test"}], "missingContent": [{"topic": "prices"}],
                "metadata": {"a": 1}})
        );
    }

    #[test]
    fn mistakes_are_refused() {
        assert!(parse(&["crawl", "ID", "--rating", "good"]).is_err());
        assert!(parse(&["scrape", "ID"]).is_err(), "a rating is required");
        for extra in [
            ["--valuable-results", "web"],
            ["--valuable-results", "web:x"],
            ["--page-numbers", "one"],
            ["--metadata", "[]"],
            ["--tags", "[oops"],
        ] {
            let args = [&["scrape", "ID", "--rating", "bad"][..], &extra[..]].concat();
            assert!(parse(&args).unwrap().body().is_err(), "{extra:?}");
        }
    }
}
