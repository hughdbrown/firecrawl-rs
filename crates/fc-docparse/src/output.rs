//! The serializable parse result that crosses the worker process boundary.

use fc_core::scrape::Document;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::document::{DocMetadata, ParsedDocument};
use crate::format::{DocFormat, FormatKind};

/// What a parse produced, ready to be copied into a domain [`Document`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedOutput {
    /// Short format name (`pdf`, `docx`, ...).
    pub format: String,
    /// Canonical MIME type of the detected format.
    pub mime_type: String,
    /// Whether the file was OCR'd as an image.
    pub is_image: bool,
    /// The whole document as Markdown.
    pub markdown: String,
    /// See [`ParsedDocument::html`].
    pub html: Option<String>,
    /// Properties read from the file.
    pub metadata: DocMetadata,
    /// Physical per-page Markdown.
    pub pages: Option<Vec<(u32, String)>>,
    /// Layout blocks in the wire shape.
    pub blocks: Option<Value>,
    /// Notes about skipped or degraded content.
    pub warnings: Vec<String>,
}

impl From<ParsedDocument> for ParsedOutput {
    fn from(doc: ParsedDocument) -> Self {
        Self {
            format: doc.format.name().to_owned(),
            mime_type: doc.format.mime_type().to_owned(),
            is_image: doc.format.kind() == FormatKind::Image,
            blocks: doc.blocks_json(),
            markdown: doc.markdown,
            html: doc.html,
            metadata: doc.metadata,
            pages: doc.pages.map(|pages| {
                pages
                    .into_iter()
                    .map(|p| (p.page_number, p.markdown))
                    .collect()
            }),
            warnings: doc.warnings,
        }
    }
}

impl ParsedOutput {
    /// Whether the source itself was HTML, so the caller's HTML pipeline applies to it.
    #[must_use]
    pub fn is_html(&self) -> bool {
        self.format == DocFormat::Html.name()
    }

    /// Whether the source's content is HTML chapters (EPUB).
    #[must_use]
    pub fn is_epub(&self) -> bool {
        self.format == DocFormat::Epub.name()
    }

    /// Copy pages, blocks, warnings and file metadata into `doc`. The content formats
    /// (`markdown`, `html`, ...) are left to the caller, which knows what was requested.
    pub fn apply_to(&self, doc: &mut Document) {
        doc.pages.clone_from(&self.pages);
        doc.blocks.clone_from(&self.blocks);
        doc.warnings.extend(self.warnings.iter().cloned());
        let meta = &mut doc.metadata;
        let set = |slot: &mut Option<String>, value: &Option<String>| {
            if let Some(v) = value.as_ref().filter(|v| !v.trim().is_empty()) {
                *slot = Some(v.clone());
            }
        };
        set(&mut meta.title, &self.metadata.title);
        set(&mut meta.description, &self.metadata.description);
        set(&mut meta.language, &self.metadata.language);
        set(&mut meta.keywords, &self.metadata.keywords);
        if meta.content_type.is_none() {
            meta.content_type = Some(self.mime_type.clone());
        }
        if let Some(n) = self.metadata.num_pages {
            meta.num_pages = Some(n);
        }
        if let Some(n) = self.metadata.total_pages {
            meta.extra.insert("totalPages".into(), json!(n));
        }
        if let Some(author) = self
            .metadata
            .author
            .as_ref()
            .filter(|a| !a.trim().is_empty())
        {
            meta.extra.insert("author".into(), json!(author));
        }
    }
}
