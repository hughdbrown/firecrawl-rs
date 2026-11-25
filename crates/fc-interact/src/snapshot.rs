//! What prompt mode shows the model: the page's text and its interactive elements.

use std::fmt::Write as _;

use fc_browser::Page;
use fc_core::{FcError, FcResult};
use serde::Deserialize;

const MAX_ELEMENTS: usize = 120;
const MAX_TEXT: usize = 6000;

/// Lists interactive elements without changing the page. Each gets a CSS path and a fingerprint,
/// which stay on our side; the model sees only numbers and descriptions.
const SNAPSHOT_JS: &str = r#"((maxElements, maxText) => {
  const clip = (s, n) => (s || '').replace(/\s+/g, ' ').trim().slice(0, n);
  const path = el => {
    const parts = [];
    for (let e = el; e && e.nodeType === 1 && e !== document.documentElement; e = e.parentElement) {
      const same = e.parentElement ? Array.from(e.parentElement.children).filter(c => c.localName === e.localName) : [e];
      parts.unshift(CSS.escape(e.localName) + (same.length > 1 ? ':nth-of-type(' + (same.indexOf(e) + 1) + ')' : ''));
    }
    return 'html > ' + parts.join(' > ');
  };
  const name = el => clip(el.getAttribute('aria-label') || (el.labels && el.labels[0] && el.labels[0].innerText) || el.placeholder || el.innerText || el.alt || el.title || el.name || '', 80);
  const visible = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };
  const elements = [];
  for (const el of document.querySelectorAll('a[href], button, input, select, textarea, summary, [role=button], [role=link], [role=tab], [role=menuitem], [role=checkbox], [contenteditable=true], [onclick]')) {
    if (elements.length >= maxElements) break;
    if (el.disabled || el.type === 'hidden' || !visible(el)) continue;
    const secret = el.type === 'password';
    elements.push({
      selector: path(el), fingerprint: el.localName + '|' + name(el),
      kind: el.getAttribute('role') || (el.localName === 'input' ? 'input ' + (el.type || 'text') : el.localName),
      name: name(el), value: secret ? '' : clip(el.value, 60), href: el.localName === 'a' ? el.href : '',
    });
  }
  return { url: location.href, title: document.title, text: clip(document.body ? document.body.innerText : '', maxText), elements };
})"#;

/// One interactive element.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct Element {
    pub selector: String,
    pub fingerprint: String,
    pub kind: String,
    pub name: String,
    pub value: String,
    pub href: String,
}

/// A page as the model sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct Snapshot {
    pub url: String,
    pub title: String,
    pub text: String,
    pub elements: Vec<Element>,
}

impl Snapshot {
    /// Take one.
    ///
    /// # Errors
    /// When the page can't be read.
    pub async fn take(page: &dyn Page) -> FcResult<Self> {
        let value = page
            .evaluate(&format!("{SNAPSHOT_JS}({MAX_ELEMENTS}, {MAX_TEXT})"))
            .await?;
        let mut snapshot: Self = serde_json::from_value(value)
            .map_err(|_| FcError::bad_request("the page could not be described"))?;
        // The page controls these values; the limits are ours.
        snapshot.elements.truncate(MAX_ELEMENTS);
        let clip = |text: &mut String, max: usize| {
            if text.chars().count() > max {
                *text = text.chars().take(max).collect();
            }
        };
        clip(&mut snapshot.url, 2000);
        clip(&mut snapshot.title, 300);
        clip(&mut snapshot.text, MAX_TEXT);
        for element in &mut snapshot.elements {
            clip(&mut element.kind, 40);
            clip(&mut element.name, 80);
            clip(&mut element.value, 60);
            clip(&mut element.href, 500);
        }
        Ok(snapshot)
    }

    /// The text given to the model (as untrusted data) and returned as `result`.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!("URL: {}\nTitle: {}\n\nElements:\n", self.url, self.title);
        for (index, e) in self.elements.iter().enumerate() {
            let _ = write!(out, "[{index}] {} \"{}\"", e.kind, e.name);
            if !e.value.is_empty() {
                let _ = write!(out, " value=\"{}\"", e.value);
            }
            if !e.href.is_empty() {
                let _ = write!(out, " -> {}", e.href);
            }
            out.push('\n');
        }
        let _ = write!(out, "\nText:\n{}", self.text);
        out
    }

    /// The element a model's number refers to, if it is still the same element.
    ///
    /// # Errors
    /// A message for the model.
    pub async fn resolve(&self, page: &dyn Page, index: usize) -> Result<&Element, String> {
        let element = self
            .elements
            .get(index)
            .ok_or_else(|| format!("there is no element [{index}]"))?;
        let selector = serde_json::Value::String(element.selector.clone());
        let now = page
            .evaluate(&format!(
                "((selector) => {{ const el = document.querySelector(selector); if (!el) return ''; \
                 const clip = s => (s || '').replace(/\\s+/g, ' ').trim().slice(0, 80); \
                 return el.localName + '|' + clip(el.getAttribute('aria-label') || (el.labels && el.labels[0] && el.labels[0].innerText) || el.placeholder || el.innerText || el.alt || el.title || el.name || ''); }})({selector})"
            ))
            .await
            .map_err(|e| e.message)?;
        if now.as_str() == Some(element.fingerprint.as_str()) {
            Ok(element)
        } else {
            Err(format!("element [{index}] changed; look at the page again"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_browser::FakePage;
    use serde_json::json;

    #[tokio::test]
    async fn what_the_page_reports_is_bounded_and_selectors_stay_private() {
        let page = FakePage::with_html("");
        let many: Vec<_> = (0..500)
            .map(|i| {
                json!({"selector": format!("#secret-{i}"), "fingerprint": "a|b",
                            "kind": "button", "name": "x".repeat(5000)})
            })
            .collect();
        page.eval_queue.lock().unwrap().push_back(Ok(json!({
            "url": "https://x.test/", "title": "T", "text": "y".repeat(50_000), "elements": many
        })));
        let snapshot = Snapshot::take(&page).await.unwrap();
        assert_eq!(snapshot.elements.len(), MAX_ELEMENTS);
        let text = snapshot.render();
        assert!(text.len() < 25_000, "{}", text.len());
        assert!(!text.contains("#secret"));
        page.eval_queue
            .lock()
            .unwrap()
            .push_back(Ok(json!("nonsense")));
        assert!(Snapshot::take(&page).await.is_err());
    }

    #[tokio::test]
    async fn an_element_that_changed_is_not_acted_on() {
        let page = FakePage::with_html("");
        let snapshot = Snapshot {
            elements: vec![Element {
                selector: "#buy".into(),
                fingerprint: "button|Cancel".into(),
                ..Element::default()
            }],
            ..Snapshot::default()
        };
        page.eval_queue.lock().unwrap().extend([
            Ok(json!("button|Cancel")),
            Ok(json!("button|Delete everything")),
        ]);
        assert!(snapshot.resolve(&page, 0).await.is_ok());
        assert!(snapshot.resolve(&page, 0).await.is_err());
        assert!(snapshot.resolve(&page, 1).await.is_err());
    }
}
