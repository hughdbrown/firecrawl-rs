//! One page, parsed once and read several ways, for a caller that may give up on it.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use fc_core::scrape::{AttributeResult, AttributeSelector};
use scraper::Html;
use url::Url;

use crate::analyze::{Analysis, analyze_doc, attributes};
use crate::clean::{MainContentStrategy, clean_page};
use crate::markdown::markdown_within;
use crate::parse::{Parsed, parse};
use crate::{ExtractError, ExtractOptions};

/// A page that took longer than this to parse is not given to a parser that can't be stopped.
const SLOW: Duration = Duration::from_secs(1);

/// A parsed page. `stop` is asked again and again by everything that takes long; once it answers
/// `true` the work ends with [`ExtractError::Stopped`].
pub struct Page<'a> {
    pub(crate) html: &'a str,
    pub(crate) stop: &'a dyn Fn() -> bool,
    parsed: Parsed,
    slow: bool,
}

impl std::fmt::Debug for Page<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").finish_non_exhaustive()
    }
}

impl<'a> Page<'a> {
    /// Parse `html` within the limits of this crate (nesting, attributes per tag, size).
    ///
    /// # Errors
    /// [`ExtractError::Stopped`].
    pub fn parse(html: &'a str, stop: &'a dyn Fn() -> bool) -> Result<Self, ExtractError> {
        let started = Instant::now();
        let parsed = parse(html, stop).ok_or(ExtractError::Stopped)?;
        Ok(Self {
            html,
            stop,
            parsed,
            slow: started.elapsed() > SLOW,
        })
    }

    pub(crate) fn doc(&self) -> &Html {
        &self.parsed.doc
    }

    pub(crate) fn hard_to_parse(&self) -> bool {
        self.parsed.limited || self.slow
    }

    /// Whether the page is larger than the limits allow, so that its end is missing.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.parsed.truncated
    }

    /// As [`crate::analyze`].
    #[must_use]
    pub fn analyze(&self, page_url: &Url) -> Analysis {
        analyze_doc(self.doc(), self.html.len(), page_url)
    }

    /// As [`crate::extract_attributes`].
    #[must_use]
    pub fn attributes(&self, selectors: &[AttributeSelector]) -> Vec<AttributeResult> {
        attributes(self.doc(), selectors)
    }

    /// The distinct class names and IDs in the page.
    #[must_use]
    pub fn classes_and_ids(&self) -> (BTreeSet<&str>, BTreeSet<&str>) {
        let (mut classes, mut ids) = (BTreeSet::new(), BTreeSet::new());
        for el in self.doc().tree.values().filter_map(|n| n.as_element()) {
            classes.extend(el.classes());
            ids.extend(el.id());
        }
        (classes, ids)
    }

    /// As [`crate::clean_html`].
    ///
    /// # Errors
    /// An invalid selector, or [`ExtractError::Stopped`].
    pub fn clean(&self, page_url: &Url, opts: &ExtractOptions) -> Result<String, ExtractError> {
        self.clean_with(page_url, opts, MainContentStrategy::default())
    }

    pub(crate) fn clean_with(
        &self,
        page_url: &Url,
        opts: &ExtractOptions,
        strategy: MainContentStrategy,
    ) -> Result<String, ExtractError> {
        let cleaned = clean_page(self, page_url, opts, strategy)?;
        if (self.stop)() {
            return Err(ExtractError::Stopped);
        }
        Ok(cleaned)
    }

    /// As [`crate::to_markdown`], for what [`Page::clean`] returned.
    ///
    /// # Errors
    /// [`ExtractError::Stopped`].
    pub fn markdown(&self, cleaned: &str) -> Result<String, ExtractError> {
        markdown_within(cleaned, self.stop).ok_or(ExtractError::Stopped)
    }
}
