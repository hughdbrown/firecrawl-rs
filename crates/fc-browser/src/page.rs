//! The page abstraction the engine drives, and the fake used in unit tests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use fc_core::FcResult;
use fc_core::scrape::{Location, ScreenshotSpec};
use serde_json::Value;
use url::Url;

/// How a page should be opened.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageSpec {
    pub user_agent: Option<String>,
    pub accept_language: Option<String>,
    pub mobile: bool,
    pub viewport: Option<(u32, u32)>,
    pub location: Option<Location>,
    /// Caller headers. They are attached only to requests for the navigation's own origin.
    pub headers: BTreeMap<String, String>,
    pub block_ads: bool,
    /// Ignore certificate errors for this page only (never the shared browser).
    pub skip_tls_verification: bool,
    pub profile: Option<ProfileSpec>,
}

/// A persistent profile to open the page in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSpec {
    /// The profile's directory (already scoped to its principal).
    pub dir: PathBuf,
    /// Persist cookies and storage back to the profile when the page closes.
    pub save_changes: bool,
}

/// The main document's response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Navigation {
    pub status: u16,
    pub url: String,
    pub content_type: Option<String>,
}

/// Browser state that can be carried into a new context: cookies (in CDP's own shape) and the
/// storage of the page's origin.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrowserState {
    pub url: String,
    /// CDP `Network.Cookie` objects.
    pub cookies: Vec<Value>,
    /// Origin the storage belongs to.
    pub origin: String,
    pub local_storage: BTreeMap<String, String>,
    pub session_storage: BTreeMap<String, String>,
}

/// Raw DevTools access to a page, for the CDP proxy and the live view. Never hand it to a
/// client: it reaches the whole browser, which other principals share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpAccess {
    /// The browser's WebSocket debugger URL.
    pub ws_url: String,
    /// The browser context the page lives in; `None` when the whole browser is the page's own.
    pub context: Option<String>,
    pub target: String,
}

/// One open page. Every method is a single browser operation.
#[async_trait::async_trait]
pub trait Page: Send + Sync + std::fmt::Debug {
    /// Navigate and wait for the load event.
    async fn navigate(&self, url: &Url, timeout: Duration) -> FcResult<Navigation>;
    /// Wait until the network has been quiet briefly, for at most `max`.
    async fn settle(&self, max: Duration);
    async fn wait_for_selector(&self, selector: &str, timeout: Duration) -> FcResult<()>;
    async fn click(&self, selector: &str, all: bool) -> FcResult<()>;
    /// Type into the focused element.
    async fn write(&self, text: &str) -> FcResult<()>;
    async fn press(&self, key: &str) -> FcResult<()>;
    async fn scroll(&self, down: bool, selector: Option<&str>) -> FcResult<()>;
    /// Evaluate a script in the page and return its (awaited, JSON-serialized) value.
    async fn evaluate(&self, script: &str) -> FcResult<Value>;
    async fn html(&self) -> FcResult<String>;
    async fn url(&self) -> FcResult<String>;
    /// PNG (or JPEG when `quality` is set) bytes, capped at `max_pixels`.
    async fn screenshot(&self, spec: &ScreenshotSpec, max_pixels: u64) -> FcResult<Vec<u8>>;
    async fn pdf(
        &self,
        format: Option<&str>,
        landscape: bool,
        scale: Option<f64>,
    ) -> FcResult<Vec<u8>>;
    /// The computed-style dump consumed by `fc_extract::branding_from_styles`.
    async fn style_dump(&self) -> FcResult<Value>;
    /// Cookies and storage, for a later [`Page::import_state`] in another context.
    async fn export_state(&self) -> FcResult<BrowserState> {
        Err(fc_core::FcError::internal(
            "this page has no exportable state",
        ))
    }
    /// Load cookies and storage before the first navigation. Storage is installed for its origin
    /// before that origin's scripts run.
    async fn import_state(&self, _state: &BrowserState) -> FcResult<()> {
        Err(fc_core::FcError::internal("this page cannot import state"))
    }
    /// Raw DevTools access, when there is any.
    fn cdp_access(&self) -> Option<CdpAccess> {
        None
    }
    /// Number of requests the page-level policy and ad-block layer refused.
    fn blocked_requests(&self) -> u64;
    async fn close(&self);
}

