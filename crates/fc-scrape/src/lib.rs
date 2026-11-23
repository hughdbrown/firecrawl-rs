//! Scrape orchestrator: preflight → policy → robots → fetch → dispatch → extract → formats →
//! redaction.
//!
//! Two engines: HTTP (`fc-net`) and the browser (`fc-browser`, only ever behind the enforced
//! egress boundary). Requests that need a browser (actions, `waitFor`, screenshots, branding,
//! profiles, `x-engine: browser`) fail with `BROWSER_EGRESS_UNAVAILABLE` when none is available;
//! they never degrade to an HTTP-only result. Options and formats whose milestones have not
//! landed are rejected explicitly with `FEATURE_NOT_IMPLEMENTED` naming the field
//! (`PROMPT.md` §2.15.2); nothing is silently ignored.

mod locale;

use std::sync::Arc;

use base64::Engine as _;
use fc_adblock::AdBlocker;
use fc_browser::{BrowserBackend, PageSpec, ProfileSpec, RenderRequest, UnavailableBackend};
use fc_core::config::Config;
use fc_core::scrape::{
    Action, ActionResults, AttributeResult, Document, EngineChoice, EngineUsed, Format, Metadata,
    RedactMode, ScrapeOptions, ScrapeRequest,
};
use fc_core::{ArtifactSink, ErrorCode, FcError, FcResult, InlineArtifacts, JobId, PrincipalId};
use fc_extract::ExtractOptions;
use fc_net::{FetchRequest, FetchedResponse, RobotsCache, TargetFetcher};
use fc_pii::Entity;
use fc_policy::RobotsVerdict;
use fc_policy::profile::check_scrape_profile;
use tokio_util::sync::CancellationToken;

pub use locale::accept_language;

/// A desktop and a mobile user agent used when the caller doesn't set one. ferrocrawl always
/// identifies itself; it never impersonates a specific browser build.
const MOBILE_SUFFIX: &str = " Mobile";

/// Client-rendered score above which the HTTP result is flagged as probably incomplete.
const CLIENT_RENDERED_THRESHOLD: f32 = 0.6;

/// The scrape service.
#[derive(Debug, Clone)]
pub struct Scraper {
    config: Arc<Config>,
    fetcher: TargetFetcher,
    robots: RobotsCache,
    adblock: Option<Arc<AdBlocker>>,
    browser: Arc<dyn BrowserBackend>,
    artifacts: Arc<dyn ArtifactSink>,
}

impl Scraper {
    /// Build a scraper with no browser (browser-backed requests fail with
    /// `BROWSER_EGRESS_UNAVAILABLE`) and inline (`data:` URL) artifacts.
    #[must_use]
    pub fn new(
        config: Arc<Config>,
        fetcher: TargetFetcher,
        robots: RobotsCache,
        adblock: Option<Arc<AdBlocker>>,
    ) -> Self {
        Self {
            config,
            fetcher,
            robots,
            adblock,
            browser: Arc::new(UnavailableBackend::new(
                "no browser engine is configured for this process",
            )),
            artifacts: Arc::new(InlineArtifacts),
        }
    }

    /// Use `browser` for browser-backed requests.
    #[must_use]
    pub fn with_browser(mut self, browser: Arc<dyn BrowserBackend>) -> Self {
        self.browser = browser;
        self
    }

    /// Store screenshots and PDFs through `artifacts`.
    #[must_use]
    pub fn with_artifacts(mut self, artifacts: Arc<dyn ArtifactSink>) -> Self {
        self.artifacts = artifacts;
        self
    }

    /// Share the guarded fetcher with another service using the same resolver and policy.
    #[must_use]
    pub fn fetcher(&self) -> TargetFetcher {
        self.fetcher.clone()
    }

    /// Share the robots cache with discovery services.
    #[must_use]
    pub fn robots(&self) -> RobotsCache {
        self.robots.clone()
    }

