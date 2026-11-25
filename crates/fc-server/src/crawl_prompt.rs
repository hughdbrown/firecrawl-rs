//! Crawl `prompt` and `POST /v2/crawl/params-preview`.
//!
//! The model proposes crawl options from the caller's own words; it never sees page content. Its
//! proposal is fenced in three ways:
//!
//! - **Explicit fields win.** A field present in the request is never replaced.
//! - **It can't widen scope on its own.** `crawlEntireDomain`, `allowExternalLinks` and
//!   `allowSubdomains` are only taken when the caller's prompt itself talks about them
//!   ([`corroborated`]); otherwise the default (the narrower scope) stays. The URL, robots
//!   options, webhook, headers and scrape options can't be derived at all, and `limit` can only
//!   go down.
//! - **It is re-validated** as if the caller had sent it: parsing, pattern limits, security
//!   profile and budgets.

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use fc_core::jobs::CrawlRequest;
use fc_core::{FcError, FcResult};
use fc_crawl::CrawlPlan;
use fc_llm::{DerivedCrawlParams, LlmError, LlmRuntime, UsageMeter, derive_crawl_params};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{ApiError, AppState, parse_json};

/// The documented 500.
const FAILED: &str = "Failed to process natural language prompt";
/// The contract's default `limit`.
const DEFAULT_LIMIT: u64 = 10_000;

fn runtime(state: &AppState) -> FcResult<&LlmRuntime> {
    state.scraper.llm().ok_or_else(|| {
        FcError::unavailable(
            "The LLM endpoint needed by `prompt`",
            "set `llm.enabled = true` and `llm.model` in ferrocrawl.toml",
        )
        .with_details(json!({ "feature": "prompt" }))
    })
}

/// Whether the caller's own prompt asks for a wider scope. The model's word is not enough.
fn corroborated(prompt: &str, words: &[&str]) -> bool {
    let prompt = prompt.to_lowercase();
    // shortcut: ambiguous English negation cannot widen scope; use explicit flags for exceptions.
    if prompt.split(|c: char| !c.is_alphabetic()).any(|word| {
        matches!(
            word,
            "no" | "not" | "never" | "without" | "don" | "avoid" | "exclude" | "except"
        )
    }) {
        return false;
    }
    words.iter().any(|word| prompt.contains(word))
}

/// Drop what the caller's words don't support and bound the rest.
fn constrain(mut derived: DerivedCrawlParams, url: &Url, prompt: &str) -> DerivedCrawlParams {
    let keep = |flag: &mut Option<bool>, words: &[&str]| {
        if *flag == Some(true) && !corroborated(prompt, words) {
            *flag = None;
        }
    };
    keep(
        &mut derived.crawl_entire_domain,
        &[
            "entire", "whole", "all ", "every", "full ", "domain", "site",
        ],
    );
    keep(
        &mut derived.allow_external_links,
        &[
            "external",
            "outbound",
            "other site",
            "other domain",
            "other website",
            "off-site",
        ],
    );
    keep(&mut derived.allow_subdomains, &["subdomain", "sub-domain"]);
    derived.limit = derived.limit.map(|limit| limit.min(DEFAULT_LIMIT));
    if !derived.include_paths.is_empty() {
        // Patterns judge the start page too (documented: a start URL outside its own patterns
        // gives an empty crawl). The caller named that page, so it always matches.
        let start = format!("^{}$", regex::escape(url.path()));
        if !derived.include_paths.contains(&start) {
            derived.include_paths.push(start);
        }
    }
    derived.exclude_paths.retain(|pattern| {
        regex::Regex::new(pattern).is_ok_and(|pattern| !pattern.is_match(url.path()))
    });
    derived
}

async fn derive(state: &AppState, url: &Url, prompt: &str) -> FcResult<DerivedCrawlParams> {
    let llm = runtime(state)?;
    let meter = UsageMeter::new();
    let client = llm.client(&meter);
    let settings = llm.settings();
    let work = derive_crawl_params(&client, url.as_str(), prompt, &settings);
    let outcome = tokio::select! {
        () = state.shutdown.cancelled() => {
            return Err(FcError::internal("the server is shutting down"));
        }
        outcome = work => outcome,
    };
    match outcome {
        Ok(outcome) => {
            for warning in &outcome.warnings {
                tracing::debug!("{warning}");
            }
            Ok(constrain(outcome.value, url, prompt))
        }
        Err(LlmError::NonConforming { .. }) => Err(FcError::internal(FAILED)),
        Err(error) => Err(error.into()),
    }
}

/// `POST /v2/crawl/params-preview`.
pub(crate) async fn preview(
    State(state): State<AppState>,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let (url, prompt) = fc_wire::parse_crawl_preview_request(&parse_json(body)?)?;
    let derived = derive(&state, &url, &prompt).await?;
    let mut data = derived.preview_json(url.as_str());
    if let Some(delay) = derived.delay {
        // The preview reports milliseconds (CONFLICTS C-045); `POST /v2/crawl` takes seconds.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "sanitized to at most an hour"
        )]
        let millis = (delay * 1000.0).round() as i64;
        data["delay"] = json!(millis);
    }
    Ok(axum::Json(json!({ "success": true, "data": data })))
}

