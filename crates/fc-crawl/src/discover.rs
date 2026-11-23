//! Link discovery from fetched documents.
//!
//! Crawl discovery is driven by *document links* only: `<a href>` / `<area href>` as
//! `fc-extract` reports them for the `links` format. Subresources (scripts, images, beacons,
//! XHR) never become frontier entries. When the scrape pipeline has already analyzed a page,
//! pass its `links` straight to [`crate::step::FetchedPage`]; this helper is for callers
//! that only hold the HTML (map's start page, tests).

use url::Url;

/// What a document says about where to go next.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocumentLinks {
    /// Absolute `http(s)` link targets, de-duplicated, in document order.
    pub links: Vec<String>,
    /// `<link rel=canonical>`, resolved against the page.
    pub canonical: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Extract the document links, canonical URL, title and description of `html`, resolving
/// relative references against `page_url` (and `<base href>`). Never fails.
#[must_use]
pub fn document_links(html: &str, page_url: &Url) -> DocumentLinks {
    let analysis = fc_extract::analyze(html, page_url);
    DocumentLinks {
        links: analysis.links,
        canonical: analysis.metadata.canonical,
        title: analysis.metadata.title,
        description: analysis.metadata.description,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_document_links_are_discovered() {
        let html = r##"<html><head>
            <title>Docs</title>
            <meta name="description" content="All the docs">
            <link rel="canonical" href="/docs/">
            <link rel="stylesheet" href="/style.css">
            <link rel="alternate" hreflang="de" href="/de/docs/">
            <script src="/app.js"></script>
          </head><body>
            <a href="guide">Guide</a>
            <a href="/blog/post#comments">Post</a>
            <a href="https://other.org/x">Other</a>
            <a href="guide">Guide again</a>
            <a href="#top">Top</a>
            <a href="mailto:a@example.com">Mail</a>
            <a href="javascript:void(0)">JS</a>
            <img src="/logo.png">
            <iframe src="/frame"></iframe>
            <form action="/search"></form>
          </body></html>"##;
        let page = Url::parse("https://example.com/docs/index.html").unwrap();
        let found = document_links(html, &page);
        assert_eq!(
            found.links,
            [
                "https://example.com/docs/guide",
                "https://example.com/blog/post#comments",
                "https://other.org/x",
            ]
        );
        assert_eq!(
            found.canonical.as_deref(),
            Some("https://example.com/docs/")
        );
        assert_eq!(found.title.as_deref(), Some("Docs"));
        assert_eq!(found.description.as_deref(), Some("All the docs"));
    }

    #[test]
    fn base_href_is_honored_and_garbage_is_harmless() {
        let html = r#"<base href="https://cdn.example.com/root/"><a href="a">a</a>"#;
        let page = Url::parse("https://example.com/x").unwrap();
        assert_eq!(
            document_links(html, &page).links,
            ["https://cdn.example.com/root/a"]
        );
        assert_eq!(document_links("\0<<<>>", &page), DocumentLinks::default());
    }
}
