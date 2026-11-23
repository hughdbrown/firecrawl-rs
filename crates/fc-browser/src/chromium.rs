//! The production backend: pages in a containerised Chromium behind the egress gateway.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use fc_adblock::AdBlocker;
use fc_core::scrape::ScreenshotSpec;
use fc_core::{ErrorCode, FcError, FcResult};
use fc_policy::{EGRESS_REFUSAL_HEADER, EgressPolicy, same_origin};
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::Url;

use crate::cdp::{CdpClient, CdpEvent, debugger_url};
use crate::geo;
use crate::isolation::ContainerIsolation;
use crate::page::{BrowserBackend, Navigation, Page, PageSpec};

const DESKTOP_VIEWPORT: (u32, u32) = (1280, 800);
const MOBILE_VIEWPORT: (u32, u32) = (390, 844);
const QUIET_WINDOW: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
struct PageState {
    main_frame: Option<String>,
    navigation: Option<Navigation>,
    refusal: Option<String>,
    loaded: bool,
    in_flight: HashSet<String>,
    last_activity: Option<Instant>,
    origin: Option<Url>,
}

#[derive(Debug)]
struct Shared {
    client: CdpClient,
    session: String,
    state: Mutex<PageState>,
    changed: Notify,
    blocked: AtomicU64,
    policy: Arc<EgressPolicy>,
    adblock: Option<Arc<AdBlocker>>,
    headers: Vec<(String, String)>,
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, PageState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn call(&self, method: &str, params: Value) -> FcResult<Value> {
        self.client.call(Some(&self.session), method, params).await
    }

    /// Decide one paused request: the page-level second layer (policy + ad blocking). The
    /// gateway remains the enforcement point.
    fn decide(&self, params: &Value) -> (&'static str, Value) {
        let request_id = params.get("requestId").cloned().unwrap_or(Value::Null);
        let url_text = params
            .pointer("/request/url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let method = params
            .pointer("/request/method")
            .and_then(Value::as_str)
            .unwrap_or("GET");
        let kind = params
            .get("resourceType")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_ascii_lowercase();
        let fail = |reason: &str| {
            self.blocked.fetch_add(1, Ordering::Relaxed);
            (
                "Fetch.failRequest",
                json!({ "requestId": request_id, "errorReason": reason }),
            )
        };
        let Ok(url) = Url::parse(url_text) else {
            return fail("Failed");
        };
        if matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            // Policy speaks http/https; WebSocket schemes map onto them.
            let mut checked = url.clone();
            let mapped = match url.scheme() {
                "ws" => "http",
                "wss" => "https",
                other => other,
            };
            let _ = checked.set_scheme(mapped);
            if self.policy.check_url(&checked).is_err() {
                return fail("AddressUnreachable");
            }
        }
        let origin = self.state().origin.clone();
        if kind != "document"
            && let Some(blocker) = &self.adblock
            && let Some(source) = &origin
            && blocker.should_block(url.as_str(), source.as_str(), adblock_type(&kind), method)
        {
            return fail("BlockedByClient");
        }
        // Caller headers go only to the navigation's own origin.
        if !self.headers.is_empty()
            && origin.as_ref().is_some_and(|o| same_origin(o, &url))
            && let Some(existing) = params
                .pointer("/request/headers")
                .and_then(Value::as_object)
        {
            let mut merged: Vec<Value> = existing
                .iter()
                .filter(|(name, _)| {
                    !self
                        .headers
                        .iter()
                        .any(|(h, _)| h.eq_ignore_ascii_case(name))
                })
                .map(|(name, value)| json!({ "name": name, "value": value.as_str().unwrap_or("") }))
                .collect();
            merged.extend(
                self.headers
                    .iter()
                    .map(|(n, v)| json!({ "name": n, "value": v })),
            );
            return (
                "Fetch.continueRequest",
                json!({ "requestId": request_id, "headers": merged }),
            );
        }
        ("Fetch.continueRequest", json!({ "requestId": request_id }))
    }

