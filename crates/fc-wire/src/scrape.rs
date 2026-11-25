//! `POST /v2/scrape` request DTO (also the `scrapeOptions` used by crawl, batch and search).

use std::collections::BTreeMap;
use std::time::Duration;

use fc_core::scrape::{
    Action, AttributeSelector, ChangeTrackingMode, ChangeTrackingSpec, EngineChoice, Format,
    JsonSpec, Location, Parsers, PdfMode, PdfParser, Profile, ProxyMode, QuerySpec, RedactMode,
    RedactPii, ReplaceStyle, ScrapeOptions, ScrapeRequest, ScreenshotSpec,
};
use fc_core::{ErrorCode, FcError, FcResult};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

/// Wire `location` object.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WireLocation {
    pub country: Option<String>,
    pub languages: Option<Vec<String>>,
}

/// Wire `profile` object.
#[derive(Debug, Clone, Deserialize)]
pub struct WireProfile {
    pub name: String,
    #[serde(rename = "saveChanges")]
    pub save_changes: Option<bool>,
}

/// Wire scrape options. Every field is optional; defaults come from the contract.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WireScrapeOptions {
    pub formats: Option<Vec<Value>>,
    #[serde(rename = "onlyMainContent")]
    pub only_main_content: Option<bool>,
    #[serde(rename = "onlyCleanContent")]
    pub only_clean_content: Option<bool>,
    #[serde(rename = "includeTags")]
    pub include_tags: Option<Vec<String>>,
    #[serde(rename = "excludeTags")]
    pub exclude_tags: Option<Vec<String>>,
    #[serde(rename = "maxAge")]
    pub max_age: Option<u64>,
    #[serde(rename = "minAge")]
    pub min_age: Option<u64>,
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(rename = "waitFor")]
    pub wait_for: Option<u64>,
    pub mobile: Option<bool>,
    #[serde(rename = "skipTlsVerification")]
    pub skip_tls_verification: Option<bool>,
    pub timeout: Option<u64>,
    pub parsers: Option<Vec<Value>>,
    pub actions: Option<Vec<Value>>,
    pub location: Option<WireLocation>,
    #[serde(rename = "removeBase64Images")]
    pub remove_base64_images: Option<bool>,
    #[serde(rename = "blockAds")]
    pub block_ads: Option<bool>,
    pub proxy: Option<String>,
    #[serde(rename = "storeInCache")]
    pub store_in_cache: Option<bool>,
    pub lockdown: Option<bool>,
    #[serde(rename = "checkPromptInjection")]
    pub check_prompt_injection: Option<bool>,
    #[serde(rename = "redactPII")]
    pub redact_pii: Option<Value>,
    pub profile: Option<WireProfile>,
    #[serde(rename = "threatProtection")]
    pub threat_protection: Option<Value>,
    #[serde(rename = "auditMetadata")]
    pub audit_metadata: Option<Value>,
    #[serde(rename = "zeroDataRetention")]
    pub zero_data_retention: Option<bool>,
    pub alexandria: Option<Value>,
    #[serde(rename = "domainTools")]
    pub domain_tools: Option<bool>,
    #[serde(rename = "toolDetail")]
    pub tool_detail: Option<String>,
    /// ferrocrawl extension: force an engine (`auto` | `http` | `browser`).
    #[serde(rename = "x-engine")]
    pub engine: Option<String>,
}

/// Wire scrape request: `url` plus scrape options.
#[derive(Debug, Clone, Deserialize)]
pub struct WireScrapeRequest {
    pub url: Option<String>,
    #[serde(flatten)]
    pub options: WireScrapeOptions,
}

/// Parse and validate a `POST /v2/scrape` JSON body.
pub fn parse_scrape_request(body: &Value) -> FcResult<ScrapeRequest> {
    let wire: WireScrapeRequest = serde_json::from_value(body.clone())
        .map_err(|e| FcError::bad_request(format!("Bad Request: {e}")))?;
    let url = parse_target_url(wire.url.as_deref())?;
    let options = wire.options.into_domain()?;
    Ok(ScrapeRequest { url, options })
}