/// Opens pages. The production implementation only ever returns pages that live behind the
/// enforced egress boundary.
#[async_trait::async_trait]
pub trait BrowserBackend: Send + Sync + std::fmt::Debug {
    async fn open(&self, spec: &PageSpec) -> FcResult<Box<dyn Page>>;
    /// Whether browser-backed requests can currently be served, and if not, why.
    async fn availability(&self) -> Result<(), String>;
    /// Pages that can be opened right now without waiting, when the backend knows.
    fn free_pages(&self) -> Option<usize> {
        None
    }
    /// As [`BrowserBackend::free_pages`], for pages with a profile.
    fn free_profile_pages(&self) -> Option<usize> {
        None
    }
    /// Remove containers left by a process that no longer exists.
    async fn sweep_stale(&self) {}
    /// Release every browser and the isolation stack.
    async fn shutdown(&self);
}

/// A backend for platforms or configurations with no isolation mechanism: every request fails
/// with `BROWSER_EGRESS_UNAVAILABLE`.
#[derive(Debug, Clone)]
pub struct UnavailableBackend {
    reason: String,
}

impl UnavailableBackend {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[async_trait::async_trait]
impl BrowserBackend for UnavailableBackend {
    async fn open(&self, _spec: &PageSpec) -> FcResult<Box<dyn Page>> {
        Err(crate::isolation::egress_unavailable(&self.reason))
    }
    async fn availability(&self) -> Result<(), String> {
        Err(self.reason.clone())
    }
    async fn shutdown(&self) {}
}

/// A scripted page for unit tests: records every operation and serves canned content.
#[derive(Debug, Default)]
pub struct FakePage {
    pub html: Mutex<String>,
    pub status: u16,
    pub content_type: Option<String>,
    /// Every operation, in order, e.g. `click:#a`, `write:hi`.
    pub log: std::sync::Arc<Mutex<Vec<String>>>,
    /// Selectors that never appear (waiting for them times out).
    pub missing_selectors: Vec<String>,
    /// Value returned by `evaluate`.
    pub eval_result: Value,
    /// Navigation fails with this error when set.
    pub navigate_error: Option<fc_core::FcError>,
    /// Values `evaluate` returns first, before `eval_result`.
    pub eval_queue: Mutex<std::collections::VecDeque<FcResult<Value>>>,
    /// The state `export_state` returns.
    pub state: BrowserState,
    /// Every state passed to `import_state`.
    pub imported: std::sync::Arc<Mutex<Vec<BrowserState>>>,
    /// What `cdp_access` returns.
    pub access: Option<CdpAccess>,
    /// `click` fails with this error when set.
    pub click_error: Option<fc_core::FcError>,
}

impl FakePage {
    /// A page serving `html` with status 200.
    #[must_use]
    pub fn with_html(html: &str) -> Self {
        Self {
            html: Mutex::new(html.to_string()),
            status: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            ..Self::default()
        }
    }

