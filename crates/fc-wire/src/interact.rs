//! Interact requests (`PROMPT.md` §2.7): scrape-bound calls, standalone sessions and code runs.
//!
//! The docs-only fields (`zeroDataRetention`, `url`, `recordSession`) are parsed here; which
//! combination is refused, and how, depends on the session's mode and is decided by the service.

use std::time::Duration;

use fc_core::sandbox::{CodeLanguage, CodeRun};
use fc_core::scrape::{Location, Profile};
use fc_core::{FcError, FcResult};
use serde_json::{Map, Value};
use url::Url;

const MAX_CODE: usize = 100_000;
const MAX_PROMPT: usize = 10_000;
const DEFAULT_TIMEOUT: u64 = 30;

/// What a call asks the session to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractWork {
    Code(CodeRun),
    Prompt { task: String, timeout: Duration },
}

/// `POST /v2/scrape/{jobId}/interact`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractRequest {
    pub work: InteractWork,
    pub zero_data_retention: bool,
    pub record_session: bool,
    /// The body carries a `profile`, which only the scrape may set.
    pub has_profile: bool,
    /// Page for a fresh session when the scrape has no replay context.
    pub url: Option<Url>,
}

/// `POST /v2/interact`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRequest {
    pub ttl: Duration,
    /// `None`: the operator's default.
    pub activity_ttl: Option<Duration>,
    pub stream_web_view: bool,
    pub block_ads: bool,
    pub profile: Option<Profile>,
    pub location: Option<Location>,
    pub zero_data_retention: bool,
    pub record_session: bool,
}

fn object(body: &Value) -> FcResult<&Map<String, Value>> {
    body.as_object()
        .ok_or_else(|| FcError::bad_request("Bad Request: the body must be a JSON object"))
}

fn flag(body: &Map<String, Value>, name: &str, default: bool) -> FcResult<bool> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(FcError::bad_request(format!("{name} must be a boolean"))),
    }
}

fn seconds(body: &Map<String, Value>, name: &str, min: u64, max: u64) -> FcResult<Option<u64>> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .map(Some)
            .ok_or_else(|| {
                FcError::bad_request(format!("{name} must be an integer between {min} and {max}"))
            }),
    }
}

/// A string field of 1 to `max` characters.
fn text<'a>(body: &'a Map<String, Value>, name: &str, max: usize) -> FcResult<Option<&'a str>> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= max => {
            Ok(Some(value))
        }
        Some(_) => Err(FcError::bad_request(format!(
            "{name} must be a string of 1 to {max} characters"
        ))),
    }
}

fn language(body: &Map<String, Value>, default: CodeLanguage) -> FcResult<CodeLanguage> {
    match body.get("language") {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(name)) => CodeLanguage::parse(name),
        Some(_) => CodeLanguage::parse(""),
    }
}

fn timeout(body: &Map<String, Value>) -> FcResult<Duration> {
    Ok(Duration::from_secs(
        seconds(body, "timeout", 1, 300)?.unwrap_or(DEFAULT_TIMEOUT),
    ))
}

/// Parse a scrape-bound interact body: `code` or `prompt`, never both.
///
/// # Errors
/// 400 naming the field.
pub fn parse_interact_request(body: &Value) -> FcResult<InteractRequest> {
    let body = object(body)?;
    let timeout = timeout(body)?;
    let code = text(body, "code", MAX_CODE)?;
    let prompt = text(body, "prompt", MAX_PROMPT)?;
    // The language is validated even for a prompt, which the pinned SDKs send it with.
    let language = language(body, CodeLanguage::Node)?;
    let work = match (code, prompt) {
        (Some(_), Some(_)) => {
            return Err(FcError::bad_request(
                "Provide either `code` or `prompt`, not both.",
            ));
        }
        (Some(code), None) => InteractWork::Code(CodeRun {
            language,
            code: code.to_string(),
            timeout,
        }),
        (None, Some(task)) => InteractWork::Prompt {
            task: task.to_string(),
            timeout,
        },
        (None, None) => {
            return Err(FcError::bad_request(
                "Either `code` or `prompt` must be provided.",
            ));
        }
    };
    let url = match body.get("url") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_str()
                .and_then(|u| Url::parse(u).ok())
                .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
                .ok_or_else(|| FcError::bad_request("url must be an http(s) URL"))?,
        ),
    };
    Ok(InteractRequest {
        work,
        zero_data_retention: flag(body, "zeroDataRetention", false)?,
        record_session: flag(body, "recordSession", false)?,
        has_profile: body.get("profile").is_some_and(|p| !p.is_null()),
        url,
    })
}

