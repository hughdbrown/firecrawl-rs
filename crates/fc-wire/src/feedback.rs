//! Search feedback (`POST /v2/search/{jobId}/feedback`).

use fc_core::{FcError, FcResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// How useful a result was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rating {
    Good,
    Partial,
    Bad,
}

impl Rating {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Partial => "partial",
            Self::Bad => "bad",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuableSource {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuableResult {
    pub source: String,
    pub position: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissingContent {
    pub topic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A validated feedback submission; serializes with the wire names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchFeedback {
    pub rating: Rating,
    #[serde(default)]
    pub valuable_sources: Vec<ValuableSource>,
    #[serde(default)]
    pub valuable_results: Vec<ValuableResult>,
    #[serde(default)]
    pub missing_content: Vec<MissingContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_suggestions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<String>,
}

const MAX_LABEL: usize = 200;

fn at_most(what: &str, text: Option<&str>, max: usize) -> FcResult<()> {
    if text.is_some_and(|t| t.chars().count() > max) {
        return Err(FcError::bad_request(format!(
            "{what} must be at most {max} characters"
        )));
    }
    Ok(())
}

fn count(what: &str, len: usize, max: usize) -> FcResult<()> {
    if len > max {
        return Err(FcError::bad_request(format!(
            "{what} may hold at most {max} entries"
        )));
    }
    Ok(())
}

/// Parse and validate a search feedback body.
///
/// # Errors
/// `BAD_REQUEST` naming the first problem, including a rating without the supporting signal the
/// contract asks for.
pub fn parse_search_feedback(body: &Value) -> FcResult<SearchFeedback> {
    let feedback: SearchFeedback = serde_json::from_value(body.clone())
        .map_err(|e| FcError::bad_request(format!("Bad Request: {e}")))?;
    count("valuableSources", feedback.valuable_sources.len(), 50)?;
    count("valuableResults", feedback.valuable_results.len(), 50)?;
    count("missingContent", feedback.missing_content.len(), 20)?;
    for source in &feedback.valuable_sources {
        if source.url.len() > 4096 || Url::parse(&source.url).is_err() {
            return Err(FcError::bad_request("valuableSources[].url must be a URL"));
        }
        at_most("valuableSources[].reason", source.reason.as_deref(), 1000)?;
    }
    for result in &feedback.valuable_results {
        if !matches!(result.source.as_str(), "web" | "images" | "news") {
            return Err(FcError::bad_request(
                "valuableResults[].source must be web, images or news",
            ));
        }
        if !(1..=100).contains(&result.position) {
            return Err(FcError::bad_request(
                "valuableResults[].position must be between 1 and 100",
            ));
        }
        at_most("valuableResults[].reason", result.reason.as_deref(), 1000)?;
    }
    for missing in &feedback.missing_content {
        if missing.topic.is_empty() {
            return Err(FcError::bad_request(
                "missingContent[].topic must not be empty",
            ));
        }
        at_most("missingContent[].topic", Some(&missing.topic), 200)?;
        at_most(
            "missingContent[].description",
            missing.description.as_deref(),
            2000,
        )?;
    }
    at_most(
        "querySuggestions",
        feedback.query_suggestions.as_deref(),
        2000,
    )?;
    at_most("origin", feedback.origin.as_deref(), MAX_LABEL)?;
    at_most("integration", feedback.integration.as_deref(), MAX_LABEL)?;

    let valuable = !feedback.valuable_sources.is_empty() || !feedback.valuable_results.is_empty();
    let missing = !feedback.missing_content.is_empty();
    let suggests = feedback
        .query_suggestions
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let (supported, needs) = match feedback.rating {
        Rating::Good => (valuable, "valuableSources or valuableResults"),
        Rating::Partial => (
            valuable || missing,
            "valuableSources, valuableResults or missingContent",
        ),
        Rating::Bad => (missing || suggests, "missingContent or querySuggestions"),
    };
    if !supported {
        return Err(FcError::bad_request(format!(
            "a `{}` rating needs {needs}",
            feedback.rating.as_str()
        )));
    }
    Ok(feedback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_rating_needs_its_supporting_signal() {
        let source = json!([{"url": "https://a.com"}]);
        let result = json!([{"source": "web", "position": 1}]);
        let missing = json!([{"topic": "t"}]);
        for (body, ok) in [
            (json!({"rating": "good"}), false),
            (json!({"rating": "good", "missingContent": missing}), false),
            (json!({"rating": "good", "valuableSources": source}), true),
            (json!({"rating": "good", "valuableResults": result}), true),
            (json!({"rating": "partial"}), false),
            (json!({"rating": "partial", "querySuggestions": "s"}), false),
            (
                json!({"rating": "partial", "missingContent": missing}),
                true,
            ),
            (
                json!({"rating": "partial", "valuableResults": result}),
                true,
            ),
            (json!({"rating": "bad", "valuableSources": source}), false),
            (json!({"rating": "bad", "querySuggestions": " "}), false),
            (json!({"rating": "bad", "querySuggestions": "s"}), true),
            (json!({"rating": "bad", "missingContent": missing}), true),
        ] {
            assert_eq!(parse_search_feedback(&body).is_ok(), ok, "{body}");
        }
    }

    #[test]
    fn bounds_are_enforced() {
        let good = |extra: Value| {
            let mut body =
                json!({"rating": "good", "valuableResults": [{"source": "web", "position": 1}]});
            for (k, v) in extra.as_object().unwrap() {
                body[k] = v.clone();
            }
            body
        };
        assert!(parse_search_feedback(&good(json!({"integration": null}))).is_ok());
        for body in [
            json!({"rating": "great"}),
            json!({}),
            good(json!({"valuableResults": vec![json!({"source": "web", "position": 1}); 51]})),
            good(json!({"valuableResults": [{"source": "tools", "position": 1}]})),
            good(json!({"valuableResults": [{"source": "web", "position": 0}]})),
            good(json!({"valuableResults": [{"source": "web", "position": 101}]})),
            good(json!({"valuableResults": [{"position": 1}]})),
            good(
                json!({"valuableResults": [{"source": "web", "position": 1, "reason": "r".repeat(1001)}]}),
            ),
            good(json!({"valuableSources": vec![json!({"url": "https://a.com"}); 51]})),
            good(json!({"valuableSources": [{"url": "nope"}]})),
            good(
                json!({"valuableSources": [{"url": "https://a.com", "reason": "r".repeat(1001)}]}),
            ),
            good(json!({"missingContent": vec![json!({"topic": "t"}); 21]})),
            good(json!({"missingContent": [{"topic": ""}]})),
            good(json!({"missingContent": [{"topic": "t".repeat(201)}]})),
            good(json!({"missingContent": [{"topic": "t", "description": "d".repeat(2001)}]})),
            good(json!({"querySuggestions": "s".repeat(2001)})),
            good(json!({"origin": "o".repeat(201)})),
        ] {
            assert!(parse_search_feedback(&body).is_err(), "{body}");
        }
    }
}
