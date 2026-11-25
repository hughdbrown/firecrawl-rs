//! Replay state: what is kept of a scrape so a later session can start where it ended, once (or
//! if) no live context is left (`PROMPT.md` §2.7).

use std::collections::BTreeMap;
use std::path::PathBuf;

use fc_browser::{BrowserState, PageSpec, ProfileSpec, ScrapeTrace};
use fc_core::scrape::Location;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

/// Serialized, sealed and stored per scrape job. Never created for ZDR scrapes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayState {
    pub url: String,
    user_agent: Option<String>,
    accept_language: Option<String>,
    mobile: bool,
    viewport: Option<(u32, u32)>,
    country: Option<String>,
    languages: Vec<String>,
    headers: BTreeMap<String, String>,
    block_ads: bool,
    skip_tls_verification: bool,
    profile: Option<(PathBuf, bool)>,
    cookies: Vec<Value>,
    origin: String,
    local_storage: BTreeMap<String, String>,
    session_storage: BTreeMap<String, String>,
}

impl ReplayState {
    /// From a finished scrape, with the browser state exported from its page if it had one.
    #[must_use]
    pub fn new(trace: &ScrapeTrace, state: Option<&BrowserState>) -> Self {
        let spec = &trace.spec;
        let mut replay = Self {
            url: trace.url.clone(),
            user_agent: spec.user_agent.clone(),
            accept_language: spec.accept_language.clone(),
            mobile: spec.mobile,
            viewport: spec.viewport,
            country: spec.location.as_ref().map(|l| l.country.clone()),
            languages: spec
                .location
                .as_ref()
                .map(|l| l.languages.clone())
                .unwrap_or_default(),
            headers: spec.headers.clone(),
            block_ads: spec.block_ads,
            skip_tls_verification: spec.skip_tls_verification,
            profile: spec
                .profile
                .as_ref()
                .map(|p| (p.dir.clone(), p.save_changes)),
            cookies: trace
                .set_cookies
                .iter()
                .filter_map(|c| parse_set_cookie(c, &trace.url))
                .collect(),
            origin: String::new(),
            local_storage: BTreeMap::new(),
            session_storage: BTreeMap::new(),
        };
        if let Some(state) = state {
            replay.update(state);
        }
        replay
    }

    /// Take over newer browser state (the page may have moved on since the scrape).
    pub fn update(&mut self, state: &BrowserState) {
        if Url::parse(&state.url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
            self.url.clone_from(&state.url);
        }
        self.cookies.clone_from(&state.cookies);
        self.origin.clone_from(&state.origin);
        self.local_storage.clone_from(&state.local_storage);
        self.session_storage.clone_from(&state.session_storage);
    }

    /// Whether the scrape used a persistent profile.
    #[must_use]
    pub fn has_profile(&self) -> bool {
        self.profile.is_some()
    }

    /// How to open a page like the scrape's.
    #[must_use]
    pub fn spec(&self) -> PageSpec {
        PageSpec {
            user_agent: self.user_agent.clone(),
            accept_language: self.accept_language.clone(),
            mobile: self.mobile,
            viewport: self.viewport,
            location: self.country.as_ref().map(|country| Location {
                country: country.clone(),
                languages: self.languages.clone(),
            }),
            headers: self.headers.clone(),
            block_ads: self.block_ads,
            skip_tls_verification: self.skip_tls_verification,
            profile: self.profile.as_ref().map(|(dir, save)| ProfileSpec {
                dir: dir.clone(),
                save_changes: *save,
            }),
        }
    }

    /// The cookies and storage to load into it. A profile brings its own.
    #[must_use]
    pub fn browser_state(&self) -> Option<BrowserState> {
        if self.has_profile() {
            return None;
        }
        Some(BrowserState {
            url: self.url.clone(),
            cookies: self.cookies.clone(),
            origin: self.origin.clone(),
            local_storage: self.local_storage.clone(),
            session_storage: self.session_storage.clone(),
        })
    }
}

