//! Messages between the settings window and the app.
//!
//! The window can ask for exactly these things. It names no files, commands or URLs, and it
//! never receives a stored secret.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fc_core::config::ApiKeyConfig;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::settings::{Edits, Loaded, Outcome, generate_key};

/// The only page the window shows.
pub const PAGE: &str = "ferrocrawl://settings/";
/// Sent with every document: no remote content, inline code or connections of any kind.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_PENDING: usize = 20;

/// A bundled file: media type and content. `None` for anything else.
#[must_use]
pub fn asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/" => Some((
            "text/html; charset=utf-8",
            include_str!("../assets/settings.html"),
        )),
        "/settings.css" => Some((
            "text/css; charset=utf-8",
            include_str!("../assets/settings.css"),
        )),
        "/settings.js" => Some((
            "text/javascript; charset=utf-8",
            include_str!("../assets/settings.js"),
        )),
        _ => None,
    }
}

/// Whether the window may navigate to `url`.
#[must_use]
pub fn may_navigate(url: &str) -> bool {
    url == PAGE
}

/// What the window may ask for.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    Load {},
    Save { edits: Edits },
    GenerateKey { principal: String },
    CopyKey { id: String },
    DiscardKey { id: String },
    Restart {},
    Doctor {},
    OpenConfig {},
}

/// What the app does after answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Copy(String),
    Restart,
    Doctor,
    OpenConfig,
    ConfigSaved,
}

/// Parse a message from `page`.
///
/// # Errors
/// Why it was refused.
pub fn parse(page: &str, body: &str) -> Result<Request, String> {
    if !may_navigate(page) {
        return Err("message from an unexpected page".into());
    }
    if body.len() > MAX_MESSAGE {
        return Err("message too large".into());
    }
    serde_json::from_str(body).map_err(|e| format!("message not understood: {e}"))
}

/// JavaScript that hands `event` to the page. JSON is valid JavaScript, and `<` is escaped so
/// that no content can look like markup.
#[must_use]
pub fn script(event: &Value) -> String {
    let json = event
        .to_string()
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("window.ferrocrawl && window.ferrocrawl.receive({json});")
}

/// One open settings window.
#[derive(Debug)]
pub struct Window {
    config: PathBuf,
    loaded: Option<Loaded>,
    /// Generated keys that aren't saved yet: the raw key is kept only so that it can be copied.
    pending: BTreeMap<String, (String, ApiKeyConfig)>,
    next: u64,
}

impl Window {
    #[must_use]
    pub fn new(config: &Path) -> Self {
        Self {
            config: config.to_path_buf(),
            loaded: None,
            pending: BTreeMap::new(),
            next: 0,
        }
    }

    /// The file being edited.
    #[must_use]
    pub fn config(&self) -> &Path {
        &self.config
    }

    /// Answer a request: the event for the page, and what else to do.
    pub fn handle(&mut self, request: Request) -> (Option<Value>, Option<Effect>) {
        match request {
            Request::Load {} => {
                self.pending.clear();
                (Some(self.load()), None)
            }
            Request::Save { edits } => self.save(&edits),
            Request::GenerateKey { principal } => {
                let principal = principal.trim();
                if principal.is_empty()
                    || principal.len() > 100
                    || principal.chars().any(char::is_control)
                {
                    return (Some(failed("Name who will use the key.")), None);
                }
                if self.pending.len() >= MAX_PENDING {
                    return (
                        Some(failed("Save the keys you already generated first.")),
                        None,
                    );
                }
                let (key, record) = generate_key(principal);
                self.next += 1;
                let id = format!("k{}", self.next);
                let event = json!({
                    "event": "key", "id": id, "principal": principal, "key": key,
                });
                self.pending.insert(id, (key, record));
                (Some(event), None)
            }
            Request::CopyKey { id } => match self.pending.get(&id) {
                Some((key, _)) => (None, Some(Effect::Copy(key.clone()))),
                None => (Some(failed("That key is no longer available.")), None),
            },
            Request::DiscardKey { id } => {
                self.pending.remove(&id);
                (None, None)
            }
            Request::Restart {} => (None, Some(Effect::Restart)),
            Request::Doctor {} => (None, Some(Effect::Doctor)),
            Request::OpenConfig {} => (None, Some(Effect::OpenConfig)),
        }
    }

