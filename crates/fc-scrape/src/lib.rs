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
mod source_cache;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use fc_adblock::AdBlocker;
use fc_browser::{BrowserBackend, PageSpec, ProfileSpec, RenderRequest, UnavailableBackend};
use fc_core::Clock;
use fc_core::config::Config;
use fc_core::scrape::{
    Action, ActionResults, AttributeResult, ChangeTrackingMode, ChangeTrackingResult,
    ChangeTrackingSpec, Discovery, Document, EngineChoice, EngineUsed, Format, Metadata,
    RedactMode, ScrapeOptions, ScrapeRequest,
};
use fc_core::{
    ArtifactSink, EffectMarker, ErrorCode, FcError, FcResult, InlineArtifacts, JobId, PrincipalId,
};
use fc_extract::ExtractOptions;
use fc_net::{FetchRequest, FetchedResponse, RobotsCache, TargetFetcher};
use fc_pii::Entity;
use fc_policy::RobotsVerdict;
use fc_policy::profile::check_scrape_profile;
use fc_store::CachedSource;
use tokio_util::sync::CancellationToken;
use url::Url;

pub use locale::accept_language;
pub use source_cache::{
    ChangeHistory, FLOW_CONTROL, PRIVACY_TRANSFORMS, SOURCE_AFFECTING, SourceCache,
    StoredSourceCache, content_hash, git_diff, normalized_url, source_cache_key,
    source_fingerprint,
};

/// A desktop and a mobile user agent used when the caller doesn't set one. ferrocrawl always
/// identifies itself; it never impersonates a specific browser build.
const MOBILE_SUFFIX: &str = " Mobile";

/// Client-rendered score above which the HTTP result is flagged as probably incomplete.
const CLIENT_RENDERED_THRESHOLD: f32 = 0.6;

/// How a scrape differs when a job runs it instead of a direct request.
#[derive(Debug, Clone)]
pub struct ScrapeContext {
    /// Check robots.txt here. Crawls check it themselves, under the crawl's own robots options.
    pub check_robots: bool,
    /// Extra delay between request starts on one host (`delay`, robots `Crawl-delay`).
    pub host_delay: Duration,
    /// Told before browser actions start, so they are never replayed.
    pub effects: Option<Arc<dyn EffectMarker>>,
}

impl ScrapeContext {
    /// A direct, synchronous request.
    #[must_use]
    pub fn direct(config: &Config) -> Self {
        Self {
            check_robots: config.fetch.respect_robots_default,
            host_delay: Duration::ZERO,
            effects: None,
        }
    }
}

/// The scrape service.
#[derive(Debug, Clone)]
pub struct Scraper {
    config: Arc<Config>,
    fetcher: TargetFetcher,
    robots: RobotsCache,
    adblock: Option<Arc<AdBlocker>>,
    browser: Arc<dyn BrowserBackend>,
    artifacts: Arc<dyn ArtifactSink>,
    clock: Arc<dyn Clock>,
    source_cache: Option<Arc<dyn SourceCache>>,
    changes: Option<Arc<dyn ChangeHistory>>,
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
            clock: Arc::new(fc_core::SystemClock),
            source_cache: None,
            changes: None,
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

    /// Use `clock` for cache and history time (tests inject a controllable clock).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Serve and store the pre-transformation source cache through `cache`.
    #[must_use]
    pub fn with_source_cache(mut self, cache: Arc<dyn SourceCache>) -> Self {
        self.source_cache = Some(cache);
        self
    }