    /// The browser backend in use (for readiness reporting and shutdown).
    #[must_use]
    pub fn browser(&self) -> &Arc<dyn BrowserBackend> {
        &self.browser
    }

    /// Scrape one URL as the local principal.
    ///
    /// # Errors
    /// As [`Scraper::scrape_as`].
    pub async fn scrape(
        &self,
        req: &ScrapeRequest,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        self.scrape_as(req, &PrincipalId::local(), cancel).await
    }

    /// Scrape one URL on behalf of `principal`, who owns any artifact or profile involved.
    ///
    /// # Errors
    /// Validation, policy, robots, network and unsupported-feature errors, each with its
    /// documented code.
    pub async fn scrape_as(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        preflight(&req.options)?;
        check_scrape_profile(&self.config.security, &req.options)?;
        self.fetcher.policy().check_url(&req.url)?;

        let ua = self.user_agent(&req.options);
        if self.config.fetch.respect_robots_default {
            let rules = self.robots.rules(&req.url, &ua).await;
            if rules.check(req.url.as_str()) == RobotsVerdict::Disallowed {
                return Err(FcError::new(
                    ErrorCode::RobotsBlocked,
                    format!("robots.txt disallows {} for this user agent", req.url),
                ));
            }
        }

        if req.options.needs_browser() {
            return self.browser_scrape(req, principal, &ua, cancel).await;
        }

        let mut fetch = FetchRequest::get(req.url.clone());
        fetch.headers = req.options.headers.clone();
        fetch.user_agent = Some(ua.clone());
        fetch.accept_language = req.options.location.as_ref().map(accept_language);
        fetch.country = req.options.location.as_ref().map(|l| l.country.clone());
        fetch.proxy = req.options.proxy;
        fetch.skip_tls_verification = req.options.skip_tls_verification;
        fetch.deadline = req.options.timeout;
        let response = self.fetcher.fetch(&fetch, cancel).await?;
        let (mut doc, needs_javascript) = self.build_document(req, &response)?;
        if needs_javascript && req.options.engine == EngineChoice::Auto {
            // Opportunistic escalation: the caller did not ask for a browser, so when none is
            // available the HTTP result is returned with an explicit warning, never silently.
            match self.browser_scrape(req, principal, &ua, cancel).await {
                Ok(rendered) => return Ok(rendered),
                Err(e) if e.code == ErrorCode::BrowserEgressUnavailable => doc.warn(
                    "This page appears to require JavaScript rendering, but no isolated browser \
                     is available (BROWSER_EGRESS_UNAVAILABLE), so the content may be incomplete. \
                     Run `ferrocrawl doctor`.",
                ),
                Err(e) => doc.warn(format!(
                    "This page appears to require JavaScript rendering, but rendering it failed \
                     ({}: {}); the content may be incomplete.",
                    e.code.as_str(),
                    e.message
                )),
            }
        }
        Ok(doc)
    }