/// Validate a target URL: present, absolute, `http`/`https`.
pub fn parse_target_url(raw: Option<&str>) -> FcResult<Url> {
    let raw = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FcError::new(ErrorCode::InvalidUrl, "Invalid URL: `url` is required"))?;
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&with_scheme)
        .map_err(|e| FcError::new(ErrorCode::InvalidUrl, format!("Invalid URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FcError::new(
            ErrorCode::InvalidUrl,
            format!("Invalid URL: unsupported scheme `{}`", url.scheme()),
        ));
    }
    if url.host_str().is_none() {
        return Err(FcError::new(
            ErrorCode::InvalidUrl,
            "Invalid URL: missing host",
        ));
    }
    Ok(url)
}

impl WireScrapeOptions {
    /// Validate and translate into domain options.
    pub fn into_domain(self) -> FcResult<ScrapeOptions> {
        let mut o = ScrapeOptions::default();
        // The server answers these two on `POST /v2/scrape` before options are parsed.
        for (field, set) in [
            ("alexandria", self.alexandria.is_some()),
            ("domainTools", self.domain_tools == Some(true)),
        ] {
            if set {
                return Err(FcError::bad_request(format!(
                    "{field} is only available at the top level of POST /v2/scrape"
                )));
            }
        }
        for (field, set) in [
            ("threatProtection", self.threat_protection.is_some()),
            ("auditMetadata", self.audit_metadata.is_some()),
        ] {
            if set {
                return Err(FcError::not_implemented(field));
            }
        }
        let json_flag = self.formats.iter().flatten().any(|format| {
            format.get("type").and_then(Value::as_str) == Some("json")
                && format.get("checkPromptInjection") == Some(&Value::Bool(true))
        });
        if let Some(formats) = self.formats {
            o.formats = formats.iter().map(parse_format).collect::<FcResult<_>>()?;
            if o.formats.is_empty() {
                o.formats.push(Format::Markdown);
            }
        }
        o.only_main_content = self.only_main_content.unwrap_or(o.only_main_content);
        o.only_clean_content = self.only_clean_content.unwrap_or(false);
        o.include_tags = self.include_tags.unwrap_or_default();
        o.exclude_tags = self.exclude_tags.unwrap_or_default();
        if let Some(ms) = self.max_age {
            o.max_age = Duration::from_millis(ms);
        }
        o.min_age = self.min_age.map(Duration::from_millis);
        o.headers = self.headers.unwrap_or_default();
        if let Some(ms) = self.wait_for {
            if ms > 60_000 {
                return Err(FcError::bad_request("waitFor must be at most 60000"));
            }
            o.wait_for = Duration::from_millis(ms);
        }
        if let Some(ms) = self.timeout {
            if !(1_000..=300_000).contains(&ms) {
                return Err(FcError::bad_request(
                    "timeout must be between 1000 and 300000",
                ));
            }
            o.timeout = Duration::from_millis(ms);
        }
        o.mobile = self.mobile.unwrap_or(false);
        o.skip_tls_verification = self.skip_tls_verification.unwrap_or(false);
        if let Some(parsers) = self.parsers {
            o.parsers = parse_parsers(&parsers)?;
        }
        if let Some(actions) = self.actions {
            o.actions = actions.iter().map(parse_action).collect::<FcResult<_>>()?;
        }
        if let Some(loc) = self.location {
            let country = loc.country.unwrap_or_else(|| "US".into());
            if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_uppercase()) {
                return Err(FcError::bad_request(
                    "location.country must be an ISO 3166-1 alpha-2 code",
                ));
            }
            o.location = Some(Location {
                country,
                languages: loc.languages.unwrap_or_default(),
            });
        }
        o.remove_base64_images = self.remove_base64_images.unwrap_or(true);
        o.block_ads = self.block_ads.unwrap_or(true);
        o.proxy = match self.proxy.as_deref() {
            None | Some("auto") => ProxyMode::Auto,
            Some("basic") => ProxyMode::Basic,
            Some("enhanced") | Some("stealth") => ProxyMode::Enhanced,
            Some(other) => return Err(FcError::bad_request(format!("unknown proxy `{other}`"))),
        };
        o.store_in_cache = self.store_in_cache.unwrap_or(true);
        o.lockdown = self.lockdown.unwrap_or(false);
        // The pinned contract extends the default freshness window for lockdown requests so
        // existing cached pages stay eligible.
        if o.lockdown && self.max_age.is_none() {
            o.max_age = Duration::from_millis(2 * 365 * 24 * 3600 * 1000);
        }
        // The deprecated per-format flag of `json` is merged into the top-level option.
        o.check_prompt_injection = self.check_prompt_injection.unwrap_or(false) || json_flag;
        o.redact_pii = match self.redact_pii {
            None | Some(Value::Bool(false)) | Some(Value::Null) => None,
            Some(Value::Bool(true)) => Some(RedactPii::default()),
            Some(Value::Object(map)) => Some(parse_redact(&map)?),
            Some(_) => {
                return Err(FcError::bad_request(
                    "redactPII must be a boolean or object",
                ));
            }
        };
        if let Some(p) = self.profile {
            if p.name.is_empty() || p.name.len() > 128 {
                return Err(FcError::bad_request(
                    "profile.name must be 1-128 characters",
                ));
            }
            o.profile = Some(Profile {
                name: p.name,
                save_changes: p.save_changes.unwrap_or(true),
            });
        }
        o.zero_data_retention = self.zero_data_retention.unwrap_or(false);
        o.engine = match self.engine.as_deref() {
            None | Some("auto") => EngineChoice::Auto,
            Some("http") => EngineChoice::Http,
            Some("browser") => EngineChoice::Browser,
            Some(other) => {
                return Err(FcError::bad_request(format!("unknown x-engine `{other}`")));
            }
        };
        Ok(o)
    }
}

