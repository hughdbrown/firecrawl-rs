//! The browser scrape flow: open → navigate → wait → actions → collect.

use std::sync::Arc;
use std::time::Duration;

use fc_core::scrape::{Action, ScreenshotSpec};
use fc_core::{EffectMarker, ErrorCode, FcError, FcResult};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::page::{BrowserBackend, Navigation, Page, PageSpec};

/// How long the page may keep loading subresources after the load event before we read it.
const SETTLE_AFTER_LOAD: Duration = Duration::from_secs(3);
/// Settle time after an action that may trigger loading.
const SETTLE_AFTER_ACTION: Duration = Duration::from_millis(1500);

/// One browser render.
#[derive(Debug, Clone)]
pub struct RenderRequest {
    pub url: Url,
    pub spec: PageSpec,
    /// Extra fixed wait after load (`waitFor`).
    pub wait_for: Duration,
    /// Overall deadline for the whole render (`timeout`).
    pub timeout: Duration,
    pub actions: Vec<Action>,
    /// Told before the first action is dispatched (replay safety).
    pub before_actions: Option<Arc<dyn EffectMarker>>,
    /// The `screenshot` format, taken after the actions.
    pub screenshot: Option<ScreenshotSpec>,
    /// Collect the computed-style dump for `branding`.
    pub style_dump: bool,
    pub max_screenshot_pixels: u64,
}

/// Outputs of the actions, in action order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionOutputs {
    pub screenshots: Vec<Vec<u8>>,
    /// `(url, html)` per `scrape` action.
    pub scrapes: Vec<(String, String)>,
    /// The returned value of each `executeJavascript` action.
    pub javascript_returns: Vec<Value>,
    pub pdfs: Vec<Vec<u8>>,
}

/// What a render produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub navigation: Navigation,
    /// The page's URL after the actions ran.
    pub final_url: String,
    pub html: String,
    pub screenshot: Option<Vec<u8>>,
    pub actions: ActionOutputs,
    pub style_dump: Option<Value>,
    /// Requests refused by the page-level policy and ad-block layer.
    pub blocked_requests: u64,
}

fn timed_out(timeout: Duration) -> FcError {
    FcError::new(
        ErrorCode::RequestTimeout,
        format!(
            "the scrape did not finish within {} ms",
            timeout.as_millis()
        ),
    )
}

/// Render `req` in a fresh page from `backend`. The page is always closed.
///
/// # Errors
/// `BROWSER_EGRESS_UNAVAILABLE` when no isolated browser exists, `SCRAPE_TIMEOUT` when the
/// deadline passes, `URL_BLOCKED` for refused destinations, and action errors naming the action.
pub async fn render(
    backend: &dyn BrowserBackend,
    req: &RenderRequest,
    cancel: &CancellationToken,
) -> FcResult<Rendered> {
    let (rendered, page) = render_open(backend, req, cancel).await?;
    page.close().await;
    Ok(rendered)
}

