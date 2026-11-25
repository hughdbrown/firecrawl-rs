//! Live view: a screencast of the session's page and, for control links, input forwarding.
//!
//! Viewers never speak CDP. They receive frames and may send a few input events, which are
//! parsed, bounded and rebuilt here.

use fc_browser::CdpAccess;
use fc_browser::cdp::CdpClient;
use fc_core::{ErrorCode, FcError, FcResult};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cdp_proxy::own_pages;

/// The live-view page. Its script is the only one its CSP allows.
pub const PAGE: &str = include_str!("live.html");

const MAX_TEXT: usize = 64;

fn number(value: &Value, name: &str, low: f64, high: f64) -> Option<f64> {
    value
        .get(name)?
        .as_f64()
        .filter(|n| n.is_finite())
        .map(|n| n.clamp(low, high))
}

fn word<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| s.len() <= MAX_TEXT)
}

/// Rebuild a viewer's input event as one DevTools input call. Anything else is dropped.
#[must_use]
pub fn input_call(raw: &str) -> Option<(&'static str, Value)> {
    let event: Value = serde_json::from_str(raw).ok()?;
    let modifiers = number(&event, "modifiers", 0.0, 15.0)
        .unwrap_or(0.0)
        .trunc();
    match word(&event, "type")? {
        "mouse" => {
            let kind = match word(&event, "event")? {
                "down" => "mousePressed",
                "up" => "mouseReleased",
                "move" => "mouseMoved",
                "wheel" => "mouseWheel",
                _ => return None,
            };
            let button = match word(&event, "button").unwrap_or("none") {
                b @ ("none" | "left" | "middle" | "right") => b,
                _ => return None,
            };
            let mut params = json!({
                "type": kind,
                "x": number(&event, "x", 0.0, 10_000.0)?,
                "y": number(&event, "y", 0.0, 10_000.0)?,
                "button": button,
                "clickCount": number(&event, "clickCount", 0.0, 3.0).unwrap_or(0.0).trunc(),
                "modifiers": modifiers,
            });
            if kind == "mouseWheel" {
                params["deltaX"] = json!(number(&event, "deltaX", -5000.0, 5000.0).unwrap_or(0.0));
                params["deltaY"] = json!(number(&event, "deltaY", -5000.0, 5000.0).unwrap_or(0.0));
            }
            Some(("Input.dispatchMouseEvent", params))
        }
        "key" => {
            let text = word(&event, "text").unwrap_or_default();
            let kind = match word(&event, "event")? {
                "down" if text.is_empty() => "rawKeyDown",
                "down" => "keyDown",
                "up" => "keyUp",
                _ => return None,
            };
            let code = number(&event, "keyCode", 0.0, 255.0).unwrap_or(0.0).trunc();
            let mut params = json!({
                "type": kind,
                "key": word(&event, "key")?,
                "code": word(&event, "code").unwrap_or_default(),
                "windowsVirtualKeyCode": code,
                "nativeVirtualKeyCode": code,
                "modifiers": modifiers,
            });
            if kind == "keyDown" {
                params["text"] = text.into();
            }
            Some(("Input.dispatchKeyEvent", params))
        }
        _ => None,
    }
}