fn str_field<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// `map[key]` when absent or null; a wrong-typed value is an error, never a silent default.
fn opt_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> FcResult<Option<&'a str>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(FcError::bad_request(format!("`{key}` must be a string"))),
    }
}

/// `map[key]` as a boolean when present; wrong types are rejected, not defaulted.
fn opt_bool(map: &serde_json::Map<String, Value>, key: &str) -> FcResult<Option<bool>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(FcError::bad_request(format!("`{key}` must be a boolean"))),
    }
}

/// `map[key]` as a non-negative integer when present; wrong types are rejected, not defaulted.
fn opt_u64(map: &serde_json::Map<String, Value>, key: &str) -> FcResult<Option<u64>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| FcError::bad_request(format!("`{key}` must be a non-negative integer"))),
        Some(_) => Err(FcError::bad_request(format!("`{key}` must be an integer"))),
    }
}

fn parse_screenshot(map: &serde_json::Map<String, Value>) -> FcResult<ScreenshotSpec> {
    let quality = match opt_u64(map, "quality")? {
        None => None,
        Some(q) if (1..=100).contains(&q) => u8::try_from(q).ok(),
        Some(_) => {
            return Err(FcError::bad_request(
                "screenshot quality must be an integer 1-100",
            ));
        }
    };
    let viewport = match map.get("viewport") {
        None | Some(Value::Null) => None,
        Some(Value::Object(v)) => {
            let width = opt_u64(v, "width")?
                .ok_or_else(|| FcError::bad_request("viewport requires an integer `width`"))?;
            let height = opt_u64(v, "height")?
                .ok_or_else(|| FcError::bad_request("viewport requires an integer `height`"))?;
            Some((
                u32::try_from(width)
                    .map_err(|_| FcError::bad_request("viewport width is too large"))?,
                u32::try_from(height)
                    .map_err(|_| FcError::bad_request("viewport height is too large"))?,
            ))
        }
        Some(_) => {
            return Err(FcError::bad_request(
                "viewport must be an object with `width` and `height`",
            ));
        }
    };
    Ok(ScreenshotSpec {
        full_page: opt_bool(map, "fullPage")?.unwrap_or(false),
        quality,
        viewport,
    })
}

