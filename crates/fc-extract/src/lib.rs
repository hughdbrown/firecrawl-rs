//! Pure HTML transforms: cleaning, main content, Markdown, links, metadata.
//!
//! Everything in this crate is a pure function over strings and bytes: no I/O, no network, no
//! global state. The scrape pipeline (PROMPT.md, M3) calls these functions in a fixed order and
//! never deletes content before it has been measured:
//!
//! 1. keep the original bytes (done by the caller);
//! 2. [`decode_html`] turns bytes into text;
//! 3. [`analyze`] reads the **raw** DOM: metadata, `<base href>`, links, images and the
//!    [`looks_client_rendered`] signal; [`extract_attributes`] serves the `attributes` format;
//! 4. + 5. [`clean_html`] selects the main content and removes non-content markup;
//! 6. [`to_markdown`] converts cleaned HTML to Markdown ([`normalize_markdown`] is its final,
//!    separately testable whitespace pass).
//!
//! HTML is parsed under limits (`parse.rs`) that keep the cost of a hostile page near linear.
//! [`Page`] parses a page once for all of these steps and lets the caller end them early.
//!
//! [`highlights`] (BM25 ranking over Markdown chunks) and [`branding_from_styles`] (a pure
//! function over a browser computed-style dump) complete the format set.
//!
//! Main-content selection is documented in `docs/adr/0003-main-content-extraction.md`.

mod analyze;
mod branding;
mod clean;
mod client_rendered;
mod decode;
mod dom;
mod highlights;
mod markdown;
mod page;
mod parse;

pub use analyze::{Analysis, PageMetadata, analyze, extract_attributes};
pub use branding::branding_from_styles;
pub use clean::clean_html;
pub use client_rendered::looks_client_rendered;
pub use decode::decode_html;
pub use highlights::highlights;
pub use markdown::{normalize_markdown, to_markdown};
pub use page::Page;

/// Options for [`clean_html`] (steps 4 and 5 of the pipeline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractOptions {
    /// Keep only the page's main content (drop navigation, banners, sidebars, comments, ...).
    pub only_main_content: bool,
    /// CSS selectors; when non-empty, only matching elements (and their subtrees) are kept.
    pub include_tags: Vec<String>,
    /// CSS selectors; matching elements (and their subtrees) are removed.
    pub exclude_tags: Vec<String>,
    /// Drop `<img>` elements whose `src` is a `data:` URI.
    pub remove_base64_images: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            only_main_content: true,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            remove_base64_images: true,
        }
    }
}

/// Errors from the extraction functions that take user-supplied selectors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtractError {
    /// An `includeTags` / `excludeTags` entry is not a valid CSS selector.
    #[error("invalid CSS selector: {0:?}")]
    InvalidSelector(String),
    /// The caller's `stop` ended the work (see [`Page`]).
    #[error("the extraction was stopped")]
    Stopped,
}

/// Main-content strategies, exposed only so the ADR 0003 spike (`examples/main_content_spike.rs`)
/// can measure them side by side. Not part of the supported API.
#[doc(hidden)]
pub mod spike {
    pub use crate::clean::{MainContentStrategy, clean_html_with_strategy};
}