/// Stream frames to `frames` until the viewer leaves or the session ends. `inputs` are acted on
/// only when `control` is set.
///
/// # Errors
/// When the browser can't be reached or has no page to show.
pub async fn stream(
    access: &CdpAccess,
    control: bool,
    frames: mpsc::Sender<String>,
    mut inputs: mpsc::Receiver<String>,
    closed: &CancellationToken,
    on_input: &(dyn Fn() + Send + Sync),
) -> FcResult<()> {
    let client = CdpClient::connect(&access.ws_url).await?;
    let mut events = client.subscribe();
    let pages = own_pages(&client, access).await?;
    let id = |page: &Value| {
        page.get("targetId")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let target = pages
        .iter()
        .filter_map(id)
        .find(|t| *t == access.target)
        .or_else(|| pages.first().and_then(id))
        .ok_or_else(|| FcError::new(ErrorCode::BadGateway, "the session has no open page"))?;
    let attached = client
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
        )
        .await?;
    let session = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| FcError::new(ErrorCode::BadGateway, "the browser attached no session"))?;
    client.call(Some(session), "Page.enable", json!({})).await?;
    client
        .call(
            Some(session),
            "Page.startScreencast",
            json!({ "format": "jpeg", "quality": 60, "maxWidth": 1600, "maxHeight": 1600,
                    "everyNthFrame": 1 }),
        )
        .await?;
    loop {
        tokio::select! {
            () = closed.cancelled() => break,
            input = inputs.recv() => match input {
                None => break,
                Some(raw) if control => {
                    if let Some((method, params)) = input_call(&raw) {
                        on_input();
                        // A rejected event (the page is navigating) is not worth ending for.
                        let _ = client.call(Some(session), method, params).await;
                    }
                }
                Some(_) => {}
            },
            event = events.recv() => {
                let Ok(event) = event else { break };
                if event.session_id.as_deref() != Some(session) {
                    continue;
                }
                if event.method != "Page.screencastFrame" {
                    continue;
                }
                let frame = json!({
                    "type": "frame",
                    "data": event.params.get("data"),
                    "width": event.params.pointer("/metadata/deviceWidth"),
                    "height": event.params.pointer("/metadata/deviceHeight"),
                });
                // Acknowledging only after the viewer took the frame paces the browser.
                if frames.send(frame.to_string()).await.is_err() {
                    break;
                }
                let ack = json!({ "sessionId": event.params.get("sessionId") });
                let _ = client
                    .call(Some(session), "Page.screencastFrameAck", ack)
                    .await;
            }
        }
    }
    let _ = client
        .call(Some(session), "Page.stopScreencast", json!({}))
        .await;
    let _ = client
        .call(
            None,
            "Target.detachFromTarget",
            json!({ "sessionId": session }),
        )
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_input_is_rebuilt_bounded_and_limited_to_mouse_and_keys() {
        let (method, params) = input_call(
            r#"{"type":"mouse","event":"down","x":10.5,"y":1e9,"button":"left","clickCount":99,"modifiers":255,"extra":"x"}"#,
        )
        .unwrap();
        assert_eq!(method, "Input.dispatchMouseEvent");
        assert_eq!(params["type"], "mousePressed");
        assert_eq!(params["y"], 10_000.0);
        assert_eq!(params["clickCount"], 3.0);
        assert_eq!(params["modifiers"], 15.0);
        assert!(params.get("extra").is_none());
        let (_, wheel) =
            input_call(r#"{"type":"mouse","event":"wheel","x":0,"y":0,"deltaY":-99999}"#).unwrap();
        assert_eq!(wheel["deltaY"], -5000.0);
        let (method, key) = input_call(
            r#"{"type":"key","event":"down","key":"a","code":"KeyA","keyCode":65,"text":"a"}"#,
        )
        .unwrap();
        assert_eq!(method, "Input.dispatchKeyEvent");
        assert_eq!(
            (key["type"].as_str(), key["text"].as_str()),
            (Some("keyDown"), Some("a"))
        );
        let (_, plain) = input_call(r#"{"type":"key","event":"down","key":"Shift"}"#).unwrap();
        assert_eq!(plain["type"], "rawKeyDown");
        for bad in [
            "not json",
            "{}",
            r#"{"type":"Page.navigate","url":"file:///"}"#,
            r#"{"type":"mouse","event":"drop","x":0,"y":0}"#,
            r#"{"type":"mouse","event":"move","x":"0","y":0}"#,
            r#"{"type":"mouse","event":"move","x":0,"y":0,"button":"evil"}"#,
            r#"{"type":"key","event":"down"}"#,
        ] {
            assert_eq!(input_call(bad), None, "{bad}");
        }
        let long = format!(
            r#"{{"type":"key","event":"down","key":"a","text":"{}"}}"#,
            "a".repeat(500)
        );
        assert!(
            input_call(&long).unwrap().1.get("text").is_none(),
            "overlong text is dropped"
        );
    }

    #[test]
    fn the_live_page_needs_nothing_from_elsewhere() {
        assert!(!PAGE.contains("http://") && !PAGE.contains("https://"));
        assert_eq!(PAGE.matches("<script").count(), 1);
        assert!(PAGE.contains("NONCE"), "the CSP nonce placeholder");
    }
}