    /// Render in the isolated browser and build the document from the rendered DOM.
    async fn browser_scrape(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        user_agent: &str,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        let o = &req.options;
        self.fetcher.precheck(&req.url).await?;
        let screenshot = o.formats.iter().find_map(|f| match f {
            Format::Screenshot(spec) => Some(spec.clone()),
            _ => None,
        });
        let request = RenderRequest {
            url: req.url.clone(),
            spec: PageSpec {
                user_agent: Some(user_agent.to_string()),
                accept_language: o.location.as_ref().map(accept_language),
                mobile: o.mobile,
                viewport: None,
                location: o.location.clone(),
                headers: o.headers.clone(),
                block_ads: o.block_ads,
                skip_tls_verification: o.skip_tls_verification,
                profile: o.profile.as_ref().map(|p| ProfileSpec {
                    dir: fc_browser::profile_path(
                        std::path::Path::new(&self.config.browser.profiles_dir),
                        principal.as_str(),
                        &p.name,
                    ),
                    save_changes: p.save_changes,
                }),
            },
            wait_for: o.wait_for,
            timeout: o.timeout,
            actions: o.actions.clone(),
            screenshot,
            style_dump: o.wants("branding"),
            max_screenshot_pixels: self.config.budgets.max_screenshot_pixels,
        };
        let rendered = fc_browser::render(self.browser.as_ref(), &request, cancel).await?;
        let final_url = url::Url::parse(&rendered.final_url).unwrap_or_else(|_| req.url.clone());
        let status = rendered.navigation.status;
        let mut doc = Document {
            metadata: Metadata {
                source_url: req.url.to_string(),
                url: final_url.to_string(),
                status_code: status,
                content_type: rendered.navigation.content_type.clone(),
                provider: Some(EngineUsed::Browser.as_str().to_string()),
                proxy_used: Some("basic"),
                cache_state: Some("miss"),
                scrape_id: Some(JobId::new().to_string()),
                error: (status >= 400).then(|| http_reason(status).to_string()),
                ..Metadata::default()
            },
            ..Document::default()
        };
        if o.wants("rawBase64") {
            doc.raw_base64 =
                Some(base64::engine::general_purpose::STANDARD.encode(rendered.html.as_bytes()));
        }
        self.html_formats(o, &rendered.html, &final_url, &mut doc)?;
        if let Some(bytes) = rendered.screenshot {
            doc.screenshot = Some(
                self.artifacts
                    .store(principal, image_type(&bytes), bytes)
                    .await?,
            );
        }
        if let Some(dump) = &rendered.style_dump {
            doc.branding = Some(fc_extract::branding_from_styles(dump));
        }
        if !o.actions.is_empty() {
            let mut results = ActionResults {
                scrapes: rendered.actions.scrapes,
                javascript_returns: rendered.actions.javascript_returns,
                ..ActionResults::default()
            };
            for bytes in rendered.actions.screenshots {
                results.screenshots.push(
                    self.artifacts
                        .store(principal, image_type(&bytes), bytes)
                        .await?,
                );
            }
            for bytes in rendered.actions.pdfs {
                results.pdfs.push(
                    self.artifacts
                        .store(principal, "application/pdf", bytes)
                        .await?,
                );
            }
            doc.actions = Some(results);
        }
        redact(o, &mut doc);
        Ok(doc)
    }

    fn user_agent(&self, options: &ScrapeOptions) -> String {
        let base = self.config.fetch.user_agent.clone();
        if options.mobile {
            format!("{base}{MOBILE_SUFFIX}")
        } else {
            base
        }
    }

