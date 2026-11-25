//! Scrape domain model: what to fetch, how, and what to produce.
//!
//! These types are ferrocrawl's own clean model. Wire names, optionality quirks and unions live
//! in `fc-wire`, which validates and translates into these types.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use url::Url;

/// Requested output formats.
#[derive(Debug, Clone, PartialEq)]
pub enum Format {
    Markdown,
    Html,
    RawHtml,
    RawBase64,
    Links,
    Images,
    Summary,
    Branding,
    Product,
    Menu,
    Audio,
    Video,
    Attributes(Vec<AttributeSelector>),
    Screenshot(ScreenshotSpec),
    Json(JsonSpec),
    ChangeTracking(ChangeTrackingSpec),
    Question(String),
    Query(QuerySpec),
    Highlights(String),
}

impl Format {
    /// Stable name of the format (matches the wire `type`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Format::Markdown => "markdown",
            Format::Html => "html",
            Format::RawHtml => "rawHtml",
            Format::RawBase64 => "rawBase64",
            Format::Links => "links",
            Format::Images => "images",
            Format::Summary => "summary",
            Format::Branding => "branding",
            Format::Product => "product",
            Format::Menu => "menu",
            Format::Audio => "audio",
            Format::Video => "video",
            Format::Attributes(_) => "attributes",
            Format::Screenshot(_) => "screenshot",
            Format::Json(_) => "json",
            Format::ChangeTracking(_) => "changeTracking",
            Format::Question(_) => "question",
            Format::Query(_) => "query",
            Format::Highlights(_) => "highlights",
        }
    }

    /// Whether producing this format requires an LLM.
    #[must_use]
    pub fn needs_llm(&self) -> bool {
        matches!(
            self,
            Format::Summary
                | Format::Json(_)
                | Format::Question(_)
                | Format::Query(_)
                | Format::Product
                | Format::Menu
        ) || matches!(self, Format::ChangeTracking(spec) if spec.modes.contains(&ChangeTrackingMode::Json))
    }

    /// Whether producing this format requires a rendering browser.
    #[must_use]
    pub fn needs_browser(&self) -> bool {
        matches!(self, Format::Screenshot(_) | Format::Branding)
    }
}

/// `attributes` format selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeSelector {
    pub selector: String,
    pub attribute: String,
}

/// Screenshot parameters (format or action).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenshotSpec {
    pub full_page: bool,
    pub quality: Option<u8>,
    pub viewport: Option<(u32, u32)>,
}

/// `query` format parameters: a question whose answer is returned as `answer`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuerySpec {
    pub prompt: String,
    /// Answer with a passage quoted from the page (`mode: "directQuote"`) instead of free text.
    pub direct_quote: bool,
}

/// `json` format parameters.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsonSpec {
    pub schema: Option<Value>,
    pub prompt: Option<String>,
}

/// Change-tracking diff modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeTrackingMode {
    GitDiff,
    Json,
}

/// `changeTracking` format parameters.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChangeTrackingSpec {
    pub modes: Vec<ChangeTrackingMode>,
    pub schema: Option<Value>,
    pub prompt: Option<String>,
    pub tag: Option<String>,
}

/// Browser actions, executed in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Wait {
        duration: Option<Duration>,
        selector: Option<String>,
    },
    Click {
        selector: String,
        all: bool,
    },
    Write {
        text: String,
    },
    Press {
        key: String,
    },
    Scroll {
        down: bool,
        selector: Option<String>,
    },
    Screenshot(ScreenshotSpec),
    Scrape,
    ExecuteJavascript {
        script: String,
    },
    GeneratePdf {
        format: Option<String>,
        landscape: bool,
        scale: Option<f64>,
    },
}

/// Proxy tier selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProxyMode {
    Basic,
    Enhanced,
    #[default]
    Auto,
}

/// Which fetch engine to use (ferrocrawl extension; Firecrawl always picks automatically).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EngineChoice {
    #[default]
    Auto,
    Http,
    Browser,
}

/// `location` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub country: String,
    pub languages: Vec<String>,
}

impl Default for Location {
    fn default() -> Self {
        Self {
            country: "US".into(),
            languages: Vec::new(),
        }
    }
}

/// PDF parser mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PdfMode {
    Fast,
    #[default]
    Auto,
    Ocr,
}