/// Add derived options to a crawl request body, leaving explicit fields alone.
fn merge(body: &mut Map<String, Value>, derived: &DerivedCrawlParams, url: &Url) {
    let full_url = body.get("regexOnFullURL") == Some(&Value::Bool(true));
    let Value::Object(proposal) = derived.preview_json(url.as_str()) else {
        return;
    };
    for (name, mut value) in proposal {
        if body.get(&name).is_some_and(|v| !v.is_null()) {
            continue;
        }
        if full_url && matches!(name.as_str(), "includePaths" | "excludePaths") {
            // The patterns were written for paths; make them match the whole URL.
            for pattern in value.as_array_mut().into_iter().flatten() {
                if let Some(rest) = pattern.as_str().and_then(|p| p.strip_prefix('^')) {
                    *pattern = json!(format!("^https?://[^/]+{rest}"));
                }
            }
        }
        body.insert(name, value);
    }
}

/// Resolve `request.prompt` into options: the merged body (stored with the job), the request it
/// parses to, and its plan.
pub(crate) async fn apply(
    state: &AppState,
    mut body: Value,
    request: &CrawlRequest,
) -> FcResult<(Value, CrawlRequest, CrawlPlan)> {
    let prompt = request.prompt.as_deref().unwrap_or_default();
    if request.scrape_options.zero_data_retention {
        let llm = runtime(state)?;
        llm.require_zdr(&llm.endpoint())?;
    }
    let derived = derive(state, &request.url, prompt).await?;
    if let Some(body) = body.as_object_mut() {
        merge(body, &derived, &request.url);
    }
    // Options that don't validate are the model's fault, not the caller's.
    let invalid = |e: FcError| {
        tracing::debug!(error = %e, "derived crawl options are invalid");
        FcError::internal(FAILED)
    };
    let merged = fc_wire::parse_crawl_request(&body).map_err(invalid)?;
    let plan = CrawlPlan::new(&merged, &state.config).map_err(invalid)?;
    Ok((body, merged, plan))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url() -> Url {
        Url::parse("https://a.example/docs/start").unwrap()
    }

    #[test]
    fn widening_needs_the_callers_own_words() {
        let wide = DerivedCrawlParams {
            crawl_entire_domain: Some(true),
            allow_external_links: Some(true),
            allow_subdomains: Some(true),
            limit: Some(1_000_000),
            ..DerivedCrawlParams::default()
        };
        let out = constrain(wide.clone(), &url(), "only the blog posts");
        assert_eq!(
            (
                out.crawl_entire_domain,
                out.allow_external_links,
                out.allow_subdomains
            ),
            (None, None, None)
        );
        assert_eq!(out.limit, Some(DEFAULT_LIMIT));
        let out = constrain(
            wide,
            &url(),
            "Crawl the whole domain with its Subdomains and follow external links",
        );
        assert_eq!(
            (
                out.crawl_entire_domain,
                out.allow_external_links,
                out.allow_subdomains
            ),
            (Some(true), Some(true), Some(true))
        );
        // Narrowing is always allowed.
        let narrow = DerivedCrawlParams {
            allow_external_links: Some(false),
            ..DerivedCrawlParams::default()
        };
        assert_eq!(
            constrain(narrow, &url(), "p").allow_external_links,
            Some(false)
        );
    }

    #[test]
    fn a_negated_scope_request_cannot_be_widened_by_the_model() {
        for prompt in [
            "Do not follow external links or subdomains; stay inside this site",
            "Never crawl the entire domain",
            "Don't visit external links",
            "Crawl the blog without subdomains",
        ] {
            let wide = DerivedCrawlParams {
                crawl_entire_domain: Some(true),
                allow_external_links: Some(true),
                allow_subdomains: Some(true),
                ..DerivedCrawlParams::default()
            };
            let out = constrain(wide, &url(), prompt);
            assert_eq!(
                (
                    out.crawl_entire_domain,
                    out.allow_external_links,
                    out.allow_subdomains
                ),
                (None, None, None),
                "{prompt}"
            );
        }
    }

    #[test]
    fn the_start_page_stays_in_scope() {
        let derived = DerivedCrawlParams {
            include_paths: vec!["^/blog/.*".into()],
            exclude_paths: vec!["^/docs".into(), "^/admin".into()],
            ..DerivedCrawlParams::default()
        };
        let out = constrain(derived, &url(), "the blog");
        assert_eq!(out.include_paths, ["^/blog/.*", "^/docs/start$"]);
        assert_eq!(out.exclude_paths, ["^/admin"]);
    }

    #[test]
    fn explicit_fields_are_never_replaced() {
        let derived = DerivedCrawlParams {
            include_paths: vec!["^/blog/.*".into()],
            limit: Some(5),
            allow_subdomains: Some(true),
            ..DerivedCrawlParams::default()
        };
        let mut body = json!({"url": "https://a.example/docs/start", "limit": 2,
                              "allowSubdomains": false, "includePaths": null,
                              "regexOnFullURL": true});
        merge(body.as_object_mut().unwrap(), &derived, &url());
        assert_eq!(body["url"], "https://a.example/docs/start");
        assert_eq!(body["limit"], 2);
        assert_eq!(body["allowSubdomains"], false);
        assert_eq!(body["includePaths"], json!(["^https?://[^/]+/blog/.*"]));
    }
}