/// Parse one `formats[]` entry (string shorthand or `{type, ...}` object).
pub fn parse_format(value: &Value) -> FcResult<Format> {
    let empty = serde_json::Map::new();
    let (name, map) = match value {
        Value::String(s) => (s.as_str(), &empty),
        Value::Object(m) => (
            str_field(m, "type")
                .ok_or_else(|| FcError::bad_request("format object needs `type`"))?,
            m,
        ),
        _ => {
            return Err(FcError::bad_request(
                "formats entries must be strings or objects",
            ));
        }
    };
    Ok(match name {
        "markdown" => Format::Markdown,
        "html" => Format::Html,
        "rawHtml" => Format::RawHtml,
        "rawBase64" => Format::RawBase64,
        "links" => Format::Links,
        "images" => Format::Images,
        "summary" => Format::Summary,
        "branding" => Format::Branding,
        "product" => Format::Product,
        "menu" => Format::Menu,
        "audio" => Format::Audio,
        "video" => Format::Video,
        "screenshot" | "screenshot@fullPage" => {
            let mut spec = parse_screenshot(map)?;
            spec.full_page |= name == "screenshot@fullPage";
            Format::Screenshot(spec)
        }
        "attributes" => {
            let selectors = map
                .get("selectors")
                .and_then(Value::as_array)
                .ok_or_else(|| FcError::bad_request("attributes format needs `selectors`"))?;
            let parsed = selectors
                .iter()
                .map(|s| {
                    let selector = s.get("selector").and_then(Value::as_str);
                    let attribute = s.get("attribute").and_then(Value::as_str);
                    match (selector, attribute) {
                        (Some(sel), Some(attr)) => Ok(AttributeSelector {
                            selector: sel.to_string(),
                            attribute: attr.to_string(),
                        }),
                        _ => Err(FcError::bad_request(
                            "selectors need `selector` and `attribute`",
                        )),
                    }
                })
                .collect::<FcResult<Vec<_>>>()?;
            Format::Attributes(parsed)
        }
        "json" | "extract" => Format::Json(JsonSpec {
            schema: map.get("schema").filter(|v| !v.is_null()).cloned(),
            prompt: str_field(map, "prompt").map(str::to_string),
        }),
        "changeTracking" => {
            let modes = match map.get("modes").and_then(Value::as_array) {
                Some(list) => list
                    .iter()
                    .map(|m| match m.as_str() {
                        Some("git-diff") => Ok(ChangeTrackingMode::GitDiff),
                        Some("json") => Ok(ChangeTrackingMode::Json),
                        _ => Err(FcError::bad_request(
                            "changeTracking modes: git-diff | json",
                        )),
                    })
                    .collect::<FcResult<Vec<_>>>()?,
                None => Vec::new(),
            };
            Format::ChangeTracking(ChangeTrackingSpec {
                modes,
                schema: map.get("schema").filter(|v| !v.is_null()).cloned(),
                prompt: str_field(map, "prompt").map(str::to_string),
                tag: str_field(map, "tag").map(str::to_string),
            })
        }
        "question" => Format::Question(
            str_field(map, "question")
                .ok_or_else(|| FcError::bad_request("question format needs `question`"))?
                .to_string(),
        ),
        "query" => Format::Query(QuerySpec {
            prompt: str_field(map, "prompt")
                .ok_or_else(|| FcError::bad_request("query format needs `prompt`"))?
                .to_string(),
            direct_quote: match str_field(map, "mode") {
                None | Some("freeform") => false,
                Some("directQuote") => true,
                Some(_) => {
                    return Err(FcError::bad_request("query mode: freeform | directQuote"));
                }
            },
        }),
        "highlights" => Format::Highlights(
            str_field(map, "query")
                .ok_or_else(|| FcError::bad_request("highlights format needs `query`"))?
                .to_string(),
        ),
        other => return Err(FcError::bad_request(format!("unknown format `{other}`"))),
    })
}

