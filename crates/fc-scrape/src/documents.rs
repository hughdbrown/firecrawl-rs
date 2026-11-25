//! Documents and images: content-type routing, parsing, and uploads (`PROMPT.md` §2.6, M7).

use std::borrow::Cow;

use base64::Engine as _;
use bytes::Bytes;
use fc_adblock::AdBlocker;
use fc_core::scrape::{Document, EngineUsed, Format, Metadata, ScrapeOptions, ScrapeRequest};
use fc_core::{ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_docparse::{DocumentSource, FailureKind, ParseRequest, ParsedOutput};
use fc_extract::Page as ParsedPage;
use fc_net::FetchedResponse;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::extraction::extract_error;
use crate::{Scraper, build_document, html_formats};

/// An uploaded file.
#[derive(Debug, Clone)]
pub struct Upload {
    pub source: DocumentSource,
    pub filename: String,
    pub content_type: Option<String>,
    /// When parsing is abandoned.
    pub deadline: Instant,
}

/// Content types that say nothing about the content.
const GENERIC: &[&str] = &[
    "",
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-download",
    "application/force-download",
    "application/zip",
    "application/x-zip-compressed",
    "text/plain",
];

/// Extensions trusted when the content type is generic and the bytes have no signature.
const CSV_EXTENSION: &str = "csv";

fn essence(content_type: Option<&str>) -> String {
    content_type
        .and_then(|c| c.split(';').next())
        .map(|c| c.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn file_name(url: &Url) -> Option<String> {
    url.path_segments()?
        .next_back()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extension(url: &Url) -> Option<String> {
    let name = file_name(url)?;
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// Whether a response is a document or image for `fc-docparse` (everything else goes through
/// the HTML or text pipeline). Looks only at headers, the URL and leading bytes; the worker
/// does the real detection.
pub(crate) fn is_document(content_type: Option<&str>, url: &Url, body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    if body.starts_with(b"%PDF-") {
        return true;
    }
    let mime = essence(content_type);
    if matches!(
        mime.as_str(),
        "text/html" | "application/xhtml+xml" | "text/markdown" | "text/x-markdown"
    ) {
        return false;
    }
    if mime != "text/plain" && fc_docparse::DocFormat::from_mime(&mime).is_some() {
        return true;
    }
    if !GENERIC.contains(&mime.as_str()) {
        return false;
    }
    let signed = [
        &b"PK\x03\x04"[..],
        b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1",
        b"{\\rtf",
        b"\x89PNG\r\n\x1A\n",
        b"\xFF\xD8\xFF",
        b"GIF87a",
        b"GIF89a",
        b"II*\0",
        b"MM\0*",
        b"\0\0\0\x0CjP  \r\n\x87\n",
        b"\xFF\x4F\xFF\x51",
    ]
    .iter()
    .any(|magic| body.starts_with(magic))
        || (body.starts_with(b"RIFF") && body.get(8..12) == Some(b"WEBP"))
        || (body.get(4..8) == Some(b"ftyp") && body.get(8..12) == Some(b"avif"));
    signed || extension(url).as_deref() == Some(CSV_EXTENSION)
}

/// Whether the URL names a document, so an option that would merely delay a page (`waitFor`)
/// must not send it to the browser, which would download it instead of rendering it.
fn names_a_document(url: &Url) -> bool {
    extension(url).is_some_and(|ext| {
        fc_docparse::supported_formats(true).iter().any(|f| {
            f.extensions
                .iter()
                .any(|e| e.trim_start_matches('.') == ext)
                && !matches!(
                    f.format,
                    "html" | "txt" | "md" | "png" | "jpg" | "gif" | "webp" | "avif" | "bmp"
                )
        })
    })
}

/// Whether this request needs the browser, once documents are taken into account.
pub(crate) fn needs_browser(req: &ScrapeRequest) -> bool {
    if !req.options.needs_browser() {
        return false;
    }
    let mut unhurried = req.options.clone();
    unhurried.wait_for = std::time::Duration::ZERO;
    unhurried.needs_browser() || !names_a_document(&req.url)
}

/// The error for content nothing can turn into the requested formats.
pub(crate) fn unsupported_content(content_type: Option<&str>) -> FcError {
    FcError::new(
        ErrorCode::UnsupportedSite,
        format!(
            "unsupported content type `{}`; request the rawBase64 format to receive the bytes",
            content_type.unwrap_or_default()
        ),
    )
}

/// Formats produced from a document's content.
fn needs_content(options: &ScrapeOptions) -> bool {
    options.formats.iter().any(|f| {
        !matches!(
            f,
            Format::RawBase64 | Format::Audio | Format::Video | Format::Screenshot(_)
        )
    })
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

impl Scraper {
    /// Build the document from an HTTP response, parsing document bodies. The flag is
    /// [`Scraper::build_document`]'s.
    pub(crate) async fn build(
        &self,
        req: &ScrapeRequest,
        resp: &FetchedResponse,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> FcResult<(Document, bool)> {
        let (adblock, request, response) = (self.adblock.clone(), req.clone(), resp.clone());
        let (mut doc, needs_javascript) = self
            .extraction
            .run(deadline, cancel, move |stop| {
                build_document(adblock.as_deref(), &request, &response, stop)
            })
            .await?;
        let content_type = resp.content_type();
        if !is_document(content_type, &resp.url, &resp.body) || !needs_content(&req.options) {
            return Ok((doc, needs_javascript));
        }
        let request = ParseRequest {
            source: DocumentSource::Bytes(resp.body.clone()),
            filename: file_name(&resp.url),
            content_type: content_type.map(str::to_owned),
            parsers: req.options.parsers.clone(),
            max_input_bytes: self.config.fetch.max_response_bytes,
            deadline,
        };
        match self.documents.parse(request, cancel).await {
            Ok(output) => {
                let html = output.is_html();
                doc = self
                    .document_formats(&req.options, output, &resp.url, doc, deadline, cancel)
                    .await?;
                doc.metadata.provider = Some(EngineUsed::Document.as_str().to_owned());
                // Documents are leaves for crawl discovery, unless they turned out to be pages.
                if !html {
                    doc.discovery.links.clear();
                }
            }
            Err(failure) => match failure.kind {
                FailureKind::Disabled if resp.body.starts_with(b"%PDF-") => {
                    // `parsers` without `pdf`: the contract returns the file itself.
                    doc.raw_base64 = Some(base64(&resp.body));
                }
                FailureKind::Disabled | FailureKind::Unsupported => {
                    if !req.options.wants("rawBase64") {
                        return Err(unsupported_content(content_type));
                    }
                }
                _ => return Err(failure.into()),
            },
        }
        Ok((doc, needs_javascript))
    }

    /// Parse an uploaded file (`POST /v2/parse`). Nothing is fetched or cached.
    ///
    /// # Errors
    /// Unsupported options, parse failures and the request deadline, each with its documented
    /// code.
    pub async fn parse_upload(
        &self,
        upload: Upload,
        principal: &PrincipalId,
        options: &ScrapeOptions,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        self.check_options(options)?;
        // There is no page URL; relative links in an uploaded file stay unresolved.
        let base =
            Url::parse("about:blank").map_err(|_| FcError::internal("Internal Server Error"))?;
        let req = ScrapeRequest {
            url: base.clone(),
            options: options.clone(),
        };
        // Model formats and redaction work on the Markdown even when it wasn't requested.
        let sourced = crate::llm::with_markdown(&req);
        let options = &sourced.options;
        let mut doc = Document {
            metadata: Metadata {
                status_code: 200,
                provider: Some(EngineUsed::Document.as_str().to_owned()),
                scrape_id: Some(JobId::new().to_string()),
                ..Metadata::default()
            },
            ..Document::default()
        };
        doc.metadata
            .extra
            .insert("sourceFile".into(), Value::String(upload.filename.clone()));
        let source = upload.source;
        if options.wants("rawBase64") {
            doc.raw_base64 = Some(base64(&read(&source).await?));
        }
        if needs_content(options) {
            let request = ParseRequest {
                source: source.clone(),
                filename: Some(upload.filename),
                content_type: upload.content_type.clone(),
                parsers: options.parsers.clone(),
                max_input_bytes: self.config.budgets.max_upload_bytes,
                deadline: upload.deadline,
            };
            match self.documents.parse(request, cancel).await {
                Ok(output) => {
                    let mime_type = output.mime_type.clone();
                    doc = self
                        .document_formats(options, output, &base, doc, upload.deadline, cancel)
                        .await?;
                    doc.metadata.content_type = Some(mime_type);
                }
                Err(f) if f.kind == FailureKind::Disabled && options.parsers.pdf.is_none() => {
                    doc.raw_base64 = Some(base64(&read(&source).await?));
                    doc.metadata.content_type = upload.content_type;
                }
                Err(failure) => return Err(failure.into()),
            }
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(FcError::new(
                ErrorCode::Conflict,
                "the request was cancelled",
            )),
            finished = self.finish(principal, &req, doc) => finished,
        }
    }

    /// Fill the requested formats from a parsed document.
    async fn document_formats(
        &self,
        options: &ScrapeOptions,
        output: ParsedOutput,
        url: &Url,
        mut doc: Document,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        let (adblock, options, url) = (self.adblock.clone(), options.clone(), url.clone());
        self.extraction
            .run(deadline, cancel, move |stop| {
                document_formats(adblock.as_deref(), &options, &output, &url, &mut doc, stop)?;
                Ok(doc)
            })
            .await
    }
}

/// Fill the requested formats from a parsed document.
fn document_formats(
    adblock: Option<&AdBlocker>,
    options: &ScrapeOptions,
    output: &ParsedOutput,
    url: &Url,
    doc: &mut Document,
    stop: &dyn Fn() -> bool,
) -> FcResult<()> {
    if let Some(html) = output.html.as_deref()
        && (output.is_html() || output.is_epub())
    {
        let mut html_options = Cow::Borrowed(options);
        if output.is_epub() {
            // A book has no navigation or ads to strip.
            let owned = html_options.to_mut();
            owned.only_main_content = false;
            owned.block_ads = false;
        }
        html_formats(adblock, &html_options, html, url, doc, stop)?;
        output.apply_to(doc);
        return Ok(());
    }
    output.apply_to(doc);
    let html: Cow<'_, str> = match output.html.as_deref() {
        Some(html) => Cow::Borrowed(html),
        // Markdown input has no HTML rendering of its own.
        None => Cow::Owned(format!("<pre>{}</pre>\n", escape_html(&output.markdown))),
    };
    let page = ParsedPage::parse(&html, stop).map_err(|e| extract_error(&e))?;
    let analysis = page.analyze(url);
    for format in &options.formats {
        match format {
            Format::Html => doc.html = Some(html.to_string()),
            Format::RawHtml => doc.raw_html = Some(html.to_string()),
            Format::Links => doc.links = Some(analysis.links.clone()),
            Format::Images => doc.images = Some(analysis.images.clone()),
            Format::Attributes(selectors) => {
                doc.attributes = Some(page.attributes(selectors));
            }
            Format::Highlights(query) => {
                doc.highlights = Some(fc_extract::highlights(&output.markdown, query, 2000));
            }
            // LLM formats work from the Markdown.
            f if matches!(f, Format::Markdown) || f.needs_llm() => {
                doc.markdown = Some(output.markdown.clone());
            }
            _ => {}
        }
    }
    Ok(())
}

async fn read(source: &DocumentSource) -> FcResult<Bytes> {
    match source {
        DocumentSource::Bytes(bytes) => Ok(bytes.clone()),
        DocumentSource::File(path) => tokio::fs::read(path).await.map(Bytes::from).map_err(|e| {
            tracing::error!(error = %e, "reading a spooled upload");
            FcError::internal("Internal Server Error")
        }),
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn routed(content_type: &str, path: &str, body: &[u8]) -> bool {
        let url = Url::parse(&format!("https://x.example{path}")).unwrap();
        let content_type = (!content_type.is_empty()).then_some(content_type);
        is_document(content_type, &url, body)
    }

    #[test]
    fn documents_are_recognized_by_type_signature_or_name() {
        for (content_type, path, body) in [
            ("application/pdf", "/a", &b"%PDF-1.7"[..]),
            ("text/html", "/a", b"%PDF-1.7"),
            ("application/octet-stream", "/a", b"%PDF-1.7"),
            ("application/pdf; x=y", "/a", b"<html>login</html>"),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "/a",
                b"PK\x03\x04",
            ),
            ("application/zip", "/a.docx", b"PK\x03\x04"),
            (
                "application/octet-stream",
                "/a",
                b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1",
            ),
            ("application/vnd.oasis.opendocument.text", "/a", b"PK"),
            ("application/rtf", "/a", b"{\\rtf1"),
            ("text/plain", "/a", b"{\\rtf1"),
            ("application/epub+zip", "/a", b"PK"),
            ("text/csv; charset=utf-8", "/a", b"a,b"),
            ("text/plain", "/data.CSV", b"a,b"),
            ("", "/data.csv", b"a,b"),
            ("image/png", "/a", b"\x89PNG\r\n\x1A\n"),
            ("image/webp", "/a", b"RIFF1234WEBP"),
            ("application/octet-stream", "/a", b"RIFF1234WEBP"),
            ("", "/a", b"\xFF\xD8\xFF"),
        ] {
            assert!(routed(content_type, path, body), "{content_type} {path}");
        }
        for (content_type, path, body) in [
            ("text/html", "/a.pdf", &b"<html>"[..]),
            ("text/plain", "/a.txt", b"hello"),
            ("text/markdown", "/a.md", b"# hi"),
            ("application/json", "/a.csv", b"{}"),
            ("image/svg+xml", "/a", b"<svg/>"),
            ("image/heic", "/a", b"heic"),
            ("video/mp4", "/a", b"\0\0\0\x18ftypmp42"),
            ("application/octet-stream", "/a", b"\x7FELF"),
            ("application/pdf", "/a", b""),
        ] {
            assert!(!routed(content_type, path, body), "{content_type} {path}");
        }
    }

    #[test]
    fn waiting_alone_does_not_send_a_document_to_the_browser() {
        let req = |path: &str, body: Value| {
            let mut body = body;
            body["url"] = json!(format!("https://x.example{path}"));
            fc_wire::parse_scrape_request(&body).unwrap()
        };
        assert!(!needs_browser(&req("/a.pdf?x=1", json!({"waitFor": 100}))));
        assert!(needs_browser(&req("/a", json!({"waitFor": 100}))));
        assert!(needs_browser(&req("/a.html", json!({"waitFor": 100}))));
        assert!(needs_browser(&req(
            "/a.pdf",
            json!({"x-engine": "browser"})
        )));
        assert!(needs_browser(&req(
            "/a.pdf",
            json!({"formats": ["screenshot"]})
        )));
        assert!(!needs_browser(&req("/a", json!({}))));
    }
}
