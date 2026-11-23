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
        Ok(())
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
        Ok(self.eval_result.clone())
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
}

impl FakeBackend {
    /// A backend that serves `pages` in order.
    #[must_use]
    pub fn new(mut pages: Vec<FakePage>) -> Self {
        pages.reverse();
        Self {
            pages: Mutex::new(pages),
            opened: Mutex::new(Vec::new()),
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
    async fn shutdown(&self) {}
}