/// Parse a standalone session's `execute` body.
///
/// # Errors
/// 400 naming the field.
pub fn parse_execute_request(body: &Value) -> FcResult<CodeRun> {
    let body = object(body)?;
    let code =
        text(body, "code", MAX_CODE)?.ok_or_else(|| FcError::bad_request("code is required"))?;
    Ok(CodeRun {
        language: language(body, CodeLanguage::Node)?,
        code: code.to_string(),
        timeout: timeout(body)?,
    })
}

/// Parse a standalone session request.
///
/// # Errors
/// 400 naming the field.
pub fn parse_session_request(body: &Value) -> FcResult<SessionRequest> {
    let body = object(body)?;
    let profile = match body.get("profile") {
        None | Some(Value::Null) => None,
        Some(Value::Object(profile)) => Some(Profile {
            name: text(profile, "name", 128)
                .ok()
                .flatten()
                .ok_or_else(|| FcError::bad_request("profile.name must be 1-128 characters"))?
                .to_string(),
            save_changes: flag(profile, "saveChanges", true)?,
        }),
        Some(_) => return Err(FcError::bad_request("profile must be an object")),
    };
    let location = match body.get("location") {
        None | Some(Value::Null) => None,
        // The pinned schema allows `country` and nothing else here.
        Some(Value::Object(location)) if location.keys().all(|k| k == "country") => {
            let country = location
                .get("country")
                .and_then(Value::as_str)
                .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic()))
                .ok_or_else(|| {
                    FcError::bad_request("location.country must be an ISO 3166-1 alpha-2 code")
                })?;
            Some(Location {
                country: country.to_ascii_uppercase(),
                languages: Vec::new(),
            })
        }
        Some(_) => {
            return Err(FcError::bad_request(
                "location must be an object with only `country`",
            ));
        }
    };
    Ok(SessionRequest {
        ttl: Duration::from_secs(seconds(body, "ttl", 30, 3600)?.unwrap_or(300)),
        activity_ttl: seconds(body, "activityTtl", 10, 3600)?.map(Duration::from_secs),
        stream_web_view: flag(body, "streamWebView", true)?,
        block_ads: flag(body, "blockAds", true)?,
        profile,
        location,
        zero_data_retention: flag(body, "zeroDataRetention", false)?,
        record_session: flag(body, "recordSession", false)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refused(result: FcResult<impl std::fmt::Debug>, field: &str) {
        let error = result.unwrap_err();
        assert_eq!(error.code, fc_core::ErrorCode::BadRequest, "{field}");
        assert!(error.message.contains(field), "{}", error.message);
    }

    #[test]
    fn a_scrape_bound_call_is_code_or_a_prompt_never_both() {
        let code = parse_interact_request(&json!({"code": "await page.title()"})).unwrap();
        assert_eq!(
            code.work,
            InteractWork::Code(CodeRun {
                language: CodeLanguage::Node,
                code: "await page.title()".into(),
                timeout: Duration::from_secs(30),
            })
        );
        assert!(!code.zero_data_retention && !code.record_session && !code.has_profile);
        assert_eq!(code.url, None);
        let prompt = parse_interact_request(&json!({
            "prompt": "click", "language": "node", "timeout": 300, "origin": "sdk",
            "zeroDataRetention": true, "recordSession": false, "url": "https://a.test/x",
            "profile": {"name": "p"}, "somethingNew": 1
        }))
        .unwrap();
        assert_eq!(
            prompt.work,
            InteractWork::Prompt {
                task: "click".into(),
                timeout: Duration::from_secs(300)
            }
        );
        assert!(prompt.zero_data_retention && prompt.has_profile && !prompt.record_session);
        assert_eq!(prompt.url.unwrap().as_str(), "https://a.test/x");
        assert!(
            parse_interact_request(&json!({"code": "1", "recordSession": true}))
                .unwrap()
                .record_session
        );
        refused(
            parse_interact_request(&json!({"code": "1", "prompt": "x"})),
            "not both",
        );
        refused(parse_interact_request(&json!({})), "must be provided");
        refused(parse_interact_request(&json!([])), "JSON object");
    }

    #[test]
    fn fields_are_bounded_as_the_contract_says() {
        for (body, field) in [
            (json!({"code": ""}), "code"),
            (json!({"code": "x".repeat(100_001)}), "code"),
            (json!({"code": 1}), "code"),
            (json!({"prompt": "x".repeat(10_001)}), "prompt"),
            (json!({"code": "1", "language": "ruby"}), "language"),
            (json!({"code": "1", "language": 3}), "language"),
            (json!({"code": "1", "timeout": 0}), "timeout"),
            (json!({"code": "1", "timeout": 301}), "timeout"),
            (json!({"code": "1", "timeout": 1.5}), "timeout"),
            (json!({"code": "1", "url": "file:///etc/passwd"}), "url"),
            (json!({"code": "1", "url": 7}), "url"),
            (
                json!({"code": "1", "zeroDataRetention": "yes"}),
                "zeroDataRetention",
            ),
            (json!({"code": "1", "recordSession": 1}), "recordSession"),
        ] {
            refused(parse_interact_request(&body), field);
        }
        assert!(parse_interact_request(&json!({"code": "x".repeat(100_000)})).is_ok());
        let run = parse_execute_request(&json!({"code": "ls", "language": "bash", "timeout": 1}))
            .unwrap();
        assert_eq!(
            (run.language, run.timeout),
            (CodeLanguage::Bash, Duration::from_secs(1))
        );
        refused(parse_execute_request(&json!({"prompt": "x"})), "code");
        refused(
            parse_execute_request(&json!({"code": "1", "timeout": 999})),
            "timeout",
        );
    }

    #[test]
    fn a_session_request_has_the_contract_s_defaults_and_bounds() {
        let default = parse_session_request(&json!({"origin": "sdk", "integration": "x"})).unwrap();
        assert_eq!(
            default,
            SessionRequest {
                ttl: Duration::from_secs(300),
                activity_ttl: None,
                stream_web_view: true,
                block_ads: true,
                profile: None,
                location: None,
                zero_data_retention: false,
                record_session: false,
            }
        );
        let full = parse_session_request(&json!({
            "ttl": 30, "activityTtl": 3600, "streamWebView": false, "blockAds": false,
            "profile": {"name": "work", "saveChanges": false}, "location": {"country": "gb"},
            "zeroDataRetention": true, "recordSession": true
        }))
        .unwrap();
        assert_eq!(full.ttl, Duration::from_secs(30));
        assert_eq!(full.activity_ttl, Some(Duration::from_secs(3600)));
        assert!(!full.stream_web_view && !full.block_ads);
        assert_eq!(
            full.profile,
            Some(Profile {
                name: "work".into(),
                save_changes: false
            })
        );
        assert_eq!(full.location.unwrap().country, "GB");
        assert!(full.zero_data_retention && full.record_session);
        assert!(
            parse_session_request(&json!({"profile": {"name": "p"}}))
                .unwrap()
                .profile
                .unwrap()
                .save_changes
        );
        for (body, field) in [
            (json!({"ttl": 29}), "ttl"),
            (json!({"ttl": 3601}), "ttl"),
            (json!({"activityTtl": 9}), "activityTtl"),
            (json!({"streamWebView": "no"}), "streamWebView"),
            (json!({"profile": {}}), "profile.name"),
            (
                json!({"profile": {"name": "x".repeat(129)}}),
                "profile.name",
            ),
            (json!({"profile": "work"}), "profile"),
            (
                json!({"location": {"country": "Germany"}}),
                "location.country",
            ),
            (
                json!({"location": {"country": "DE", "languages": ["de"]}}),
                "location",
            ),
            (json!({"location": {}}), "location.country"),
        ] {
            refused(parse_session_request(&body), field);
        }
    }
}