    fn on_event(self: &Arc<Self>, event: &CdpEvent) {
        let p = &event.params;
        match event.method.as_str() {
            "Fetch.requestPaused" => {
                let (method, params) = self.decide(p);
                let shared = self.clone();
                tokio::spawn(async move {
                    let _ = shared.call(method, params).await;
                });
            }
            "Network.requestWillBeSent" => {
                if let Some(id) = p.get("requestId").and_then(Value::as_str) {
                    let mut state = self.state();
                    state.in_flight.insert(id.to_string());
                    state.last_activity = Some(Instant::now());
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(id) = p.get("requestId").and_then(Value::as_str) {
                    let mut state = self.state();
                    state.in_flight.remove(id);
                    state.last_activity = Some(Instant::now());
                }
            }
            "Network.responseReceived" => {
                let is_document = p.get("type").and_then(Value::as_str) == Some("Document");
                let frame = p.get("frameId").and_then(Value::as_str);
                let mut state = self.state();
                if is_document && frame.is_some() && frame == state.main_frame.as_deref() {
                    let header = |name: &str| -> Option<String> {
                        p.pointer("/response/headers")
                            .and_then(Value::as_object)
                            .and_then(|h| h.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))
                            .and_then(|(_, v)| v.as_str())
                            .map(str::to_string)
                    };
                    state.refusal = header(EGRESS_REFUSAL_HEADER);
                    state.navigation = Some(Navigation {
                        status: p
                            .pointer("/response/status")
                            .and_then(Value::as_u64)
                            .and_then(|s| u16::try_from(s).ok())
                            .unwrap_or(0),
                        url: p
                            .pointer("/response/url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        content_type: header("content-type"),
                    });
                }
            }
            "Page.loadEventFired" => {
                self.state().loaded = true;
                self.changed.notify_waiters();
            }
            "Page.javascriptDialogOpening" => {
                let shared = self.clone();
                tokio::spawn(async move {
                    let _ = shared
                        .call("Page.handleJavaScriptDialog", json!({ "accept": true }))
                        .await;
                });
            }
            _ => {}
        }
    }
}

fn adblock_type(resource_type: &str) -> &str {
    match resource_type {
        "xhr" | "fetch" => "xmlhttprequest",
        "websocket" => "websocket",
        "stylesheet" | "script" | "image" | "font" | "media" | "ping" => resource_type,
        _ => "other",
    }
}

fn navigation_error(text: &str) -> FcError {
    let code = if text.contains("ERR_ADDRESS_UNREACHABLE") || text.contains("ERR_BLOCKED_BY_CLIENT")
    {
        ErrorCode::UrlBlocked
    } else if text.contains("TIMED_OUT") {
        ErrorCode::RequestTimeout
    } else {
        ErrorCode::BadGateway
    };
    FcError::new(
        code,
        format!("the browser could not load the page ({text})"),
    )
}

fn js_string(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

fn eval_error(result: &Value) -> Option<FcError> {
    result.get("exceptionDetails").map(|details| {
        let text = details
            .pointer("/exception/description")
            .or_else(|| details.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("script threw");
        FcError::bad_request(format!("script failed in the page: {text}"))
    })
}

/// What a page holds until it closes.
#[derive(Debug)]
struct Lease {
    _permit: OwnedSemaphorePermit,
    context: Option<String>,
    target: String,
    profile: Option<ProfileLease>,
}

#[derive(Debug)]
struct ProfileLease {
    slot: usize,
    _slot_permit: OwnedSemaphorePermit,
    _lock: Option<OwnedMutexGuard<()>>,
    scratch: Option<tempfile::TempDir>,
}

/// A page in the isolated Chromium.
#[derive(Debug)]
pub struct ChromiumPage {
    shared: Arc<Shared>,
    browser: CdpClient,
    backend: Arc<Inner>,
    lease: tokio::sync::Mutex<Option<Lease>>,
    pump: tokio::task::JoinHandle<()>,
    spec: PageSpec,
}

impl ChromiumPage {
    async fn eval(&self, expression: &str, timeout: Duration) -> FcResult<Value> {
        let result = self
            .shared
            .client
            .call_with_timeout(
                Some(&self.shared.session),
                "Runtime.evaluate",
                json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
                timeout,
            )
            .await?;
        if let Some(e) = eval_error(&result) {
            return Err(e);
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    async fn apply_viewport(&self, viewport: Option<(u32, u32)>) -> FcResult<()> {
        let (default_w, default_h) = if self.spec.mobile {
            MOBILE_VIEWPORT
        } else {
            DESKTOP_VIEWPORT
        };
        let (width, height) = viewport
            .or(self.spec.viewport)
            .unwrap_or((default_w, default_h));
        self.shared
            .call(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width.clamp(1, 7680),
                    "height": height.clamp(1, 7680),
                    "deviceScaleFactor": if self.spec.mobile { 2 } else { 1 },
                    "mobile": self.spec.mobile,
                }),
            )
            .await
            .map(|_| ())
    }

    async fn mouse(&self, kind: &str, x: f64, y: f64) -> FcResult<()> {
        self.shared
            .call(
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 }),
            )
            .await
            .map(|_| ())
    }
}

/// `(code, windowsVirtualKeyCode, text)` for the named keys `press` accepts.
fn named_key(key: &str) -> Option<(&'static str, u32, &'static str)> {
    Some(match key {
        "Enter" => ("Enter", 13, "\r"),
        "Tab" => ("Tab", 9, ""),
        "Escape" => ("Escape", 27, ""),
        "Backspace" => ("Backspace", 8, ""),
        "Delete" => ("Delete", 46, ""),
        "ArrowUp" => ("ArrowUp", 38, ""),
        "ArrowDown" => ("ArrowDown", 40, ""),
        "ArrowLeft" => ("ArrowLeft", 37, ""),
        "ArrowRight" => ("ArrowRight", 39, ""),
        "Home" => ("Home", 36, ""),
        "End" => ("End", 35, ""),
        "PageUp" => ("PageUp", 33, ""),
        "PageDown" => ("PageDown", 34, ""),
        "Space" | " " => ("Space", 32, " "),
        _ => return None,
    })
}

/// Paper size in inches for `generatePDF.format`.
fn paper_size(format: Option<&str>) -> Option<(f64, f64)> {
    Some(match format.map(str::to_ascii_lowercase).as_deref() {
        None | Some("letter") => (8.5, 11.0),
        Some("legal") => (8.5, 14.0),
        Some("tabloid") => (11.0, 17.0),
        Some("ledger") => (17.0, 11.0),
        Some("a0") => (33.1, 46.8),
        Some("a1") => (23.4, 33.1),
        Some("a2") => (16.54, 23.4),
        Some("a3") => (11.7, 16.54),
        Some("a4") => (8.27, 11.7),
        Some("a5") => (5.83, 8.27),
        Some("a6") => (4.13, 5.83),
        Some(_) => return None,
    })
}

const STYLE_DUMP_JS: &str = r#"(() => {
  const tally = new Map();
  const bump = (kind, key, extra) => {
    const k = kind + '|' + key;
    const e = tally.get(k) || { kind, key, count: 0, ...extra };
    e.count += 1; tally.set(k, e);
  };
  const els = Array.from(document.querySelectorAll('body, body *')).slice(0, 4000);
  for (const el of els) {
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden') continue;
    bump('color', 'color|' + cs.color, { value: cs.color, property: 'color' });
    bump('color', 'background-color|' + cs.backgroundColor, { value: cs.backgroundColor, property: 'background-color' });
    if (parseFloat(cs.borderTopWidth) > 0) bump('color', 'border-color|' + cs.borderTopColor, { value: cs.borderTopColor, property: 'border-color' });
    if (el.childNodes.length && Array.from(el.childNodes).some(n => n.nodeType === 3 && n.textContent.trim())) {
      bump('font', cs.fontFamily, { family: cs.fontFamily });
      bump('size', cs.fontSize, { px: parseFloat(cs.fontSize) });
    }
    for (const p of ['marginTop', 'marginBottom', 'paddingTop', 'paddingBottom', 'paddingLeft', 'paddingRight', 'gap']) {
      const px = parseFloat(cs[p]);
      if (px > 0 && px < 200) bump('spacing', String(px), { px });
    }
  }
  const of = kind => Array.from(tally.values()).filter(e => e.kind === kind).sort((a, b) => b.count - a.count).slice(0, 40)
    .map(({ kind, key, ...rest }) => rest);
  const buttons = Array.from(document.querySelectorAll('button, a[class*="btn"], a[class*="button"], input[type="submit"], [role="button"]')).slice(0, 20).map(el => {
    const cs = getComputedStyle(el);
    return { background: cs.backgroundColor, color: cs.color, borderRadius: cs.borderTopLeftRadius, fontFamily: cs.fontFamily };
  });
  const logoEl = document.querySelector('header img[src], nav img[src], img[class*="logo" i][src], img[alt*="logo" i][src], img[id*="logo" i][src]');
  const icon = document.querySelector('link[rel~="icon"][href]');
  const scheme = getComputedStyle(document.documentElement).colorScheme;
  return {
    colors: of('color'), fonts: of('font'), fontSizes: of('size'), spacing: of('spacing'), buttons,
    logo: logoEl ? { src: logoEl.src, alt: logoEl.alt || '' } : null,
    favicon: icon ? icon.href : null,
    colorScheme: scheme === 'dark' || scheme === 'light' ? scheme : null,
  };
})()"#;