    /// Build the document from an HTTP response. The flag reports whether the page looks
    /// client-rendered (its content probably needs JavaScript).
    fn build_document(
        &self,
        req: &ScrapeRequest,
        resp: &FetchedResponse,
    ) -> FcResult<(Document, bool)> {
        let content_type = resp.content_type().map(str::to_string);
        let kind = ContentKind::from_response(content_type.as_deref(), &resp.body);
        let options = &req.options;
        let mut doc = Document {
            metadata: Metadata {
                source_url: req.url.to_string(),
                url: resp.url.to_string(),
                status_code: resp.status,
                content_type: content_type.clone(),
                provider: Some(EngineUsed::Http.as_str().to_string()),
                // The contract's `proxyUsed` is a tier name; a country-tagged pool is a
                // basic-tier pool, geo-routed.
                proxy_used: Some(match resp.proxy_used.as_ref() {
                    "enhanced" => "enhanced",
                    _ => "basic",
                }),
                cache_state: Some("miss"),
                scrape_id: Some(JobId::new().to_string()),
                error: (resp.status >= 400).then(|| http_reason(resp.status).to_string()),
                ..Metadata::default()
            },
            warnings: resp.warnings.clone(),
            ..Document::default()
        };
        if options.wants("rawBase64") {
            doc.raw_base64 = Some(base64::engine::general_purpose::STANDARD.encode(&resp.body));
        }
        let mut needs_javascript = false;
        match kind {
            ContentKind::Html => {
                let html = fc_extract::decode_html(&resp.body, content_type.as_deref());
                needs_javascript = self.html_formats(options, &html, &resp.url, &mut doc)?;
            }
            ContentKind::Text => {
                let text = fc_extract::decode_html(&resp.body, content_type.as_deref());
                if options.wants("markdown") {
                    doc.markdown = Some(fc_extract::normalize_markdown(&text));
                }
                if options.wants("rawHtml") {
                    doc.raw_html = Some(text.clone());
                }
                if let Some(Format::Highlights(q)) =
                    options.formats.iter().find(|f| f.name() == "highlights")
                {
                    doc.highlights = Some(fc_extract::highlights(&text, q, 2000));
                }
            }
            ContentKind::Pdf => {
                return Err(FcError::not_implemented(
                    "parsers.pdf (document parsing lands in M7)",
                ));
            }
            ContentKind::Image => {
                return Err(FcError::not_implemented(
                    "parsers.image (image OCR lands in M7)",
                ));
            }
            ContentKind::Binary => {
                if !options.wants("rawBase64") {
                    return Err(FcError::new(
                        ErrorCode::UnsupportedSite,
                        format!(
                            "unsupported content type `{}`; request the rawBase64 format to receive the bytes",
                            content_type.unwrap_or_default()
                        ),
                    ));
                }
            }
        }
        redact(options, &mut doc);
        Ok((doc, needs_javascript))
    }

    /// Fill the HTML-derived formats and metadata. Returns whether the page looks
    /// client-rendered.
    fn html_formats(
        &self,
        options: &ScrapeOptions,
        html: &str,
        page_url: &url::Url,
        doc: &mut Document,
    ) -> FcResult<bool> {
        let analysis = fc_extract::analyze(html, page_url);
        let meta = analysis.metadata;
        doc.metadata.title = meta.title;
        doc.metadata.description = meta.description;
        doc.metadata.language = meta.language;
        doc.metadata.keywords = meta.keywords;
        doc.metadata.favicon = meta.favicon;
        doc.metadata.extra = meta.extra;

        let needs_javascript = analysis.client_rendered_score >= CLIENT_RENDERED_THRESHOLD;

        let mut exclude = options.exclude_tags.clone();
        if options.block_ads
            && let Some(blocker) = &self.adblock
        {
            let (classes, ids) = class_and_id_tokens(html);
            exclude.extend(blocker.hide_selectors(
                page_url.as_str(),
                classes.iter().map(String::as_str),
                ids.iter().map(String::as_str),
            ));
        }
        let extract = ExtractOptions {
            only_main_content: options.only_main_content,
            include_tags: options.include_tags.clone(),
            exclude_tags: exclude,
            remove_base64_images: options.remove_base64_images,
        };
        let needs_clean =
            options.wants("markdown") || options.wants("html") || options.wants("highlights");
        let cleaned = if needs_clean {
            Some(
                fc_extract::clean_html(html, page_url, &extract)
                    .map_err(|e| FcError::bad_request(e.to_string()))?,
            )
        } else {
            None
        };
        let markdown = cleaned.as_deref().map(fc_extract::to_markdown);
        for format in &options.formats {
            match format {
                Format::Markdown => doc.markdown.clone_from(&markdown),
                Format::Html => doc.html.clone_from(&cleaned),
                Format::RawHtml => doc.raw_html = Some(html.to_string()),
                Format::Links => doc.links = Some(analysis.links.clone()),
                Format::Images => doc.images = Some(analysis.images.clone()),
                Format::Attributes(selectors) => {
                    let results: Vec<AttributeResult> =
                        fc_extract::extract_attributes(html, selectors);
                    doc.attributes = Some(results);
                }
                Format::Highlights(query) => {
                    doc.highlights = Some(fc_extract::highlights(
                        markdown.as_deref().unwrap_or(""),
                        query,
                        2000,
                    ));
                }
                Format::RawBase64 => {}
                // Screenshot and branding are filled by the browser path; the rest are
                // rejected in preflight.
                _ => {}
            }
        }
        Ok(needs_javascript)
    }
}