/// Parse one `actions[]` entry.
pub fn parse_action(value: &Value) -> FcResult<Action> {
    let map = value
        .as_object()
        .ok_or_else(|| FcError::bad_request("actions must be objects"))?;
    let kind = str_field(map, "type").ok_or_else(|| FcError::bad_request("action needs `type`"))?;
    let need = |key: &str| -> FcResult<String> {
        str_field(map, key)
            .map(str::to_string)
            .ok_or_else(|| FcError::bad_request(format!("`{kind}` action needs `{key}`")))
    };
    Ok(match kind {
        "wait" => {
            // The contract has two `additionalProperties: false` variants: by duration
            // (`milliseconds`) or for an element (`selector`) — never both.
            let duration = match opt_u64(map, "milliseconds")? {
                None => None,
                Some(ms) if ms >= 1 => Some(Duration::from_millis(ms)),
                Some(_) => {
                    return Err(FcError::bad_request("wait milliseconds must be at least 1"));
                }
            };
            let selector = opt_str(map, "selector")?.map(str::to_string);
            if duration.is_some() && selector.is_some() {
                return Err(FcError::bad_request(
                    "wait action takes `milliseconds` or `selector`, not both",
                ));
            }
            if duration.is_none() && selector.is_none() {
                return Err(FcError::bad_request(
                    "wait action needs `milliseconds` or `selector`",
                ));
            }
            Action::Wait { duration, selector }
        }
        "click" => Action::Click {
            selector: need("selector")?,
            all: opt_bool(map, "all")?.unwrap_or(false),
        },
        "write" => Action::Write {
            text: need("text")?,
        },
        "press" => Action::Press { key: need("key")? },
        "scroll" => {
            // Contract default is `down`; only `up` and `down` are accepted.
            let down = match opt_str(map, "direction")? {
                None => true,
                Some("up") => false,
                Some("down") => true,
                Some(other) => {
                    return Err(FcError::bad_request(format!(
                        "unknown scroll direction `{other}` (expected up | down)"
                    )));
                }
            };
            Action::Scroll {
                down,
                selector: opt_str(map, "selector")?.map(str::to_string),
            }
        }
        "screenshot" => Action::Screenshot(parse_screenshot(map)?),
        "scrape" => Action::Scrape,
        "executeJavascript" => Action::ExecuteJavascript {
            script: need("script")?,
        },
        "pdf" | "generatePDF" => Action::GeneratePdf {
            format: match opt_str(map, "format")? {
                None => None,
                Some(
                    f @ ("A0" | "A1" | "A2" | "A3" | "A4" | "A5" | "A6" | "Letter" | "Legal"
                    | "Tabloid" | "Ledger"),
                ) => Some(f.to_string()),
                Some(other) => {
                    return Err(FcError::bad_request(format!(
                        "unknown pdf format `{other}`"
                    )));
                }
            },
            landscape: opt_bool(map, "landscape")?.unwrap_or(false),
            scale: match map.get("scale") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => n.as_f64(),
                Some(_) => return Err(FcError::bad_request("pdf scale must be a number")),
            },
        },
        other => return Err(FcError::bad_request(format!("unknown action `{other}`"))),
    })
}

fn parse_parsers(values: &[Value]) -> FcResult<Parsers> {
    let mut parsers = Parsers {
        pdf: None,
        image: false,
    };
    for value in values {
        match value {
            Value::String(s) if s == "pdf" => parsers.pdf = Some(PdfParser::default()),
            Value::String(s) if s == "image" => parsers.image = true,
            Value::Object(m) => match str_field(m, "type") {
                Some("pdf") => {
                    let mode = match opt_str(m, "mode")? {
                        None | Some("auto") => PdfMode::Auto,
                        Some("fast") => PdfMode::Fast,
                        Some("ocr") => PdfMode::Ocr,
                        Some(other) => {
                            return Err(FcError::bad_request(format!(
                                "unknown pdf mode `{other}`"
                            )));
                        }
                    };
                    let max_pages = match opt_u64(m, "maxPages")? {
                        None => None,
                        Some(n) if (1..=10_000).contains(&n) => u32::try_from(n).ok(),
                        Some(_) => return Err(FcError::bad_request("maxPages must be 1-10000")),
                    };
                    parsers.pdf = Some(PdfParser {
                        mode,
                        max_pages,
                        pages: opt_bool(m, "pages")?.unwrap_or(false),
                        blocks: opt_bool(m, "blocks")?.unwrap_or(false),
                        page_markers: opt_bool(m, "pageMarkers")?.unwrap_or(false),
                    });
                }
                Some("image") => parsers.image = true,
                _ => return Err(FcError::bad_request("parser objects need type pdf | image")),
            },
            _ => return Err(FcError::bad_request("parsers entries must be pdf | image")),
        }
    }
    Ok(parsers)
}

