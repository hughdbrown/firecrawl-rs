//! `POST /v2/parse` options (the JSON `options` part of the multipart upload).

use std::time::Duration;

use fc_core::scrape::{Format, ScrapeOptions};
use fc_core::{FcError, FcResult};
use serde_json::{Map, Value};

use crate::scrape::WireScrapeOptions;

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(30_000);
const MAX_TIMEOUT_MS: u64 = 300_000;

/// Scrape options that have no meaning for an upload (the pinned SDKs drop them too): `/parse`
/// is always uncached and never fetches anything.
const NOT_APPLICABLE: &[&str] = &["maxAge", "minAge", "storeInCache", "lockdown", "x-engine"];

/// Parse and validate the `options` part. `None` means the part was absent.
///
/// # Errors
/// `BAD_REQUEST` for malformed or unsupported options, `FEATURE_NOT_IMPLEMENTED` for unbuilt
/// ones.
pub fn parse_parse_options(options: Option<&Value>) -> FcResult<ScrapeOptions> {
    let empty = Map::new();
    let map = match options {
        None => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => return Err(FcError::bad_request("options must be a JSON object")),
    };
    reject_browser_options(map)?;
    let timeout = timeout(map)?;
    let mut body = map.clone();
    for field in NOT_APPLICABLE.iter().chain(&["timeout"]) {
        body.remove(*field);
    }
    let wire: WireScrapeOptions = serde_json::from_value(Value::Object(body))
        .map_err(|e| FcError::bad_request(format!("Bad Request: {e}")))?;
    let mut parsed = wire.into_domain()?;
    parsed.timeout = timeout;
    parsed.store_in_cache = false;
    // The pinned `parsers` schema for uploads has no image entry, so a list that keeps any
    // parser keeps image OCR. `parsers: []` turns parsing off altogether.
    parsed.parsers.image |= parsed.parsers.pdf.is_some();
    for format in &parsed.formats {
        if let Format::Screenshot(_)
        | Format::ChangeTracking(_)
        | Format::Branding
        | Format::Audio
        | Format::Video = format
        {
            return Err(unsupported(&format!("{} output", format.name())));
        }
    }
    Ok(parsed)
}

fn unsupported(what: &str) -> FcError {
    FcError::bad_request(format!("Parse uploads do not support {what}."))
}

fn reject_browser_options(map: &Map<String, Value>) -> FcResult<()> {
    let set = |key: &str| map.get(key).filter(|v| !v.is_null());
    if let Some(actions) = set("actions")
        && actions.as_array().is_none_or(|a| !a.is_empty())
    {
        return Err(unsupported("actions"));
    }
    if let Some(wait) = set("waitFor")
        && wait.as_f64().is_none_or(|ms| ms > 0.0)
    {
        return Err(unsupported("waitFor"));
    }
    if set("mobile").is_some_and(|m| m != &Value::Bool(false)) {
        return Err(unsupported("mobile rendering"));
    }
    if set("location").is_some() {
        return Err(unsupported("location overrides"));
    }
    if set("profile").is_some() {
        return Err(unsupported("browser profiles"));
    }
    if let Some(proxy) = set("proxy")
        && !matches!(proxy.as_str(), Some("basic" | "auto"))
    {
        return Err(FcError::bad_request(
            "Parse uploads only support proxy values of auto or basic.",
        ));
    }
    Ok(())
}