#[async_trait::async_trait]
impl Page for ChromiumPage {
    async fn navigate(&self, url: &Url, timeout: Duration) -> FcResult<Navigation> {
        // First layer: refuse before the browser is asked. The gateway enforces regardless.
        self.shared.policy.check_url(url)?;
        {
            let mut state = self.shared.state();
            state.loaded = false;
            state.navigation = None;
            state.refusal = None;
            state.origin = Some(url.clone());
        }
        let deadline = Instant::now() + timeout;
        let timed_out = || {
            FcError::new(
                ErrorCode::RequestTimeout,
                format!(
                    "the page did not finish loading within {} ms",
                    timeout.as_millis()
                ),
            )
        };
        let result = self
            .shared
            .client
            .call_with_timeout(
                Some(&self.shared.session),
                "Page.navigate",
                json!({ "url": url.as_str() }),
                timeout,
            )
            .await
            .map_err(|e| {
                if e.code == ErrorCode::GatewayTimeout {
                    timed_out()
                } else {
                    e
                }
            })?;
        if let Some(text) = result.get("errorText").and_then(Value::as_str)
            && !text.is_empty()
        {
            return Err(navigation_error(text));
        }
        loop {
            let notified = self.shared.changed.notified();
            if self.shared.state().loaded {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(timed_out());
            }
        }
        let state = self.shared.state();
        match state.refusal.as_deref() {
            Some("policy") => {
                return Err(FcError::new(
                    ErrorCode::UrlBlocked,
                    "the destination is blocked by the egress policy",
                ));
            }
            Some(_) => {
                return Err(FcError::new(
                    ErrorCode::BadGateway,
                    "the destination could not be reached",
                ));
            }
            None => {}
        }
        Ok(state.navigation.clone().unwrap_or(Navigation {
            status: 200,
            url: url.to_string(),
            content_type: None,
        }))
    }