/// Entity buckets the pinned `RedactPIIEntity` schema allows.
const REDACT_ENTITIES: &[&str] = &[
    "PERSON",
    "EMAIL",
    "PHONE",
    "LOCATION",
    "FINANCIAL",
    "SECRET",
];

fn parse_redact(map: &serde_json::Map<String, Value>) -> FcResult<RedactPii> {
    let mode = match opt_str(map, "mode")? {
        None | Some("accurate") => RedactMode::Accurate,
        Some("aggressive") => RedactMode::Aggressive,
        Some("fast") => RedactMode::Fast,
        Some(other) => {
            return Err(FcError::bad_request(format!(
                "unknown redactPII mode `{other}`"
            )));
        }
    };
    let replace_style = match opt_str(map, "replaceStyle")? {
        None | Some("tag") => ReplaceStyle::Tag,
        Some("mask") => ReplaceStyle::Mask,
        Some("remove") => ReplaceStyle::Remove,
        Some(other) => {
            return Err(FcError::bad_request(format!(
                "unknown replaceStyle `{other}`"
            )));
        }
    };
    let entities = match map.get("entities") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|v| {
                let name = v
                    .as_str()
                    .ok_or_else(|| FcError::bad_request("redactPII entities must be strings"))?;
                if REDACT_ENTITIES.contains(&name) {
                    Ok(name.to_string())
                } else {
                    Err(FcError::bad_request(format!(
                        "unknown redactPII entity `{name}` (expected one of {})",
                        REDACT_ENTITIES.join(" | ")
                    )))
                }
            })
            .collect::<FcResult<Vec<_>>>()?,
        Some(_) => return Err(FcError::bad_request("redactPII entities must be an array")),
    };
    Ok(RedactPii {
        mode,
        entities,
        replace_style,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn minimal_request_uses_contract_defaults() {
        let req = parse_scrape_request(&json!({"url": "https://example.com"})).unwrap();
        assert_eq!(req.url.as_str(), "https://example.com/");
        assert_eq!(req.options, ScrapeOptions::default());
    }

    #[test]
    fn formats_accept_strings_and_objects() {
        let req = parse_scrape_request(&json!({
            "url": "https://example.com",
            "formats": ["markdown", {"type": "json", "prompt": "p"},
                        {"type": "screenshot", "fullPage": true, "quality": 80},
                        {"type": "highlights", "query": "q"}, "rawHtml"]
        }))
        .unwrap();
        let names: Vec<_> = req.options.formats.iter().map(Format::name).collect();
        assert_eq!(
            names,
            ["markdown", "json", "screenshot", "highlights", "rawHtml"]
        );
        assert!(
            matches!(&req.options.formats[2], Format::Screenshot(s) if s.full_page && s.quality == Some(80))
        );
    }

    #[test]
    fn the_query_format_has_a_prompt_and_a_mode() {
        let parse = |format: Value| {
            parse_scrape_request(&json!({"url": "https://example.com", "formats": [format]}))
                .map(|req| req.options.formats[0].clone())
        };
        let query = |direct_quote| {
            Format::Query(QuerySpec {
                prompt: "why".into(),
                direct_quote,
            })
        };
        let object = json!({"type": "query", "prompt": "why"});
        assert_eq!(parse(object).unwrap(), query(false));
        let object = json!({"type": "query", "prompt": "why", "mode": "freeform"});
        assert_eq!(parse(object).unwrap(), query(false));
        let object = json!({"type": "query", "prompt": "why", "mode": "directQuote"});
        assert_eq!(parse(object).unwrap(), query(true));
        for bad in [
            json!("query"),
            json!({"type": "query", "prompt": "why", "mode": "loose"}),
        ] {
            assert_eq!(parse(bad).unwrap_err().code, ErrorCode::BadRequest);
        }
    }

    #[test]
    fn acronym_fields_are_read() {
        let req = parse_scrape_request(&json!({
            "url": "https://example.com",
            "redactPII": {"mode": "fast", "replaceStyle": "mask"},
            "skipTlsVerification": true,
            "removeBase64Images": false
        }))
        .unwrap();
        let redact = req.options.redact_pii.unwrap();
        assert_eq!(redact.mode, RedactMode::Fast);
        assert_eq!(redact.replace_style, ReplaceStyle::Mask);
        assert!(req.options.skip_tls_verification);
        assert!(!req.options.remove_base64_images);
    }

    #[test]
    fn invalid_inputs_are_rejected_with_codes() {
        let no_url = parse_scrape_request(&json!({})).unwrap_err();
        assert_eq!(no_url.code, ErrorCode::InvalidUrl);
        let ftp = parse_scrape_request(&json!({"url": "ftp://x.example"})).unwrap_err();
        assert_eq!(ftp.code, ErrorCode::InvalidUrl);
        let fmt = parse_scrape_request(&json!({"url": "a.com", "formats": ["nope"]})).unwrap_err();
        assert_eq!(fmt.code, ErrorCode::BadRequest);
        let wait = parse_scrape_request(&json!({"url": "a.com", "waitFor": 90000})).unwrap_err();
        assert_eq!(wait.code, ErrorCode::BadRequest);
        let tp =
            parse_scrape_request(&json!({"url": "a.com", "threatProtection": {}})).unwrap_err();
        assert_eq!(tp.code, ErrorCode::FeatureNotImplemented);
    }

    #[test]
    fn audit_metadata_is_rejected_as_unbuilt() {
        // SIEM attribution must never be silently dropped (PROMPT.md §2.15.2).
        let err = parse_scrape_request(&json!({
            "url": "a.com", "auditMetadata": {"username": "alice"}
        }))
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotImplemented);
        assert!(err.message.contains("auditMetadata"));
    }

    #[test]
    fn json_format_flag_merges_and_null_schema_is_absent() {
        let req = parse_scrape_request(&json!({
            "url": "a.com",
            "formats": [{"type": "json", "schema": null, "prompt": "p",
                         "checkPromptInjection": true}]
        }))
        .unwrap();
        assert!(req.options.check_prompt_injection);
        let Format::Json(spec) = &req.options.formats[0] else {
            panic!("json format expected");
        };
        assert_eq!(spec.schema, None);
    }

    #[test]
    fn redact_entities_are_a_closed_enum() {
        let req = parse_scrape_request(&json!({
            "url": "a.com",
            "redactPII": {"mode": "fast", "entities": ["EMAIL", "PERSON"]}
        }))
        .unwrap();
        assert_eq!(
            req.options.redact_pii.unwrap().entities,
            ["EMAIL", "PERSON"]
        );
        let typo = parse_scrape_request(&json!({
            "url": "a.com", "redactPII": {"mode": "fast", "entities": ["EMIAL"]}
        }))
        .unwrap_err();
        assert_eq!(typo.code, ErrorCode::BadRequest);
        let mixed = parse_scrape_request(&json!({
            "url": "a.com", "redactPII": {"entities": ["EMAIL", 42]}
        }))
        .unwrap_err();
        assert_eq!(mixed.code, ErrorCode::BadRequest);
        let not_array =
            parse_scrape_request(&json!({"url": "a.com", "redactPII": {"entities": "EMAIL"}}))
                .unwrap_err();
        assert_eq!(not_array.code, ErrorCode::BadRequest);
    }

    #[test]
    fn wrong_typed_options_are_rejected_not_defaulted() {
        for body in [
            json!({"url": "a.com", "formats": [{"type": "screenshot", "quality": "80"}]}),
            json!({"url": "a.com", "formats": [{"type": "screenshot", "viewport": 4}]}),
            json!({"url": "a.com", "formats": [{"type": "screenshot", "fullPage": "yes"}]}),
            json!({"url": "a.com", "formats": [{"type": "screenshot", "viewport": {"width": "1", "height": 2}}]}),
            json!({"url": "a.com", "actions": [{"type": "wait", "milliseconds": 500, "selector": "#x"}]}),
            json!({"url": "a.com", "actions": [{"type": "wait", "milliseconds": 0}]}),
            json!({"url": "a.com", "actions": [{"type": "click", "selector": "#b", "all": "yes"}]}),
            json!({"url": "a.com", "actions": [{"type": "scroll", "direction": "downwards"}]}),
            json!({"url": "a.com", "actions": [{"type": "scroll", "direction": 4}]}),
            json!({"url": "a.com", "actions": [{"type": "pdf", "format": "a4"}]}),
            json!({"url": "a.com", "actions": [{"type": "pdf", "landscape": 1}]}),
            json!({"url": "a.com", "actions": [{"type": "pdf", "scale": "1"}]}),
            json!({"url": "a.com", "parsers": [{"type": "pdf", "maxPages": "10"}]}),
            json!({"url": "a.com", "parsers": [{"type": "pdf", "pages": "true"}]}),
            json!({"url": "a.com", "parsers": [{"type": "pdf", "blocks": 1}]}),
            json!({"url": "a.com", "parsers": [{"type": "pdf", "pageMarkers": "no"}]}),
            json!({"url": "a.com", "redactPII": {"mode": 42}}),
            json!({"url": "a.com", "redactPII": {"replaceStyle": "TAG"}}),
        ] {
            let err = parse_scrape_request(&body).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::BadRequest,
                "expected BAD_REQUEST for {body}, got {err:?}"
            );
        }
    }

    #[test]
    fn strictly_typed_options_parse() {
        let req = parse_scrape_request(&json!({
            "url": "a.com",
            "formats": [{"type": "screenshot", "quality": 80,
                         "viewport": {"width": 1280, "height": 720}, "fullPage": false}],
            "actions": [
                {"type": "wait", "milliseconds": 500},
                {"type": "wait", "selector": "#x"},
                {"type": "scroll", "direction": "down"},
                {"type": "scroll"},
                {"type": "pdf", "format": "A4", "landscape": true, "scale": 0.5}
            ],
            "parsers": [{"type": "pdf", "mode": "fast", "maxPages": 10, "pageMarkers": true}]
        }))
        .unwrap();
        let Format::Screenshot(spec) = &req.options.formats[0] else {
            panic!("expected screenshot format");
        };
        assert_eq!(spec.quality, Some(80));
        assert_eq!(spec.viewport, Some((1280, 720)));
        assert!(matches!(
            req.options.actions[3],
            Action::Scroll { down: true, .. }
        ));
        assert!(matches!(
            req.options.actions[4],
            Action::GeneratePdf { format: Some(ref f), landscape: true, scale: Some(0.5) } if f == "A4"
        ));
        let pdf = req.options.parsers.pdf.unwrap();
        assert_eq!(pdf.max_pages, Some(10));
        assert!(pdf.page_markers);
    }

    #[test]
    fn lockdown_extends_the_default_freshness_window() {
        let req = parse_scrape_request(&json!({"url": "a.com", "lockdown": true})).unwrap();
        assert_eq!(
            req.options.max_age,
            std::time::Duration::from_millis(2 * 365 * 24 * 3600 * 1000)
        );
        // An explicit maxAge wins over the lockdown default.
        let req = parse_scrape_request(&json!({"url": "a.com", "lockdown": true, "maxAge": 1000}))
            .unwrap();
        assert_eq!(req.options.max_age, std::time::Duration::from_millis(1000));
        let req = parse_scrape_request(&json!({"url": "a.com"})).unwrap();
        assert_eq!(
            req.options.max_age,
            std::time::Duration::from_millis(172_800_000)
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert!(parse_scrape_request(&json!({"url": "a.com", "someFutureField": 1})).is_ok());
    }

    #[test]
    fn actions_and_parsers_parse() {
        let req = parse_scrape_request(&json!({
            "url": "https://example.com",
            "actions": [{"type": "wait", "milliseconds": 500}, {"type": "click", "selector": "#b"},
                        {"type": "scroll", "direction": "up"}, {"type": "executeJavascript", "script": "1"}],
            "parsers": [{"type": "pdf", "mode": "ocr", "pages": true}]
        }))
        .unwrap();
        assert_eq!(req.options.actions.len(), 4);
        assert!(matches!(
            req.options.actions[2],
            Action::Scroll { down: false, .. }
        ));
        let pdf = req.options.parsers.pdf.unwrap();
        assert_eq!(pdf.mode, PdfMode::Ocr);
        assert!(pdf.pages && !req.options.parsers.image);
    }

    #[test]
    fn bare_host_gets_https() {
        assert_eq!(
            parse_target_url(Some("example.com/a")).unwrap().as_str(),
            "https://example.com/a"
        );
    }
}