fn timeout(map: &Map<String, Value>) -> FcResult<Duration> {
    match map.get("timeout") {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT),
        Some(value) => match value.as_u64() {
            Some(ms) if (1..=MAX_TIMEOUT_MS).contains(&ms) => Ok(Duration::from_millis(ms)),
            _ => Err(FcError::bad_request(
                "timeout must be an integer between 1 and 300000",
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::ErrorCode;
    use fc_core::scrape::{PdfMode, RedactMode, ReplaceStyle};
    use serde_json::json;

    fn parse(options: Value) -> FcResult<ScrapeOptions> {
        parse_parse_options(Some(&options))
    }

    #[test]
    fn defaults_match_the_contract() {
        for options in [parse_parse_options(None), parse(json!({}))] {
            let o = options.unwrap();
            assert_eq!(o.formats, vec![Format::Markdown]);
            assert_eq!(o.timeout, Duration::from_secs(30));
            assert!(o.only_main_content && o.remove_base64_images);
            assert!(o.parsers.pdf.is_some() && o.parsers.image);
            assert!(!o.zero_data_retention && !o.store_in_cache);
        }
    }

    #[test]
    fn every_contract_option_is_read() {
        let o = parse(json!({
            "formats": [{"type": "markdown"}, {"type": "html"}, {"type": "rawHtml"},
                        {"type": "links"}, {"type": "images"}, {"type": "summary"},
                        {"type": "json", "prompt": "p"}],
            "onlyMainContent": false, "includeTags": ["p"], "excludeTags": ["nav"],
            "headers": {"x-a": "b"}, "timeout": 300_000,
            "parsers": [{"type": "pdf", "mode": "ocr", "maxPages": 3, "pages": true,
                         "blocks": true, "pageMarkers": true}],
            "skipTlsVerification": true, "removeBase64Images": false, "blockAds": false,
            "redactPII": {"mode": "fast", "replaceStyle": "mask"},
            "proxy": "basic", "origin": "api", "integration": null,
            "zeroDataRetention": true, "checkPromptInjection": true
        }))
        .unwrap();
        assert_eq!(o.formats.len(), 7);
        assert!(!o.only_main_content && !o.remove_base64_images && !o.block_ads);
        assert_eq!(
            (o.include_tags[0].as_str(), o.exclude_tags[0].as_str()),
            ("p", "nav")
        );
        assert_eq!(o.timeout, Duration::from_secs(300));
        let pdf = o.parsers.pdf.unwrap();
        assert_eq!((pdf.mode, pdf.max_pages), (PdfMode::Ocr, Some(3)));
        assert!(pdf.pages && pdf.blocks && pdf.page_markers);
        let redact = o.redact_pii.unwrap();
        assert_eq!(
            (redact.mode, redact.replace_style),
            (RedactMode::Fast, ReplaceStyle::Mask)
        );
        assert!(o.zero_data_retention && o.check_prompt_injection && o.skip_tls_verification);
    }

    #[test]
    fn browser_options_and_formats_are_rejected() {
        for bad in [
            json!({"actions": [{"type": "scrape"}]}),
            json!({"waitFor": 10}),
            json!({"mobile": true}),
            json!({"location": {"country": "US"}}),
            json!({"profile": {"name": "p"}}),
            json!({"proxy": "enhanced"}),
            json!({"proxy": "stealth"}),
            json!({"formats": ["screenshot"]}),
            json!({"formats": [{"type": "changeTracking"}]}),
            json!({"formats": ["branding"]}),
            json!({"formats": ["audio"]}),
            json!({"formats": ["video"]}),
            json!({"formats": ["nope"]}),
            json!({"timeout": 300_001}),
            json!({"timeout": 0}),
            json!({"timeout": "30"}),
            json!([]),
        ] {
            let err = parse(bad.clone()).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadRequest, "{bad}");
        }
        // Inert values are what SDKs send for unset options.
        for ok in [
            json!({"actions": [], "waitFor": 0, "mobile": false, "location": null, "proxy": null}),
            json!({"maxAge": 1, "minAge": 2, "storeInCache": true, "lockdown": true}),
        ] {
            assert!(parse(ok.clone()).is_ok(), "{ok}");
        }
    }

    #[test]
    fn unbuilt_options_are_named() {
        let err = parse(json!({"auditMetadata": {"username": "a"}})).unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotImplemented);
        assert!(err.message.contains("auditMetadata"));
    }

    #[test]
    fn parser_lists_keep_image_ocr_unless_parsing_is_off() {
        assert!(
            parse(json!({"parsers": [{"type": "pdf"}]}))
                .unwrap()
                .parsers
                .image
        );
        assert!(parse(json!({"parsers": ["image"]})).unwrap().parsers.image);
        let off = parse(json!({"parsers": []})).unwrap().parsers;
        assert!(off.pdf.is_none() && !off.image);
    }
}