    /// Record change-tracking snapshots in `history`.
    #[must_use]
    pub fn with_change_history(mut self, history: Arc<dyn ChangeHistory>) -> Self {
        self.changes = Some(history);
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
    /// Validation, policy, robots, network, cache and unsupported-feature errors, each with its
    /// documented code.
    pub async fn scrape_as(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        self.scrape_in(req, principal, &ScrapeContext::direct(&self.config), cancel)
            .await
    }

    /// Reject options this build or the security profile doesn't allow, before any work (or any
    /// job) is created.
    ///
    /// # Errors
    /// `FEATURE_NOT_IMPLEMENTED`, `SECURITY_PROFILE_FORBIDDEN` or a validation error.
    pub fn check_options(&self, options: &ScrapeOptions) -> FcResult<()> {
        preflight(options)?;
        check_scrape_profile(&self.config.security, options)
    }

    /// Scrape one URL in a given context (see [`ScrapeContext`]).
    ///
    /// # Errors
    /// As [`Scraper::scrape_as`].
    pub async fn scrape_in(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        context: &ScrapeContext,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        self.check_options(&req.options)?;
        self.fetcher.policy().check_url(&req.url)?;

        let ua = self.user_agent(&req.options);
        if context.check_robots {
            let rules = self.robots.rules(&req.url, &ua).await;
            if rules.check(req.url.as_str()) == RobotsVerdict::Disallowed {
                return Err(FcError::new(
                    ErrorCode::RobotsBlocked,
                    format!("robots.txt disallows {} for this user agent", req.url),
                ));
            }
        }

        // Source-cache lookup (§2.15.4): the authorization, profile and robots checks above run
        // before any cached content is served. Sensitive parameters, ZDR and change-tracking
        // requests are never served from or written to the cache; browser scrapes have no
        // replayable source and bypass it too.
        let o = &req.options;
        let cacheable =
            o.effective_store_in_cache() && !o.wants("changeTracking") && !o.needs_browser();
        let now = self.clock.now_utc();
        let entry = if cacheable && let Some(cache) = &self.source_cache {
            cache
                .lookup(
                    &self.cache_partition(principal, o),
                    &source_cache_key(req),
                    now,
                )
                .await?
        } else {
            None
        };
        if o.lockdown {
            // Lockdown is cache-only and never fetches; a miss carries no URL.
            return match entry {
                Some(source) => self.cached_document(req, source),
                None => Err(FcError::new(ErrorCode::LockdownCacheMiss, "No cached data")),
            };
        }
        if let Some(min_age) = o.min_age {
            // Cache-only lookup: the cached data must be at least this old, or there is none.
            let min_age = time::Duration::try_from(min_age).unwrap_or(time::Duration::ZERO);
            return match entry.filter(|e| e.created_at <= now.saturating_sub(min_age)) {
                Some(source) => self.cached_document(req, source),
                None => Err(FcError::new(ErrorCode::NoCachedData, "No cached data")),
            };
        }
        let max_age = time::Duration::try_from(o.max_age).unwrap_or(time::Duration::MAX);
        // `maxAge: 0` bypasses the cache read entirely (the pinned docs).
        if !o.max_age.is_zero()
            && let Some(source) = entry.filter(|e| e.created_at >= now.saturating_sub(max_age))
        {
            return self.cached_document(req, source);
        }

        if o.needs_browser() {
            let mut doc = self
                .browser_scrape(req, principal, &ua, context, cancel)
                .await?;
            self.apply_change_tracking(principal, req, &mut doc).await?;
            redact(o, &mut doc);
            return Ok(doc);
        }

        let mut fetch = FetchRequest::get(req.url.clone());
        fetch.headers = req.options.headers.clone();
        fetch.user_agent = Some(ua.clone());
        fetch.accept_language = req.options.location.as_ref().map(accept_language);
        fetch.country = req.options.location.as_ref().map(|l| l.country.clone());
        fetch.proxy = req.options.proxy;
        fetch.skip_tls_verification = req.options.skip_tls_verification;
        fetch.deadline = req.options.timeout;
        fetch.host_delay = context.host_delay;
        let response = self.fetcher.fetch(&fetch, cancel).await?;
        // The cache stores the pre-transformation source: the bytes as fetched, before
        // extraction or redaction, so every hit re-applies the requested transformations.
        if cacheable
            && (200..300).contains(&response.status)
            && let Some(cache) = &self.source_cache
        {
            let now = self.clock.now_utc();
            let source = CachedSource {
                body: response.body.to_vec(),
                final_url: response.url.to_string(),
                status: response.status,
                content_type: response.content_type().map(str::to_string),
                warnings: response.warnings.clone(),
                created_at: now,
            };
            // Retention covers the request's freshness window, but never less than the
            // operator's default TTL.
            let ttl = std::cmp::max(
                Duration::from_millis(self.config.storage.cache_ttl_default_ms),
                o.max_age,
            );
            cache
                .store(
                    &self.cache_partition(principal, o),
                    &source_cache_key(req),
                    &source,
                    now,
                    ttl,
                )
                .await?;
        }
        let (mut doc, needs_javascript) = self.build_document(req, &response)?;
        if needs_javascript && req.options.engine == EngineChoice::Auto {
            // Opportunistic escalation: the caller did not ask for a browser, so when none is
            // available the HTTP result is returned with an explicit warning, never silently.
            doc = match self
                .browser_scrape(req, principal, &ua, context, cancel)
                .await
            {
                Ok(rendered) => rendered,
                Err(e) if e.code == ErrorCode::BrowserEgressUnavailable => {
                    doc.warn(
                        "This page appears to require JavaScript rendering, but no isolated browser \
                         is available (BROWSER_EGRESS_UNAVAILABLE), so the content may be incomplete. \
                         Run `ferrocrawl doctor`.",
                    );
                    doc
                }
                Err(e) => {
                    doc.warn(format!(
                        "This page appears to require JavaScript rendering, but rendering it failed \
                         ({}: {}); the content may be incomplete.",
                        e.code.as_str(),
                        e.message
                    ));
                    doc
                }
            };
        }
        self.apply_change_tracking(principal, req, &mut doc).await?;
        redact(o, &mut doc);
        Ok(doc)
    }

    /// The cache partition: the principal, or the operator's shared partition for
    /// credential-free requests when `storage.shared_cache` is enabled.
    fn cache_partition(&self, principal: &PrincipalId, o: &ScrapeOptions) -> String {
        if self.config.storage.shared_cache && !o.has_sensitive_parameters() {
            "__shared__".into()
        } else {
            principal.as_str().to_string()
        }
    }

    /// Rebuild a document from a cached source through the same pipeline as a miss, so the
    /// requested privacy transformations are re-applied. `cacheState` reports the hit.
    fn cached_document(&self, req: &ScrapeRequest, source: CachedSource) -> FcResult<Document> {
        let url = Url::parse(&source.final_url).unwrap_or_else(|_| req.url.clone());
        let mut headers = http::HeaderMap::new();
        if let Some(content_type) = &source.content_type
            && let Ok(value) = http::HeaderValue::from_str(content_type)
        {
            headers.insert(http::header::CONTENT_TYPE, value);
        }
        let response = FetchedResponse {
            url,
            status: source.status,
            headers,
            body: Bytes::from(source.body),
            redirects: Vec::new(),
            proxy_used: std::borrow::Cow::Borrowed("direct"),
            warnings: source.warnings,
        };
        let (mut doc, _) = self.build_document(req, &response)?;
        doc.metadata.provider = Some(EngineUsed::Cache.as_str().to_string());
        doc.metadata.cache_state = Some("hit");
        doc.metadata.cached_at = Some(rfc3339(source.created_at));
        doc.metadata.scrape_id = Some(JobId::new().to_string());
        // The hit re-applies the requested privacy transformations exactly as a miss would.
        redact(&req.options, &mut doc);
        Ok(doc)
    }

    /// Fill `changeTracking` for a `changeTracking`-format request and record the snapshot.
    /// Runs on the unredacted Markdown so history is stable across redaction variants.
    async fn apply_change_tracking(
        &self,
        principal: &PrincipalId,
        req: &ScrapeRequest,
        doc: &mut Document,
    ) -> FcResult<()> {
        let Some(spec) = req
            .options
            .formats
            .iter()
            .find_map(|f| match f {
                Format::ChangeTracking(spec) => Some(spec.clone()),
                _ => None,
            })
            .map(|spec: ChangeTrackingSpec| spec)
        else {
            return Ok(());
        };
        let Some(history) = &self.changes else {
            return Err(FcError::not_implemented(
                "changeTracking — requires the persistent change history; no storage is \
                 configured for this process",
            ));
        };
        let status = doc.metadata.status_code;
        // `removed` is reported only on positive evidence (404/410). A timeout, 5xx, block or
        // policy failure is an error, never `removed`; other statuses carry no comparison.
        if !(200..300).contains(&status) && !matches!(status, 404 | 410) {
            return Ok(());
        }
        let markdown = doc.markdown.clone().unwrap_or_default();
        let hash = content_hash(&markdown);
        let url =
            normalized_url(&Url::parse(&doc.metadata.url).unwrap_or_else(|_| req.url.clone()));
        let tag = spec.tag.clone().unwrap_or_default();
        let previous = history.previous(principal, &url, &tag).await?;
        let now = self.clock.now_utc();
        if (200..300).contains(&status) {
            history
                .record(
                    principal,
                    &url,
                    &tag,
                    &fc_store::ContentSnapshot {
                        content_hash: hash.clone(),
                        markdown: markdown.clone(),
                        scraped_at: now,
                    },
                )
                .await?;
        }
        let change_status = match &previous {
            None => "new",
            Some(_) if status == 404 || status == 410 => "removed",
            Some(prev) if prev.content_hash == hash => "same",
            Some(_) => "changed",
        };
        let diff = if change_status == "changed"
            && spec.modes.contains(&ChangeTrackingMode::GitDiff)
            && let Some(prev) = &previous
        {
            Some(git_diff(&prev.markdown, &markdown))
        } else {
            None
        };
        doc.change_tracking = Some(ChangeTrackingResult {
            previous_scrape_at: previous.map(|p| rfc3339(p.scraped_at)),
            change_status,
            // Discoverability ("hidden") needs the link graph, which lands with crawl jobs (M9).
            visibility: "visible",
            diff: diff.map(serde_json::Value::String),
            json: None,
        });
        Ok(())
    }

    /// Render in the isolated browser and build the document from the rendered DOM.
    async fn browser_scrape(
        &self,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        user_agent: &str,
        context: &ScrapeContext,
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
            before_actions: context.effects.clone(),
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
            discovery: Discovery {
                redirects: resp.redirects.clone(),
                ..Discovery::default()
            },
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
        doc.discovery.links.clone_from(&analysis.links);
        let meta = analysis.metadata;
        doc.discovery.canonical = meta.canonical;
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

/// RFC 3339 timestamp (the contract's shape for `cachedAt` / `previousScrapeAt`).
fn rfc3339(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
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
    if let Some(spec) = o.formats.iter().find_map(|f| match f {
        Format::ChangeTracking(spec) => Some(spec),
        _ => None,
    }) {
        if spec.modes.contains(&ChangeTrackingMode::Json) {
            return Err(FcError::not_implemented(
                "changeTracking modes.json (field-level comparison needs the model, M11)",
            ));
        }
        if spec.schema.is_some() || spec.prompt.is_some() {
            return Err(FcError::not_implemented(
                "changeTracking schema/prompt (json mode, M11)",
            ));
        }
        if !o.formats.iter().any(|f| matches!(f, Format::Markdown)) {
            return Err(FcError::bad_request(
                "changeTracking compares Markdown and requires the markdown format",
            ));
        }
        if o.zero_data_retention {
            return Err(FcError::bad_request(
                "changeTracking stores content snapshots (storage class 3) and is not available \
                 with zeroDataRetention",
            ));
        }
    }
    for format in &o.formats {
        let milestone = match format {
            Format::Summary
            | Format::Json(_)
            | Format::Question(_)
            | Format::Product
            | Format::Menu => Some("M11 (LLM features)"),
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
        assert!(
            preflight(&o).is_ok(),
            "lockdown is cache-only and built (M8)"
        );
        assert!(preflight(&ScrapeOptions::default()).is_ok());
    }

    #[test]
    fn change_tracking_preflight_rules() {
        let tracking = |body: serde_json::Value| {
            fc_wire::parse_scrape_request(&body)
                .map(|r| r.options)
                .unwrap_or_else(|_| panic!("request must parse: {body}"))
        };
        // git-diff mode with markdown is accepted; the modes enum is validated by fc-wire.
        let o = tracking(serde_json::json!({
            "url": "https://example.com",
            "formats": ["markdown", {"type": "changeTracking", "modes": ["git-diff"]}]
        }));
        assert!(preflight(&o).is_ok());
        // json mode, schema and prompt need the model (M11).
        for body in [
            serde_json::json!({"url": "https://example.com",
                "formats": ["markdown", {"type": "changeTracking", "modes": ["json"]}]}),
            serde_json::json!({"url": "https://example.com",
                "formats": ["markdown", {"type": "changeTracking", "schema": {}}]}),
            serde_json::json!({"url": "https://example.com",
                "formats": ["markdown", {"type": "changeTracking", "prompt": "p"}]}),
        ] {
            let err = preflight(&tracking(body.clone())).unwrap_err();
            assert_eq!(err.code, ErrorCode::FeatureNotImplemented, "{err:?}");
        }
        // Markdown is required, and class-3 history is unavailable under ZDR.
        let missing_md = tracking(serde_json::json!({
            "url": "https://example.com",
            "formats": [{"type": "changeTracking", "modes": ["git-diff"]}]
        }));
        let err = preflight(&missing_md).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        let zdr = ScrapeOptions {
            formats: vec![
                Format::Markdown,
                Format::ChangeTracking(fc_core::scrape::ChangeTrackingSpec::default()),
            ],
            zero_data_retention: true,
            ..ScrapeOptions::default()
        };
        let err = preflight(&zdr).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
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