/// A `Set-Cookie` value as a CDP cookie for `url`.
///
/// `Domain` is ignored, so the cookie stays on the exact host that set it: the browser does not
/// check that a cookie set over CDP belongs to its origin.
fn parse_set_cookie(header: &str, url: &str) -> Option<Value> {
    let mut parts = header.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut cookie = json!({ "name": name, "value": value.trim(), "url": url });
    for attribute in parts {
        let (key, value) = attribute
            .split_once('=')
            .map_or((attribute.trim(), ""), |(k, v)| (k.trim(), v.trim()));
        match key.to_ascii_lowercase().as_str() {
            "secure" => cookie["secure"] = true.into(),
            "httponly" => cookie["httpOnly"] = true.into(),
            "path" if value.starts_with('/') => cookie["path"] = value.into(),
            "samesite" => {
                let same_site = match value.to_ascii_lowercase().as_str() {
                    "strict" => "Strict",
                    "lax" => "Lax",
                    "none" => "None",
                    _ => continue,
                };
                cookie["sameSite"] = same_site.into();
            }
            // Deleted at once: there is nothing to carry over.
            "max-age" if value.starts_with('-') || value == "0" => return None,
            _ => {}
        }
    }
    Some(cookie)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{JobId, PrincipalId};

    fn trace() -> ScrapeTrace {
        ScrapeTrace {
            scrape_id: JobId::new(),
            principal: PrincipalId::local(),
            url: "https://a.test/final".into(),
            spec: PageSpec {
                user_agent: Some("ua".into()),
                mobile: true,
                location: Some(Location {
                    country: "DE".into(),
                    languages: vec!["de".into()],
                }),
                headers: BTreeMap::from([("x-token".into(), "1".into())]),
                block_ads: true,
                ..PageSpec::default()
            },
            set_cookies: vec![
                "sid=42; HttpOnly; Secure; Path=/; SameSite=Lax; Domain=.evil.test".into(),
                "gone=1; Max-Age=0".into(),
                "=broken".into(),
                "nonsense".into(),
            ],
        }
    }

    #[test]
    fn a_trace_survives_serialization_as_the_same_spec() {
        let replay = ReplayState::new(&trace(), None);
        let text = serde_json::to_string(&replay).unwrap();
        let back: ReplayState = serde_json::from_str(&text).unwrap();
        assert_eq!(back, replay);
        assert_eq!(back.spec(), trace().spec);
        let state = back.browser_state().unwrap();
        assert_eq!(
            state.cookies,
            [
                json!({ "name": "sid", "value": "42", "url": "https://a.test/final",
                     "httpOnly": true, "secure": true, "path": "/", "sameSite": "Lax" })
            ],
            "host-only whatever Domain says"
        );
    }

    #[test]
    fn newer_browser_state_replaces_the_trace() {
        let mut replay = ReplayState::new(&trace(), None);
        replay.update(&BrowserState {
            url: "https://a.test/later".into(),
            cookies: vec![json!({"name": "n", "value": "v"})],
            origin: "https://a.test".into(),
            local_storage: BTreeMap::from([("k".into(), "v".into())]),
            session_storage: BTreeMap::new(),
        });
        assert_eq!(replay.url, "https://a.test/later");
        assert_eq!(replay.browser_state().unwrap().local_storage["k"], "v");
        replay.update(&BrowserState {
            url: "about:blank".into(),
            ..BrowserState::default()
        });
        assert_eq!(replay.url, "https://a.test/later", "only web pages count");
    }

    #[test]
    fn a_profile_brings_its_own_state() {
        let mut t = trace();
        t.spec.profile = Some(ProfileSpec {
            dir: "/p".into(),
            save_changes: true,
        });
        let replay = ReplayState::new(&t, None);
        assert!(replay.has_profile());
        assert_eq!(replay.browser_state(), None);
        assert_eq!(replay.spec().profile, t.spec.profile);
    }
}