    async fn settle(&self, max: Duration) {
        let deadline = Instant::now() + max;
        loop {
            let quiet = {
                let state = self.shared.state();
                state.in_flight.is_empty()
                    && state
                        .last_activity
                        .is_none_or(|t| t.elapsed() >= QUIET_WINDOW)
            };
            if quiet || Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn wait_for_selector(&self, selector: &str, timeout: Duration) -> FcResult<()> {
        let expression = format!("!!document.querySelector({})", js_string(selector));
        let deadline = Instant::now() + timeout;
        loop {
            if self.eval(&expression, crate::cdp::CALL_TIMEOUT).await? == Value::Bool(true) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(FcError::new(
                    ErrorCode::RequestTimeout,
                    format!(
                        "selector `{selector}` did not appear within {} ms",
                        timeout.as_millis()
                    ),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn click(&self, selector: &str, all: bool) -> FcResult<()> {
        let sel = js_string(selector);
        let count = self
            .eval(
                &format!("document.querySelectorAll({sel}).length"),
                crate::cdp::CALL_TIMEOUT,
            )
            .await?
            .as_u64()
            .unwrap_or(0);
        if count == 0 {
            return Err(FcError::bad_request(format!(
                "click: no element matches selector `{selector}`"
            )));
        }
        let targets = if all { count.min(200) } else { 1 };
        for index in 0..targets {
            let point = self
                .eval(
                    &format!(
                        "(() => {{ const el = document.querySelectorAll({sel})[{index}]; if (!el) return null; \
                         el.scrollIntoView({{block: 'center', inline: 'center'}}); \
                         const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()"
                    ),
                    crate::cdp::CALL_TIMEOUT,
                )
                .await?;
            let (Some(x), Some(y)) = (
                point.get(0).and_then(Value::as_f64),
                point.get(1).and_then(Value::as_f64),
            ) else {
                continue;
            };
            self.mouse("mouseMoved", x, y).await?;
            self.mouse("mousePressed", x, y).await?;
            self.mouse("mouseReleased", x, y).await?;
        }
        Ok(())
    }

    async fn write(&self, text: &str) -> FcResult<()> {
        self.shared
            .call("Input.insertText", json!({ "text": text }))
            .await
            .map(|_| ())
    }

    async fn press(&self, key: &str) -> FcResult<()> {
        let (key_name, code, vk, text) = if let Some((code, vk, text)) = named_key(key) {
            (
                if key == " " { "Space" } else { key }.to_string(),
                code.to_string(),
                vk,
                text.to_string(),
            )
        } else if key.chars().count() == 1 {
            (key.to_string(), String::new(), 0, key.to_string())
        } else {
            return Err(FcError::bad_request(format!(
                "press: unsupported key `{key}`"
            )));
        };
        let key_value = if key_name == "Space" {
            " ".to_string()
        } else {
            key_name
        };
        let mut down = json!({
            "type": if text.is_empty() { "rawKeyDown" } else { "keyDown" },
            "key": key_value, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk,
        });
        if !text.is_empty() {
            down["text"] = Value::String(text);
        }
        let mut up = down.clone();
        up["type"] = Value::String("keyUp".into());
        if let Some(map) = up.as_object_mut() {
            map.remove("text");
        }
        self.shared.call("Input.dispatchKeyEvent", down).await?;
        self.shared
            .call("Input.dispatchKeyEvent", up)
            .await
            .map(|_| ())
    }

    async fn scroll(&self, down: bool, selector: Option<&str>) -> FcResult<()> {
        let sign = if down { "" } else { "-" };
        let expression = match selector {
            Some(selector) => format!(
                "(() => {{ const el = document.querySelector({}); if (!el) return false; \
                 el.scrollBy(0, {sign}(el.clientHeight || window.innerHeight)); return true; }})()",
                js_string(selector)
            ),
            None => format!(
                "(() => {{ window.scrollBy(0, {sign}window.innerHeight); return true; }})()"
            ),
        };
        if self.eval(&expression, crate::cdp::CALL_TIMEOUT).await? == Value::Bool(false) {
            return Err(FcError::bad_request(format!(
                "scroll: no element matches selector `{}`",
                selector.unwrap_or("")
            )));
        }
        Ok(())
    }

    async fn evaluate(&self, script: &str) -> FcResult<Value> {
        self.eval(script, Duration::from_secs(60)).await
    }

    async fn html(&self) -> FcResult<String> {
        let value = self
            .eval(
                "(() => { const d = document.doctype; const dt = d ? '<!DOCTYPE ' + d.name + '>' : ''; \
                 return dt + (document.documentElement ? document.documentElement.outerHTML : ''); })()",
                crate::cdp::CALL_TIMEOUT,
            )
            .await?;
        Ok(value.as_str().unwrap_or("").to_string())
    }

    async fn url(&self) -> FcResult<String> {
        Ok(self
            .eval("location.href", crate::cdp::CALL_TIMEOUT)
            .await?
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    async fn screenshot(&self, spec: &ScreenshotSpec, max_pixels: u64) -> FcResult<Vec<u8>> {
        if spec.viewport.is_some() {
            self.apply_viewport(spec.viewport).await?;
        }
        let mut params = match spec.quality {
            Some(quality) => json!({ "format": "jpeg", "quality": quality.min(100) }),
            None => json!({ "format": "png" }),
        };
        if spec.full_page {
            let metrics = self.shared.call("Page.getLayoutMetrics", json!({})).await?;
            let width = metrics
                .pointer("/cssContentSize/width")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(1.0);
            let height = metrics
                .pointer("/cssContentSize/height")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(1.0);
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel budgets are far below 2^52"
            )]
            let max_height = (max_pixels as f64 / width).floor().max(1.0);
            params["captureBeyondViewport"] = Value::Bool(true);
            params["clip"] = json!({ "x": 0, "y": 0, "width": width, "height": height.min(max_height), "scale": 1 });
        }
        let result = self
            .shared
            .client
            .call_with_timeout(
                Some(&self.shared.session),
                "Page.captureScreenshot",
                params,
                Duration::from_secs(60),
            )
            .await?;
        if spec.viewport.is_some() {
            self.apply_viewport(None).await?;
        }
        decode(&result, "data")
    }

    async fn pdf(
        &self,
        format: Option<&str>,
        landscape: bool,
        scale: Option<f64>,
    ) -> FcResult<Vec<u8>> {
        let (width, height) = paper_size(format).ok_or_else(|| {
            FcError::bad_request(format!(
                "generatePDF: unknown format `{}`",
                format.unwrap_or("")
            ))
        })?;
        let result = self
            .shared
            .client
            .call_with_timeout(
                Some(&self.shared.session),
                "Page.printToPDF",
                json!({
                    "landscape": landscape, "printBackground": true,
                    "scale": scale.unwrap_or(1.0).clamp(0.1, 2.0),
                    "paperWidth": width, "paperHeight": height,
                }),
                Duration::from_secs(120),
            )
            .await?;
        decode(&result, "data")
    }

    async fn style_dump(&self) -> FcResult<Value> {
        self.eval(STYLE_DUMP_JS, crate::cdp::CALL_TIMEOUT).await
    }

    fn blocked_requests(&self) -> u64 {
        self.shared.blocked.load(Ordering::Relaxed)
    }

    async fn close(&self) {
        let Some(lease) = self.lease.lock().await.take() else {
            return;
        };
        self.pump.abort();
        let _ = self
            .browser
            .call(
                None,
                "Target.closeTarget",
                json!({ "targetId": lease.target }),
            )
            .await;
        if let Some(context) = &lease.context {
            let _ = self
                .browser
                .call(
                    None,
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": context }),
                )
                .await;
        }
        if let Some(profile) = lease.profile {
            // A graceful close lets Chromium flush cookies and storage to the profile.
            let _ = self
                .browser
                .call_with_timeout(None, "Browser.close", json!({}), Duration::from_secs(10))
                .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.backend.isolation.stop_browser(profile.slot).await;
            self.backend.release_slot(profile.slot);
            drop(profile.scratch);
        }
    }
}

impl Drop for ChromiumPage {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

fn decode(result: &Value, field: &str) -> FcResult<Vec<u8>> {
    let data = result
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| FcError::new(ErrorCode::BadGateway, "the browser returned no data"))?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| {
            FcError::new(
                ErrorCode::BadGateway,
                format!("the browser returned invalid base64: {e}"),
            )
        })
}

#[derive(Debug)]
struct Inner {
    isolation: ContainerIsolation,
    policy: Arc<EgressPolicy>,
    adblock: Option<Arc<AdBlocker>>,
    shared_browser: tokio::sync::Mutex<Option<CdpClient>>,
    pages: Arc<Semaphore>,
    profile_slots: Arc<Semaphore>,
    free_slots: Mutex<Vec<usize>>,
    profile_locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

/// The containerised-Chromium backend.
#[derive(Debug, Clone)]
pub struct ChromiumBackend {
    inner: Arc<Inner>,
}

impl ChromiumBackend {
    /// Build a backend over `isolation`. `max_pages` bounds concurrently open pages;
    /// `profile_slots` bounds concurrently open profile browsers (isolation slots `1..`).
    #[must_use]
    pub fn new(
        isolation: ContainerIsolation,
        policy: Arc<EgressPolicy>,
        adblock: Option<Arc<AdBlocker>>,
        max_pages: usize,
        profile_slots: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                isolation,
                policy,
                adblock,
                shared_browser: tokio::sync::Mutex::new(None),
                pages: Arc::new(Semaphore::new(max_pages.max(1))),
                profile_slots: Arc::new(Semaphore::new(profile_slots)),
                free_slots: Mutex::new((1..=profile_slots).rev().collect()),
                profile_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn shared_browser(&self) -> FcResult<CdpClient> {
        let mut guard = self.inner.shared_browser.lock().await;
        if let Some(client) = guard.as_ref()
            && client.is_open()
            && client
                .call(None, "Browser.getVersion", json!({}))
                .await
                .is_ok()
        {
            return Ok(client.clone());
        }
        let addr = self.inner.isolation.start_browser(0, None).await?;
        let client = CdpClient::connect(&debugger_url(addr).await?).await?;
        *guard = Some(client.clone());
        Ok(client)
    }

    async fn profile_browser(
        &self,
        spec: &crate::page::ProfileSpec,
    ) -> FcResult<(CdpClient, ProfileLease)> {
        let slot_permit = self
            .inner
            .profile_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FcError::internal("browser pool closed"))?;
        let slot = self
            .inner
            .free_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .ok_or_else(|| FcError::internal("no free profile slot despite a permit"))?;
        let result = self.open_profile(spec, slot).await;
        match result {
            Ok((client, lock, scratch)) => Ok((
                client,
                ProfileLease {
                    slot,
                    _slot_permit: slot_permit,
                    _lock: lock,
                    scratch,
                },
            )),
            Err(e) => {
                self.inner.isolation.stop_browser(slot).await;
                self.inner.release_slot(slot);
                Err(e)
            }
        }
    }

    async fn open_profile(
        &self,
        spec: &crate::page::ProfileSpec,
        slot: usize,
    ) -> FcResult<(
        CdpClient,
        Option<OwnedMutexGuard<()>>,
        Option<tempfile::TempDir>,
    )> {
        let io =
            |e: std::io::Error| FcError::internal(format!("preparing the browser profile: {e}"));
        tokio::fs::create_dir_all(&spec.dir).await.map_err(io)?;
        let lock = self
            .inner
            .profile_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(spec.dir.clone())
            .or_default()
            .clone();
        let guard = lock.lock_owned().await;
        // Without saveChanges the session runs on a throwaway copy, so nothing is persisted and
        // the profile itself is only locked for the duration of the copy.
        let (mount, guard, scratch) = if spec.save_changes {
            (spec.dir.clone(), Some(guard), None)
        } else {
            let source = spec.dir.clone();
            let scratch =
                tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempDir> {
                    let scratch = tempfile::tempdir()?;
                    copy_dir(&source, scratch.path())?;
                    Ok(scratch)
                })
                .await
                .map_err(|e| FcError::internal(format!("copying the browser profile: {e}")))?
                .map_err(io)?;
            drop(guard);
            (scratch.path().to_path_buf(), None, Some(scratch))
        };
        let addr = self
            .inner
            .isolation
            .start_browser(slot, Some(&mount))
            .await?;
        let client = CdpClient::connect(&debugger_url(addr).await?).await?;
        Ok((client, guard, scratch))
    }
}

impl Inner {
    fn release_slot(&self, slot: usize) {
        self.free_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(slot);
    }
}

/// Copy a profile directory, skipping Chromium's process-singleton lock files.
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("Singleton") {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        if kind.is_dir() {
            std::fs::create_dir_all(&target)?;
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl BrowserBackend for ChromiumBackend {
    async fn open(&self, spec: &PageSpec) -> FcResult<Box<dyn Page>> {
        let permit = self
            .inner
            .pages
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FcError::internal("browser pool closed"))?;
        let (browser, profile) = match &spec.profile {
            Some(profile) => {
                let (client, lease) = self.profile_browser(profile).await?;
                (client, Some(lease))
            }
            None => (self.shared_browser().await?, None),
        };
        let opened: FcResult<(Option<String>, String, String)> = async {
            let context = if profile.is_some() {
                None
            } else {
                let created = browser
                    .call(
                        None,
                        "Target.createBrowserContext",
                        json!({ "disposeOnDetach": true }),
                    )
                    .await?;
                created
                    .get("browserContextId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            let mut params = json!({ "url": "about:blank" });
            if let Some(context) = &context {
                params["browserContextId"] = Value::String(context.clone());
            }
            let target = browser.call(None, "Target.createTarget", params).await?;
            let target = target
                .get("targetId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    FcError::new(ErrorCode::BadGateway, "the browser created no target")
                })?
                .to_string();
            let attached = browser
                .call(
                    None,
                    "Target.attachToTarget",
                    json!({ "targetId": target, "flatten": true }),
                )
                .await?;
            let session = attached
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    FcError::new(ErrorCode::BadGateway, "the browser attached no session")
                })?
                .to_string();
            Ok((context, target, session))
        }
        .await;
        let (context, target, session) = match opened {
            Ok(v) => v,
            Err(e) => {
                if let Some(profile) = profile {
                    self.inner.isolation.stop_browser(profile.slot).await;
                    self.inner.release_slot(profile.slot);
                }
                return Err(e);
            }
        };

        let shared = Arc::new(Shared {
            client: browser.clone(),
            session,
            state: Mutex::new(PageState::default()),
            changed: Notify::new(),
            blocked: AtomicU64::new(0),
            policy: self.inner.policy.clone(),
            adblock: if spec.block_ads {
                self.inner.adblock.clone()
            } else {
                None
            },
            headers: spec
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        });
        let mut events = browser.subscribe();
        let pump_shared = shared.clone();
        let pump = tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        if event.session_id.as_deref() == Some(pump_shared.session.as_str()) {
                            pump_shared.on_event(&event);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "browser event stream lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let page = ChromiumPage {
            shared,
            browser,
            backend: self.inner.clone(),
            lease: tokio::sync::Mutex::new(Some(Lease {
                _permit: permit,
                context,
                target,
                profile,
            })),
            pump,
            spec: spec.clone(),
        };
        if let Err(e) = page.prepare().await {
            page.close().await;
            return Err(e);
        }
        Ok(Box::new(page))
    }

    async fn availability(&self) -> Result<(), String> {
        self.shared_browser()
            .await
            .map(|_| ())
            .map_err(|e| e.message)
    }

    async fn shutdown(&self) {
        *self.inner.shared_browser.lock().await = None;
        self.inner.isolation.shutdown().await;
    }
}

impl ChromiumPage {
    /// Enable domains and apply emulation before the first navigation.
    async fn prepare(&self) -> FcResult<()> {
        let s = &self.shared;
        s.call("Page.enable", json!({})).await?;
        s.call("Network.enable", json!({})).await?;
        s.call("Runtime.enable", json!({})).await?;
        s.call(
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*" }] }),
        )
        .await?;
        let tree = s.call("Page.getFrameTree", json!({})).await?;
        s.state().main_frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.apply_viewport(None).await?;
        if self.spec.mobile {
            s.call(
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await?;
        }
        if let Some(user_agent) = &self.spec.user_agent {
            let mut params = json!({ "userAgent": user_agent });
            if let Some(language) = &self.spec.accept_language {
                // Chromium wants the bare language list and adds the q-values itself.
                let tags: Vec<&str> = language
                    .split(',')
                    .filter_map(|item| item.split(';').next())
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty())
                    .collect();
                params["acceptLanguage"] = Value::String(tags.join(","));
            }
            s.call("Network.setUserAgentOverride", params).await?;
        }
        if self.spec.skip_tls_verification {
            s.call(
                "Security.setIgnoreCertificateErrors",
                json!({ "ignore": true }),
            )
            .await?;
        }
        if let Some(location) = &self.spec.location {
            if let Some(place) = geo::lookup(&location.country) {
                s.call(
                    "Emulation.setTimezoneOverride",
                    json!({ "timezoneId": place.timezone }),
                )
                .await?;
                s.call(
                    "Emulation.setGeolocationOverride",
                    json!({ "latitude": place.latitude, "longitude": place.longitude, "accuracy": 50_000 }),
                )
                .await?;
            }
            let locale = location
                .languages
                .first()
                .cloned()
                .or_else(|| geo::lookup(&location.country).map(|p| p.locale.to_string()));
            if let Some(locale) = locale {
                // Unknown locale tags are a caller error the browser reports; ignore them
                // rather than failing the scrape.
                let _ = s
                    .call("Emulation.setLocaleOverride", json!({ "locale": locale }))
                    .await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_paper_sizes_cover_every_contract_format() {
        // The pinned `generatePDF`/`pdf` action enum.
        for format in [
            "A0", "A1", "A2", "A3", "A4", "A5", "A6", "Letter", "Legal", "Tabloid", "Ledger",
        ] {
            let (w, h) = paper_size(Some(format)).unwrap_or_else(|| panic!("no size for {format}"));
            assert!(w > 0.0 && h > 0.0);
        }
        assert_eq!(paper_size(None), Some((8.5, 11.0)), "Letter is the default");
        assert_eq!(paper_size(Some("B5")), None);
        // Each A size halves the previous one's long edge.
        let a3 = paper_size(Some("A3")).unwrap();
        let a4 = paper_size(Some("A4")).unwrap();
        assert!((a3.0 - a4.1).abs() < 0.01);
    }

    #[test]
    fn named_keys_and_adblock_types_map() {
        assert_eq!(named_key("Enter"), Some(("Enter", 13, "\r")));
        assert_eq!(named_key("F13"), None);
        assert_eq!(adblock_type("xhr"), "xmlhttprequest");
        assert_eq!(adblock_type("script"), "script");
        assert_eq!(adblock_type("manifest"), "other");
    }

    #[test]
    fn navigation_errors_map_to_documented_codes() {
        assert_eq!(
            navigation_error("net::ERR_ADDRESS_UNREACHABLE").code,
            ErrorCode::UrlBlocked
        );
        assert_eq!(
            navigation_error("net::ERR_CONNECTION_TIMED_OUT").code,
            ErrorCode::RequestTimeout
        );
        assert_eq!(
            navigation_error("net::ERR_TUNNEL_CONNECTION_FAILED").code,
            ErrorCode::BadGateway
        );
    }
}