/// Document parser settings (`parsers`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsers {
    pub pdf: Option<PdfParser>,
    pub image: bool,
}

/// PDF parser options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfParser {
    pub mode: PdfMode,
    pub max_pages: Option<u32>,
    pub pages: bool,
    pub blocks: bool,
    pub page_markers: bool,
}

impl Default for Parsers {
    fn default() -> Self {
        Self {
            pdf: Some(PdfParser::default()),
            image: true,
        }
    }
}

/// Persistent browser profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub save_changes: bool,
}

/// PII redaction mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RedactMode {
    #[default]
    Accurate,
    Aggressive,
    Fast,
}

/// PII replacement style.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReplaceStyle {
    #[default]
    Tag,
    Mask,
    Remove,
}

/// `redactPII` settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactPii {
    pub mode: RedactMode,
    pub entities: Vec<String>,
    pub replace_style: ReplaceStyle,
}

/// All scrape options (also used as `scrapeOptions` by crawl, batch, search).
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeOptions {
    pub formats: Vec<Format>,
    pub only_main_content: bool,
    pub only_clean_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub headers: BTreeMap<String, String>,
    pub wait_for: Duration,
    pub timeout: Duration,
    pub mobile: bool,
    pub skip_tls_verification: bool,
    pub remove_base64_images: bool,
    pub block_ads: bool,
    pub location: Option<Location>,
    pub proxy: ProxyMode,
    pub max_age: Duration,
    pub min_age: Option<Duration>,
    pub store_in_cache: bool,
    pub lockdown: bool,
    pub actions: Vec<Action>,
    pub parsers: Parsers,
    pub profile: Option<Profile>,
    pub redact_pii: Option<RedactPii>,
    pub check_prompt_injection: bool,
    pub zero_data_retention: bool,
    pub engine: EngineChoice,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            formats: vec![Format::Markdown],
            only_main_content: true,
            only_clean_content: false,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            headers: BTreeMap::new(),
            wait_for: Duration::ZERO,
            timeout: Duration::from_millis(60_000),
            mobile: false,
            skip_tls_verification: false,
            remove_base64_images: true,
            block_ads: true,
            location: None,
            proxy: ProxyMode::Auto,
            max_age: Duration::from_millis(172_800_000),
            min_age: None,
            store_in_cache: true,
            lockdown: false,
            actions: Vec::new(),
            parsers: Parsers::default(),
            profile: None,
            redact_pii: None,
            check_prompt_injection: false,
            zero_data_retention: false,
            engine: EngineChoice::Auto,
        }
    }
}

impl ScrapeOptions {
    /// Whether the request carries parameters that make results sensitive: such requests are
    /// never served from or written to the shared cache (`storeInCache` is forced off).
    #[must_use]
    pub fn has_sensitive_parameters(&self) -> bool {
        !self.actions.is_empty() || !self.headers.is_empty() || self.profile.is_some()
    }

    /// Whether this request requires a rendering browser.
    #[must_use]
    pub fn needs_browser(&self) -> bool {
        matches!(self.engine, EngineChoice::Browser)
            || !self.actions.is_empty()
            || !self.wait_for.is_zero()
            || self.profile.is_some()
            || self.formats.iter().any(Format::needs_browser)
    }

    /// Whether `name` is among the requested formats.
    #[must_use]
    pub fn wants(&self, name: &str) -> bool {
        self.formats.iter().any(|f| f.name() == name)
    }

    /// The effective cache write policy after sensitive-parameter and ZDR rules.
    #[must_use]
    pub fn effective_store_in_cache(&self) -> bool {
        self.store_in_cache && !self.has_sensitive_parameters() && !self.zero_data_retention
    }
}

/// A validated scrape request.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeRequest {
    pub url: Url,
    pub options: ScrapeOptions,
}

/// Which engine produced a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineUsed {
    Http,
    Browser,
    Document,
    Cache,
}

impl EngineUsed {
    /// Name reported in `metadata.provider.id` (upstream types `provider` as an object).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EngineUsed::Http => "ferrocrawl-http",
            EngineUsed::Browser => "ferrocrawl-browser",
            EngineUsed::Document => "ferrocrawl-document",
            EngineUsed::Cache => "ferrocrawl-cache",
        }
    }
}