    fn load(&mut self) -> Value {
        match Loaded::read(&self.config) {
            Ok(loaded) => {
                let view = loaded.view();
                self.loaded = Some(loaded);
                json!({ "event": "settings", "settings": view })
            }
            Err(message) => {
                self.loaded = None;
                json!({
                    "event": "unreadable",
                    "path": self.config.display().to_string(),
                    "message": message,
                })
            }
        }
    }

    fn save(&mut self, edits: &Edits) -> (Option<Value>, Option<Effect>) {
        let Some(loaded) = &self.loaded else {
            return (Some(failed("The settings are not loaded.")), None);
        };
        let keys: Vec<ApiKeyConfig> = self.pending.values().map(|(_, k)| k.clone()).collect();
        match loaded.save(edits, &keys) {
            Ok(Outcome::Saved { backup }) => {
                self.pending.clear();
                let mut event = self.load();
                event["saved"] = json!(true);
                event["backup"] = json!(backup.map(|b| b.display().to_string()));
                (Some(event), Some(Effect::ConfigSaved))
            }
            Ok(Outcome::Unchanged) => (Some(json!({ "event": "unchanged" })), None),
            Ok(Outcome::Invalid(problems)) => (
                Some(json!({ "event": "invalid", "problems": problems })),
                None,
            ),
            Ok(Outcome::NeedsConfirmation(weakenings)) => (
                Some(json!({ "event": "confirm", "weakenings": weakenings })),
                None,
            ),
            Ok(Outcome::Conflict) => (
                Some(failed(
                    "The file changed since this window read it. Reload to see the current settings.",
                )),
                None,
            ),
            Err(message) => (Some(failed(&message)), None),
        }
    }
}