    fn record(&self, entry: String) {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
    }
}

#[async_trait::async_trait]
impl Page for FakePage {
    async fn navigate(&self, url: &Url, _timeout: Duration) -> FcResult<Navigation> {
        self.record(format!("navigate:{url}"));
        if let Some(e) = &self.navigate_error {
            return Err(e.clone());
        }
        Ok(Navigation {
            status: self.status,
            url: url.to_string(),
            content_type: self.content_type.clone(),
        })
    }
    async fn settle(&self, max: Duration) {
        self.record(format!("settle:{}", max.as_millis()));
    }
    async fn wait_for_selector(&self, selector: &str, _timeout: Duration) -> FcResult<()> {
        self.record(format!("wait:{selector}"));
        if self.missing_selectors.iter().any(|s| s == selector) {
            return Err(fc_core::FcError::new(
                fc_core::ErrorCode::RequestTimeout,
                format!("selector `{selector}` did not appear"),
            ));
        }
        Ok(())
    }
    async fn click(&self, selector: &str, all: bool) -> FcResult<()> {
        self.record(format!("click:{selector}{}", if all { ":all" } else { "" }));
        match &self.click_error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
    async fn write(&self, text: &str) -> FcResult<()> {
        self.record(format!("write:{text}"));
        Ok(())
    }
    async fn press(&self, key: &str) -> FcResult<()> {
        self.record(format!("press:{key}"));
        Ok(())
    }
    async fn scroll(&self, down: bool, selector: Option<&str>) -> FcResult<()> {
        self.record(format!(
            "scroll:{}:{}",
            if down { "down" } else { "up" },
            selector.unwrap_or("")
        ));
        Ok(())
    }
    async fn evaluate(&self, script: &str) -> FcResult<Value> {
        self.record(format!("eval:{script}"));
        let queued = self
            .eval_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();
        queued.unwrap_or_else(|| Ok(self.eval_result.clone()))
    }
    async fn html(&self) -> FcResult<String> {
        Ok(self
            .html
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
    async fn url(&self) -> FcResult<String> {
        Ok("https://fake.test/final".into())
    }
    async fn screenshot(&self, spec: &ScreenshotSpec, _max_pixels: u64) -> FcResult<Vec<u8>> {
        self.record(format!("screenshot:full={}", spec.full_page));
        Ok(b"\x89PNG fake".to_vec())
    }
    async fn pdf(
        &self,
        format: Option<&str>,
        landscape: bool,
        _scale: Option<f64>,
    ) -> FcResult<Vec<u8>> {
        self.record(format!("pdf:{}:{landscape}", format.unwrap_or("")));
        Ok(b"%PDF-fake".to_vec())
    }
    async fn style_dump(&self) -> FcResult<Value> {
        self.record("style_dump".into());
        Ok(
            serde_json::json!({ "colors": [{ "value": "#112233", "property": "color", "count": 3 }] }),
        )
    }
    async fn export_state(&self) -> FcResult<BrowserState> {
        self.record("export_state".into());
        Ok(self.state.clone())
    }
    async fn import_state(&self, state: &BrowserState) -> FcResult<()> {
        self.record("import_state".into());
        self.imported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(state.clone());
        Ok(())
    }
    fn cdp_access(&self) -> Option<CdpAccess> {
        self.access.clone()
    }
    fn blocked_requests(&self) -> u64 {
        0
    }
    async fn close(&self) {
        self.record("close".into());
    }
}

/// A backend handing out one prepared [`FakePage`] per `open` call.
#[derive(Debug, Default)]
pub struct FakeBackend {
    pages: Mutex<Vec<FakePage>>,
    /// Every spec passed to `open`.
    pub opened: Mutex<Vec<PageSpec>>,
    /// What `free_pages` reports.
    pub free: Mutex<Option<usize>>,
}

impl FakeBackend {
    /// A backend that serves `pages` in order.
    #[must_use]
    pub fn new(mut pages: Vec<FakePage>) -> Self {
        pages.reverse();
        Self {
            pages: Mutex::new(pages),
            opened: Mutex::new(Vec::new()),
            free: Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl BrowserBackend for FakeBackend {
    async fn open(&self, spec: &PageSpec) -> FcResult<Box<dyn Page>> {
        self.opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(spec.clone());
        let page = self
            .pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        match page {
            Some(page) => Ok(Box::new(page)),
            None => Err(fc_core::FcError::internal("FakeBackend has no more pages")),
        }
    }
    async fn availability(&self) -> Result<(), String> {
        Ok(())
    }
    fn free_pages(&self) -> Option<usize> {
        *self
            .free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    async fn shutdown(&self) {}
}
