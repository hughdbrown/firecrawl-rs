//! Ad and cookie-banner filtering (`blockAds`), backed by Brave's `adblock` engine.
//!
//! The engine is built from filter-list *text* (EasyList syntax). Downloading the lists is the
//! caller's job (operator-configured URLs fetched through a `ServiceClient`, cached on disk);
//! list contents are third-party data and are never bundled in this repository.
//!
//! Two uses:
//! - **Network blocking** in the browser engine's request interception
//!   ([`AdBlocker::should_block`]).
//! - **Cosmetic filtering** during HTML cleanup: [`AdBlocker::hide_selectors`] returns CSS
//!   selectors the scraper passes to extraction as additional exclude selectors.

use std::collections::HashSet;

/// Well-known list names → download URLs (`[adblock] lists` in config).
pub const KNOWN_LISTS: &[(&str, &str)] = &[
    ("easylist", "https://easylist.to/easylist/easylist.txt"),
    (
        "easyprivacy",
        "https://easylist.to/easylist/easyprivacy.txt",
    ),
    (
        "cookie-banners",
        "https://secure.fanboy.co.nz/fanboy-cookiemonster.txt",
    ),
];

/// Download URL for a configured list name (names may also be full URLs).
#[must_use]
pub fn list_url(name: &str) -> Option<&str> {
    if name.starts_with("https://") || name.starts_with("http://") {
        return Some(name);
    }
    KNOWN_LISTS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, url)| *url)
}

/// A compiled filter engine.
pub struct AdBlocker {
    engine: adblock::Engine,
    rule_count: usize,
}

impl std::fmt::Debug for AdBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdBlocker")
            .field("rule_count", &self.rule_count)
            .finish_non_exhaustive()
    }
}

impl AdBlocker {
    /// Compile from the text of one or more filter lists.
    #[must_use]
    pub fn from_lists<S: AsRef<str>>(lists: &[S]) -> Self {
        let mut set = adblock::lists::FilterSet::new(false);
        let mut rule_count = 0;
        for list in lists {
            let text = list.as_ref();
            rule_count += text
                .lines()
                .map(str::trim)
                .filter(|l| {
                    // Skip comments (`!`), metadata headers (`[Adblock Plus 2.0]`, ...), and blanks.
                    !l.is_empty() && !l.starts_with('!') && !l.starts_with('[')
                })
                .count();
            set.add_filter_list(text.to_string(), adblock::lists::ParseOptions::default());
        }
        Self {
            engine: adblock::Engine::new_with_filter_set(set),
            rule_count,
        }
    }

    /// An engine with no rules (blocks nothing).
    #[must_use]
    pub fn empty() -> Self {
        Self::from_lists::<&str>(&[])
    }

    /// Number of non-comment, non-blank filter-list lines compiled. List metadata headers
    /// (e.g. `[Adblock Plus 2.0]`) are excluded; lines the engine's parser rejects are still
    /// counted, so this can slightly overcount the rules the engine actually loaded.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rule_count
    }

    /// Whether a subresource request should be blocked. `request_type` uses the browser's
    /// resource-type names (`script`, `image`, `stylesheet`, `xmlhttprequest`, `document`, ...);
    /// `method` is the request's HTTP method (e.g. `GET`, `POST`), which `$method=` rules match
    /// against. Malformed URLs fail open (not blocked).
    #[must_use]
    pub fn should_block(
        &self,
        url: &str,
        source_url: &str,
        request_type: &str,
        method: &str,
    ) -> bool {
        match adblock::request::Request::new(url, source_url, request_type, method) {
            Ok(req) => self.engine.check_network_request(&req).should_block(),
            Err(_) => false,
        }
    }

    /// CSS selectors to remove from a page at `page_url`: URL-specific hide rules plus the
    /// generic rules triggered by the page's `classes` and `ids`.
    #[must_use]
    pub fn hide_selectors<'a>(
        &self,
        page_url: &str,
        classes: impl IntoIterator<Item = &'a str>,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Vec<String> {
        let resources = self.engine.url_cosmetic_resources(page_url);
        let mut selectors: HashSet<String> = resources.hide_selectors;
        if !resources.generichide {
            selectors.extend(self.engine.hidden_class_id_selectors(
                classes,
                ids,
                &resources.exceptions,
            ));
        }
        let mut out: Vec<String> = selectors.into_iter().collect();
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "[Adblock Plus 2.0]\n! test list\n  \n! indented comment\n||ads.example.com^\n/banner/*\n##.cookie-consent\n##.ad-slot\nnews.example##.sponsored\n@@||ads.example.com/allowed.js\n";

    #[test]
    fn adblocker_is_send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<AdBlocker>();
    }

    #[test]
    fn network_rules_block_and_except() {
        let blocker = AdBlocker::from_lists(&[LIST]);
        assert_eq!(blocker.rule_count(), 6);
        assert!(blocker.should_block(
            "https://ads.example.com/x.js",
            "https://news.example/",
            "script",
            "GET"
        ));
        assert!(blocker.should_block(
            "https://cdn.example/banner/1.png",
            "https://news.example/",
            "image",
            "GET"
        ));
        assert!(!blocker.should_block(
            "https://ads.example.com/allowed.js",
            "https://news.example/",
            "script",
            "GET"
        ));
        assert!(!blocker.should_block(
            "https://news.example/app.js",
            "https://news.example/",
            "script",
            "GET"
        ));
    }

    #[test]
    fn method_specific_rules_match() {
        let blocker = AdBlocker::from_lists(&["||ads.example.com^$method=post\n"]);
        assert!(blocker.should_block(
            "https://ads.example.com/x.js",
            "https://news.example/",
            "script",
            "POST"
        ));
        assert!(!blocker.should_block(
            "https://ads.example.com/x.js",
            "https://news.example/",
            "script",
            "GET"
        ));
    }

    #[test]
    fn cosmetic_selectors_include_generic_and_site_specific() {
        let blocker = AdBlocker::from_lists(&[LIST]);
        let selectors = blocker.hide_selectors(
            "https://news.example/a",
            ["cookie-consent", "content"],
            ["main"],
        );
        assert!(
            selectors.contains(&".cookie-consent".to_string()),
            "{selectors:?}"
        );
        assert!(
            selectors.contains(&".sponsored".to_string()),
            "{selectors:?}"
        );
        assert!(
            !selectors.contains(&".ad-slot".to_string()),
            "class not present on page: {selectors:?}"
        );
        let elsewhere =
            blocker.hide_selectors("https://other.example/", ["content"], Vec::<&str>::new());
        assert!(!elsewhere.contains(&".sponsored".to_string()));
    }

    #[test]
    fn empty_engine_blocks_nothing_and_list_names_resolve() {
        let blocker = AdBlocker::empty();
        assert!(!blocker.should_block(
            "https://ads.example.com/x.js",
            "https://a.example/",
            "script",
            "GET"
        ));
        assert_eq!(
            list_url("easylist"),
            Some("https://easylist.to/easylist/easylist.txt")
        );
        assert_eq!(
            list_url("https://lists.example/x.txt"),
            Some("https://lists.example/x.txt")
        );
        assert_eq!(list_url("unknown"), None);
    }
}