fn failed(message: &str) -> Value {
    json!({ "event": "failed", "message": message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bundled_page_may_send_messages() {
        let load = r#"{"cmd":"load"}"#;
        assert_eq!(parse(PAGE, load), Ok(Request::Load {}));
        for page in [
            "",
            "about:blank",
            "https://example.com/",
            "ferrocrawl://other/",
            "ferrocrawl://settings/evil",
            "ferrocrawl://settings/?x",
            "data:text/html,x",
        ] {
            assert!(parse(page, load).is_err(), "{page}");
            assert!(!may_navigate(page), "{page}");
        }
    }

    #[test]
    fn unknown_commands_fields_and_oversized_messages_are_refused() {
        for body in [
            "",
            "[]",
            r#"{"cmd":"shell","args":["rm"]}"#,
            r#"{"cmd":"copy-key","id":"k1","text":"anything"}"#,
            r#"{"cmd":"open-config","path":"/etc/passwd"}"#,
            r#"{"cmd":"restart","config":"/tmp/x"}"#,
            r#"{"cmd":"save","edits":{"path":"/etc/passwd"}}"#,
            r#"{"cmd":"save","edits":{"secrets":{"llm.api_key":{"op":"read"}}}}"#,
        ] {
            assert!(parse(PAGE, body).is_err(), "{body}");
        }
        let huge = format!(r#"{{"cmd":"copy-key","id":"{}"}}"#, "x".repeat(MAX_MESSAGE));
        assert!(parse(PAGE, &huge).unwrap_err().contains("too large"));
    }

    #[test]
    fn scripts_cannot_be_broken_out_of() {
        let text = script(&json!({"m": "</script>\u{2028}\"');alert(1)//"}));
        assert!(!text.contains('<') && !text.contains('\u{2028}'));
        assert!(
            text.contains(r#"\"');alert(1)//"}"#),
            "quotes stay escaped: {text}"
        );
    }

    #[test]
    fn the_bundled_page_needs_nothing_the_policy_forbids() {
        let (_, html) = asset("/").unwrap();
        assert!(html.contains("settings.js") && html.contains("settings.css"));
        for (_, text) in ["/", "/settings.js", "/settings.css"].map(|p| asset(p).unwrap()) {
            for banned in [
                "http://",
                "https://",
                "//cdn",
                "innerHTML",
                "eval(",
                " onclick=",
                "<style",
                " style=",
            ] {
                assert!(!text.contains(banned), "{banned}");
            }
        }
        assert_eq!(html.matches("<script").count(), 1);
        for path in ["", "/../Cargo.toml", "/settings.html", "/etc/passwd"] {
            assert!(asset(path).is_none(), "{path}");
        }
        assert!(
            !CONTENT_SECURITY_POLICY.contains("unsafe") && !CONTENT_SECURITY_POLICY.contains('*')
        );
    }

    fn window(text: &str) -> (tempfile::TempDir, Window) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.toml");
        std::fs::write(&path, text).unwrap();
        (dir, Window::new(&path))
    }

    fn event(window: &mut Window, body: Value) -> Value {
        let request = parse(PAGE, &body.to_string()).unwrap();
        window.handle(request).0.unwrap()
    }

    #[test]
    fn a_generated_key_is_shown_once_and_stored_as_a_hash() {
        let (_dir, mut w) = window("");
        let loaded = event(&mut w, json!({"cmd": "load"}));
        let key = event(&mut w, json!({"cmd": "generate-key", "principal": " me "}));
        let raw = key["key"].as_str().unwrap().to_string();
        assert_eq!(key["principal"], "me");
        let copy = Request::CopyKey {
            id: key["id"].as_str().unwrap().into(),
        };
        assert_eq!(w.handle(copy.clone()).1, Some(Effect::Copy(raw.clone())));

        let revision = &loaded["settings"]["revision"];
        let request = parse(
            PAGE,
            &json!({"cmd": "save", "edits": {"revision": revision}}).to_string(),
        )
        .unwrap();
        let (saved, effect) = w.handle(request);
        let saved = saved.unwrap();
        assert_eq!(
            (effect, &saved["saved"]),
            (Some(Effect::ConfigSaved), &json!(true))
        );
        assert!(!saved.to_string().contains(&raw));
        assert_eq!(saved["settings"]["apiKeys"][0]["principal"], "me");
        let text = std::fs::read_to_string(w.config()).unwrap();
        assert!(!text.contains(&raw));
        assert!(text.contains(&fc_service::sha256_hex(raw.as_bytes())));
        // After saving, the raw key is gone from the app too.
        assert_eq!(w.handle(copy).1, None);
    }

    #[test]
    fn discarded_keys_are_not_saved_and_nameless_ones_not_made() {
        let (_dir, mut w) = window("");
        let loaded = event(&mut w, json!({"cmd": "load"}));
        assert_eq!(
            event(&mut w, json!({"cmd": "generate-key", "principal": " "}))["event"],
            "failed"
        );
        let key = event(&mut w, json!({"cmd": "generate-key", "principal": "me"}));
        let discard = json!({"cmd": "discard-key", "id": key["id"]}).to_string();
        w.handle(parse(PAGE, &discard).unwrap());
        let revision = &loaded["settings"]["revision"];
        let outcome = event(
            &mut w,
            json!({"cmd": "save", "edits": {"revision": revision}}),
        );
        assert_eq!(outcome["event"], "unchanged");
    }

    #[test]
    fn outcomes_reach_the_page() {
        let (_dir, mut w) = window("");
        assert_eq!(
            event(&mut w, json!({"cmd": "save", "edits": {}}))["event"],
            "failed"
        );
        let revision = event(&mut w, json!({"cmd": "load"}))["settings"]["revision"].clone();
        let mut save = |edits: Value| {
            let mut edits = edits;
            edits["revision"] = revision.clone();
            event(&mut w, json!({"cmd": "save", "edits": edits}))
        };
        assert_eq!(
            save(json!({"values": {"server.bind": "0.0.0.0:1"}}))["event"],
            "invalid"
        );
        assert_eq!(
            save(json!({"values": {"security.block_private_networks": false}}))["event"],
            "confirm"
        );
        assert_eq!(
            save(json!({"values": {"log.level": "info"}}))["saved"],
            true
        );
        // The revision is now old.
        assert_eq!(
            save(json!({"values": {"log.level": "warn"}}))["event"],
            "failed"
        );
        let (_dir, mut w) = window("[broken");
        assert_eq!(event(&mut w, json!({"cmd": "load"}))["event"], "unreadable");
    }
}