/// Page metadata.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Metadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub language: Option<String>,
    pub keywords: Option<String>,
    pub favicon: Option<String>,
    pub source_url: String,
    pub url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub error: Option<String>,
    pub num_pages: Option<u32>,
    pub provider: Option<String>,
    pub cache_state: Option<&'static str>,
    pub cached_at: Option<String>,
    pub scrape_id: Option<String>,
    pub proxy_used: Option<&'static str>,
    /// LLM tokens this request used, when it used a model.
    pub tokens_used: Option<u64>,
    /// Every other `<meta>` name/property → content(s), passed through.
    pub extra: BTreeMap<String, Value>,
}

/// One extracted `attributes` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeResult {
    pub selector: String,
    pub attribute: String,
    pub values: Vec<String>,
}

/// Results of browser actions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionResults {
    pub screenshots: Vec<String>,
    pub scrapes: Vec<(String, String)>,
    pub javascript_returns: Vec<Value>,
    pub pdfs: Vec<String>,
}

/// Change-tracking result.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeTrackingResult {
    pub previous_scrape_at: Option<String>,
    pub change_status: &'static str,
    pub visibility: &'static str,
    pub diff: Option<Value>,
    pub json: Option<Value>,
}

/// A scraped document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Document {
    pub markdown: Option<String>,
    pub html: Option<String>,
    pub raw_html: Option<String>,
    pub raw_base64: Option<String>,
    pub links: Option<Vec<String>>,
    pub images: Option<Vec<String>>,
    pub attributes: Option<Vec<AttributeResult>>,
    pub screenshot: Option<String>,
    pub summary: Option<String>,
    pub answer: Option<String>,
    pub highlights: Option<String>,
    pub json: Option<Value>,
    pub branding: Option<Value>,
    pub product: Option<Value>,
    pub menu: Option<Value>,
    pub audio: Option<String>,
    pub video: Option<String>,
    pub change_tracking: Option<ChangeTrackingResult>,
    pub actions: Option<ActionResults>,
    pub pages: Option<Vec<(u32, String)>>,
    pub blocks: Option<Value>,
    pub warnings: Vec<String>,
    pub metadata: Metadata,
    /// What the page said about where to go next (crawl discovery). Never serialized.
    pub discovery: Discovery,
}

/// Link discovery data of a fetched page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Every redirect target followed, in order.
    pub redirects: Vec<Url>,
    /// Document links (`<a href>`), absolute.
    pub links: Vec<String>,
    /// `<link rel=canonical>`.
    pub canonical: Option<String>,
}

impl Document {
    /// Add a human-readable warning (joined into the wire `warning` field).
    pub fn warn(&mut self, warning: impl Into<String>) {
        self.warnings.push(warning.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_contract() {
        let o = ScrapeOptions::default();
        assert_eq!(o.formats, vec![Format::Markdown]);
        assert!(o.only_main_content && o.remove_base64_images && o.block_ads && o.store_in_cache);
        assert_eq!(o.timeout, Duration::from_millis(60_000));
        assert_eq!(o.max_age, Duration::from_millis(172_800_000));
        assert_eq!(o.proxy, ProxyMode::Auto);
        assert!(!o.skip_tls_verification);
    }

    #[test]
    fn sensitive_parameters_disable_cache_writes() {
        let mut o = ScrapeOptions::default();
        assert!(o.effective_store_in_cache());
        o.headers.insert("Cookie".into(), "a=b".into());
        assert!(!o.effective_store_in_cache());
        let mut o = ScrapeOptions {
            zero_data_retention: true,
            ..ScrapeOptions::default()
        };
        assert!(!o.effective_store_in_cache());
        o.zero_data_retention = false;
        o.actions.push(Action::Scrape);
        assert!(!o.effective_store_in_cache());
        assert!(o.needs_browser());
    }

    #[test]
    fn llm_and_browser_requirements() {
        assert!(Format::Summary.needs_llm());
        assert!(!Format::Markdown.needs_llm());
        assert!(Format::Screenshot(ScreenshotSpec::default()).needs_browser());
        let ct = Format::ChangeTracking(ChangeTrackingSpec {
            modes: vec![ChangeTrackingMode::GitDiff],
            ..Default::default()
        });
        assert!(!ct.needs_llm());
    }
}