/// As [`render`], but a successful render leaves its page open. The caller must close it.
///
/// # Errors
/// As [`render`]; the page is closed on failure.
pub async fn render_open(
    backend: &dyn BrowserBackend,
    req: &RenderRequest,
    cancel: &CancellationToken,
) -> FcResult<(Rendered, Box<dyn Page>)> {
    let deadline = Instant::now() + req.timeout;
    let page = tokio::select! {
        () = cancel.cancelled() => return Err(FcError::new(ErrorCode::Conflict, "request cancelled")),
        opened = tokio::time::timeout_at(deadline, backend.open(&req.spec)) => {
            opened.map_err(|_| timed_out(req.timeout))??
        }
    };
    let result = tokio::select! {
        () = cancel.cancelled() => Err(FcError::new(ErrorCode::Conflict, "request cancelled")),
        result = tokio::time::timeout_at(deadline, run(page.as_ref(), req, deadline)) => {
            result.unwrap_or_else(|_| Err(timed_out(req.timeout)))
        }
    };
    match result {
        Ok(rendered) => Ok((rendered, page)),
        Err(e) => {
            page.close().await;
            Err(e)
        }
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

async fn run(page: &dyn Page, req: &RenderRequest, deadline: Instant) -> FcResult<Rendered> {
    let navigation = page.navigate(&req.url, remaining(deadline)).await?;
    page.settle(SETTLE_AFTER_LOAD.min(remaining(deadline)))
        .await;
    if !req.wait_for.is_zero() {
        tokio::time::sleep(req.wait_for).await;
    }
    if !req.actions.is_empty()
        && let Some(marker) = &req.before_actions
    {
        marker.mark().await?;
    }
    let mut outputs = ActionOutputs::default();
    for (index, action) in req.actions.iter().enumerate() {
        let step = async {
            match action {
                Action::Wait { duration, selector } => {
                    if let Some(selector) = selector {
                        page.wait_for_selector(selector, remaining(deadline))
                            .await?;
                    }
                    if let Some(duration) = duration {
                        tokio::time::sleep(*duration).await;
                    }
                }
                Action::Click { selector, all } => {
                    page.click(selector, *all).await?;
                    page.settle(SETTLE_AFTER_ACTION.min(remaining(deadline)))
                        .await;
                }
                Action::Write { text } => page.write(text).await?,
                Action::Press { key } => {
                    page.press(key).await?;
                    page.settle(SETTLE_AFTER_ACTION.min(remaining(deadline)))
                        .await;
                }
                Action::Scroll { down, selector } => {
                    page.scroll(*down, selector.as_deref()).await?;
                    page.settle(SETTLE_AFTER_ACTION.min(remaining(deadline)))
                        .await;
                }
                Action::Screenshot(spec) => {
                    outputs
                        .screenshots
                        .push(page.screenshot(spec, req.max_screenshot_pixels).await?);
                }
                Action::Scrape => {
                    outputs
                        .scrapes
                        .push((page.url().await?, page.html().await?));
                }
                Action::ExecuteJavascript { script } => {
                    let value = page.evaluate(script).await?;
                    outputs.javascript_returns.push(value);
                    page.settle(SETTLE_AFTER_ACTION.min(remaining(deadline)))
                        .await;
                }
                Action::GeneratePdf {
                    format,
                    landscape,
                    scale,
                } => {
                    outputs
                        .pdfs
                        .push(page.pdf(format.as_deref(), *landscape, *scale).await?);
                }
            }
            Ok::<(), FcError>(())
        };
        step.await.map_err(|mut e| {
            e.message = format!("actions[{index}]: {}", e.message);
            e
        })?;
    }
    let screenshot = match &req.screenshot {
        Some(spec) => Some(page.screenshot(spec, req.max_screenshot_pixels).await?),
        None => None,
    };
    let style_dump = if req.style_dump {
        Some(page.style_dump().await?)
    } else {
        None
    };
    Ok(Rendered {
        navigation,
        final_url: page.url().await?,
        html: page.html().await?,
        screenshot,
        actions: outputs,
        style_dump,
        blocked_requests: page.blocked_requests(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{FakeBackend, FakePage, UnavailableBackend};
    use serde_json::json;

    fn request(actions: Vec<Action>) -> RenderRequest {
        RenderRequest {
            url: Url::parse("https://example.test/").unwrap(),
            spec: PageSpec::default(),
            wait_for: Duration::ZERO,
            timeout: Duration::from_secs(30),
            actions,
            before_actions: None,
            screenshot: None,
            style_dump: false,
            max_screenshot_pixels: 1_000_000,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn actions_run_in_order_and_outputs_are_collected() {
        let mut page = FakePage::with_html("<html><body>hi</body></html>");
        page.eval_result = json!({ "n": 1 });
        let log = page.log.clone();
        let backend = FakeBackend::new(vec![page]);
        let mut req = request(vec![
            Action::Wait {
                duration: Some(Duration::from_millis(250)),
                selector: Some("#app".into()),
            },
            Action::Click {
                selector: "#go".into(),
                all: true,
            },
            Action::Write {
                text: "hello".into(),
            },
            Action::Press {
                key: "Enter".into(),
            },
            Action::Scroll {
                down: true,
                selector: None,
            },
            Action::Screenshot(ScreenshotSpec {
                full_page: true,
                ..ScreenshotSpec::default()
            }),
            Action::Scrape,
            Action::ExecuteJavascript {
                script: "1+1".into(),
            },
            Action::GeneratePdf {
                format: Some("A4".into()),
                landscape: true,
                scale: None,
            },
        ]);
        req.screenshot = Some(ScreenshotSpec::default());
        req.style_dump = true;
        let out = render(&backend, &req, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(out.navigation.status, 200);
        assert_eq!(out.html, "<html><body>hi</body></html>");
        assert_eq!(out.actions.screenshots.len(), 1);
        assert_eq!(out.actions.scrapes.len(), 1);
        assert_eq!(out.actions.javascript_returns, vec![json!({ "n": 1 })]);
        assert_eq!(out.actions.pdfs, vec![b"%PDF-fake".to_vec()]);
        assert!(out.screenshot.is_some());
        assert!(out.style_dump.is_some());

        let log = log.lock().unwrap().clone();
        let ops: Vec<&str> = log
            .iter()
            .map(String::as_str)
            .filter(|l| !l.starts_with("settle"))
            .collect();
        assert_eq!(
            ops,
            vec![
                "navigate:https://example.test/",
                "wait:#app",
                "click:#go:all",
                "write:hello",
                "press:Enter",
                "scroll:down:",
                "screenshot:full=true",
                "eval:1+1",
                "pdf:A4:true",
                "screenshot:full=false",
                "style_dump",
                "close",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_action_names_its_index_and_the_page_is_still_closed() {
        let mut page = FakePage::with_html("<html></html>");
        page.missing_selectors = vec!["#never".into()];
        let log = page.log.clone();
        let backend = FakeBackend::new(vec![page]);
        let req = request(vec![
            Action::Click {
                selector: "#a".into(),
                all: false,
            },
            Action::Wait {
                duration: None,
                selector: Some("#never".into()),
            },
        ]);
        let err = render(&backend, &req, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestTimeout);
        assert!(err.message.starts_with("actions[1]:"), "{}", err.message);
        assert_eq!(
            log.lock().unwrap().last().map(String::as_str),
            Some("close")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_overall_deadline_bounds_waits_and_maps_to_scrape_timeout() {
        let backend = FakeBackend::new(vec![FakePage::with_html("<html></html>")]);
        let mut req = request(vec![Action::Wait {
            duration: Some(Duration::from_secs(120)),
            selector: None,
        }]);
        req.timeout = Duration::from_secs(5);
        let err = render(&backend, &req, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code.as_str(), "SCRAPE_TIMEOUT");
    }

    #[tokio::test]
    async fn without_isolation_every_render_fails_with_the_documented_error() {
        let backend = UnavailableBackend::new("no container runtime is running");
        let err = render(&backend, &request(Vec::new()), &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code.as_str(), "BROWSER_EGRESS_UNAVAILABLE");
        assert_eq!(err.code.http_status(), 503);
        assert!(backend.availability().await.is_err());
    }

    #[tokio::test]
    async fn cancellation_stops_a_render() {
        let backend = FakeBackend::new(vec![FakePage::with_html("<html></html>")]);
        let req = request(vec![Action::Wait {
            duration: Some(Duration::from_secs(3600)),
            selector: None,
        }]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = render(&backend, &req, &cancel).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
    }
}