/// Apply the requested PII redaction to the Markdown.
fn redact(options: &ScrapeOptions, doc: &mut Document) {
    if let Some(redact) = &options.redact_pii {
        let entities: Vec<Entity> = redact
            .entities
            .iter()
            .filter_map(|e| Entity::parse(e))
            .collect();
        if let Some(md) = doc.markdown.as_mut() {
            *md = fc_pii::redact(md, &entities, redact.replace_style);
        }
    }
}

/// Screenshots are PNG unless a JPEG quality was requested.
fn image_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else {
        "image/png"
    }
}

/// Explicitly reject options and formats whose milestones have not landed.
fn preflight(o: &ScrapeOptions) -> FcResult<()> {
    for format in &o.formats {
        let milestone = match format {
            Format::Summary
            | Format::Json(_)
            | Format::Question(_)
            | Format::Product
            | Format::Menu => Some("M11 (LLM features)"),
            Format::ChangeTracking(_) => Some("M8 (change tracking)"),
            Format::Audio | Format::Video => Some("M17 (media)"),
            _ => None,
        };
        if let Some(m) = milestone {
            return Err(FcError::not_implemented(&format!(
                "formats.{} — lands in {m}",
                format.name()
            )));
        }
    }
    let unbuilt: &[(&str, bool)] = &[
        ("lockdown (cache, M8)", o.lockdown),
        ("minAge (cache, M8)", o.min_age.is_some()),
        ("checkPromptInjection (M11)", o.check_prompt_injection),
        ("onlyCleanContent (M11)", o.only_clean_content),
    ];
    if let Some((name, _)) = unbuilt.iter().find(|(_, set)| *set) {
        return Err(FcError::not_implemented(name));
    }
    if o.zero_data_retention {
        // §2.15.4: features that need the artifact class or a persisted profile are rejected
        // under ZDR instead of degrading silently.
        let stores_artifact = o.wants("screenshot")
            || o.actions
                .iter()
                .any(|a| matches!(a, Action::Screenshot(_) | Action::GeneratePdf { .. }));
        if stores_artifact {
            return Err(FcError::bad_request(
                "screenshots and generated PDFs are stored artifacts and are not available with \
                 zeroDataRetention",
            ));
        }
        if o.profile.as_ref().is_some_and(|p| p.save_changes) {
            return Err(FcError::bad_request(
                "profile.saveChanges persists browser state and is not available with \
                 zeroDataRetention",
            ));
        }
    }
    if let Some(redact) = &o.redact_pii {
        if redact.mode != RedactMode::Fast {
            return Err(FcError::not_implemented(
                "redactPII mode accurate/aggressive (model-based, M11); use {\"mode\": \"fast\"}",
            ));
        }
        if let Some(bad) = redact
            .entities
            .iter()
            .find(|e| Entity::parse(e).is_some_and(|ent| !ent.pattern_detectable()))
        {
            return Err(FcError::not_implemented(&format!(
                "redactPII entity {bad} in fast mode (needs the model, M11)"
            )));
        }
        if let Some(bad) = redact.entities.iter().find(|e| Entity::parse(e).is_none()) {
            return Err(FcError::bad_request(format!(
                "unknown redactPII entity `{bad}`"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentKind {
    Html,
    Text,
    Pdf,
    Image,
    Binary,
}

impl ContentKind {
    fn from_response(content_type: Option<&str>, body: &[u8]) -> Self {
        let mime = content_type
            .and_then(|c| c.split(';').next())
            .map(|c| c.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if body.starts_with(b"%PDF-") || mime == "application/pdf" {
            return Self::Pdf;
        }
        match mime.as_str() {
            "" => {
                let head =
                    String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
                if head.contains("<html") || head.contains("<!doctype html") {
                    Self::Html
                } else {
                    Self::Text
                }
            }
            "text/html" | "application/xhtml+xml" => Self::Html,
            m if m.starts_with("text/")
                || m.ends_with("+json")
                || m.ends_with("/json")
                || m.ends_with("/xml")
                || m.ends_with("+xml") =>
            {
                Self::Text
            }
            m if m.starts_with("image/") => Self::Image,
            _ => Self::Binary,
        }
    }
}

fn class_and_id_tokens(html: &str) -> (Vec<String>, Vec<String>) {
    let doc = scraper::Html::parse_document(html);
    let mut classes = std::collections::BTreeSet::new();
    let mut ids = std::collections::BTreeSet::new();
    for node in doc.tree.nodes() {
        if let Some(el) = node.value().as_element() {
            for c in el.classes() {
                classes.insert(c.to_string());
            }
            if let Some(id) = el.id() {
                ids.insert(id.to_string());
            }
        }
    }
    (classes.into_iter().collect(), ids.into_iter().collect())
}

fn http_reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        410 => "Gone",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "HTTP error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::scrape::{JsonSpec, RedactPii};

    #[test]
    fn preflight_rejects_unbuilt_features_by_name() {
        let o = ScrapeOptions {
            formats: vec![Format::Json(JsonSpec::default())],
            ..ScrapeOptions::default()
        };
        let err = preflight(&o).unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotImplemented);
        assert!(err.message.contains("formats.json"));
        let o = ScrapeOptions {
            lockdown: true,
            ..ScrapeOptions::default()
        };
        assert!(preflight(&o).unwrap_err().message.contains("lockdown"));
        assert!(preflight(&ScrapeOptions::default()).is_ok());
    }

    #[test]
    fn redaction_modes() {
        let accurate = ScrapeOptions {
            redact_pii: Some(RedactPii::default()),
            ..ScrapeOptions::default()
        };
        assert_eq!(
            preflight(&accurate).unwrap_err().code,
            ErrorCode::FeatureNotImplemented
        );
        let fast = RedactPii {
            mode: RedactMode::Fast,
            ..RedactPii::default()
        };
        let ok = ScrapeOptions {
            redact_pii: Some(fast.clone()),
            ..ScrapeOptions::default()
        };
        assert!(preflight(&ok).is_ok());
        let person = RedactPii {
            entities: vec!["PERSON".into()],
            ..fast.clone()
        };
        let o = ScrapeOptions {
            redact_pii: Some(person),
            ..ScrapeOptions::default()
        };
        assert_eq!(
            preflight(&o).unwrap_err().code,
            ErrorCode::FeatureNotImplemented
        );
        let bogus = RedactPii {
            entities: vec!["NOPE".into()],
            ..fast
        };
        let o = ScrapeOptions {
            redact_pii: Some(bogus),
            ..ScrapeOptions::default()
        };
        assert_eq!(preflight(&o).unwrap_err().code, ErrorCode::BadRequest);
    }

    #[test]
    fn content_kind_dispatch() {
        assert_eq!(
            ContentKind::from_response(Some("text/html; charset=utf-8"), b""),
            ContentKind::Html
        );
        assert_eq!(
            ContentKind::from_response(Some("application/json"), b"{}"),
            ContentKind::Text
        );
        assert_eq!(
            ContentKind::from_response(Some("application/octet-stream"), b"%PDF-1.7"),
            ContentKind::Pdf
        );
        assert_eq!(
            ContentKind::from_response(Some("image/png"), b""),
            ContentKind::Image
        );
        assert_eq!(
            ContentKind::from_response(None, b"<!DOCTYPE html><html>"),
            ContentKind::Html
        );
        assert_eq!(
            ContentKind::from_response(Some("application/zip"), b"PK"),
            ContentKind::Binary
        );
    }
}
