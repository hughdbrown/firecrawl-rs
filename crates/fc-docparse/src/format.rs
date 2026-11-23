//! Format detection and the supported-formats list (`GET /v2/parse/formats`).
//!
//! Detection trusts the bytes first (magic numbers and, for containers, their contents), then
//! the file extension, then the content type. A mislabelled upload is therefore parsed as what
//! it is, and a text format without a signature (CSV, Markdown, plain text) needs a hint.

use std::io::Cursor;

use serde_json::{Value, json};

use crate::options::SourceHint;

/// A document format this crate can parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DocFormat {
    /// HTML / XHTML.
    Html,
    /// PDF.
    Pdf,
    /// Word (OOXML): `.docx`, `.docm`.
    Docx,
    /// Word 97-2003 binary: `.doc`.
    Doc,
    /// OpenDocument text.
    Odt,
    /// OpenDocument spreadsheet.
    Ods,
    /// OpenDocument presentation.
    Odp,
    /// Rich Text Format.
    Rtf,
    /// Excel (OOXML): `.xlsx`, `.xlsm`.
    Xlsx,
    /// Excel 97-2003 binary: `.xls`.
    Xls,
    /// Excel binary workbook: `.xlsb`.
    Xlsb,
    /// PowerPoint (OOXML): `.pptx`, `.pptm`.
    Pptx,
    /// PowerPoint 97-2003 binary: `.ppt`.
    Ppt,
    /// EPUB.
    Epub,
    /// Comma-separated values.
    Csv,
    /// Plain text.
    Text,
    /// Markdown.
    Markdown,
    /// PNG image.
    Png,
    /// JPEG image.
    Jpeg,
    /// JPEG 2000 image (JP2 container or raw codestream).
    Jp2,
    /// TIFF image.
    Tiff,
    /// GIF image.
    Gif,
    /// BMP image.
    Bmp,
    /// WebP image.
    Webp,
    /// AVIF image.
    Avif,
}

/// Whether a format is parsed as a document or OCR'd as an image (the wire `kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatKind {
    /// Parsed structurally.
    Document,
    /// OCR'd.
    Image,
}

impl FormatKind {
    /// Wire value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            FormatKind::Document => "document",
            FormatKind::Image => "image",
        }
    }
}

struct Spec {
    format: DocFormat,
    name: &'static str,
    extensions: &'static [&'static str],
    mime_types: &'static [&'static str],
}

/// Every supported format: canonical name, extensions (canonical first) and MIME types.
const SPECS: &[Spec] = &[
    Spec {
        format: DocFormat::Html,
        name: "html",
        extensions: &[".html", ".htm", ".xhtml"],
        mime_types: &["text/html", "application/xhtml+xml"],
    },
    Spec {
        format: DocFormat::Pdf,
        name: "pdf",
        extensions: &[".pdf"],
        mime_types: &["application/pdf", "application/x-pdf"],
    },
    Spec {
        format: DocFormat::Docx,
        name: "docx",
        extensions: &[".docx", ".docm"],
        mime_types: &[
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.ms-word.document.macroenabled.12",
        ],
    },
    Spec {
        format: DocFormat::Doc,
        name: "doc",
        extensions: &[".doc"],
        mime_types: &["application/msword"],
    },
    Spec {
        format: DocFormat::Odt,
        name: "odt",
        extensions: &[".odt"],
        mime_types: &["application/vnd.oasis.opendocument.text"],
    },
    Spec {
        format: DocFormat::Ods,
        name: "ods",
        extensions: &[".ods"],
        mime_types: &["application/vnd.oasis.opendocument.spreadsheet"],
    },
    Spec {
        format: DocFormat::Odp,
        name: "odp",
        extensions: &[".odp"],
        mime_types: &["application/vnd.oasis.opendocument.presentation"],
    },
    Spec {
        format: DocFormat::Rtf,
        name: "rtf",
        extensions: &[".rtf"],
        mime_types: &["application/rtf", "text/rtf"],
    },
    Spec {
        format: DocFormat::Xlsx,
        name: "xlsx",
        extensions: &[".xlsx", ".xlsm"],
        mime_types: &[
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.ms-excel.sheet.macroenabled.12",
        ],
    },
    Spec {
        format: DocFormat::Xls,
        name: "xls",
        extensions: &[".xls"],
        mime_types: &["application/vnd.ms-excel"],
    },
    Spec {
        format: DocFormat::Xlsb,
        name: "xlsb",
        extensions: &[".xlsb"],
        mime_types: &["application/vnd.ms-excel.sheet.binary.macroenabled.12"],
    },
    Spec {
        format: DocFormat::Pptx,
        name: "pptx",
        extensions: &[".pptx", ".pptm"],
        mime_types: &[
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "application/vnd.ms-powerpoint.presentation.macroenabled.12",
        ],
    },
    Spec {
        format: DocFormat::Ppt,
        name: "ppt",
        extensions: &[".ppt"],
        mime_types: &["application/vnd.ms-powerpoint"],
    },
    Spec {
        format: DocFormat::Epub,
        name: "epub",
        extensions: &[".epub"],
        mime_types: &["application/epub+zip"],
    },
    Spec {
        format: DocFormat::Csv,
        name: "csv",
        extensions: &[".csv"],
        mime_types: &["text/csv", "application/csv"],
    },
    Spec {
        format: DocFormat::Text,
        name: "txt",
        extensions: &[".txt"],
        mime_types: &["text/plain"],
    },
    Spec {
        format: DocFormat::Markdown,
        name: "md",
        extensions: &[".md", ".markdown"],
        mime_types: &["text/markdown", "text/x-markdown"],
    },
    Spec {
        format: DocFormat::Png,
        name: "png",
        extensions: &[".png"],
        mime_types: &["image/png"],
    },
    Spec {
        format: DocFormat::Jpeg,
        name: "jpg",
        extensions: &[".jpg", ".jpeg"],
        mime_types: &["image/jpeg"],
    },
    Spec {
        format: DocFormat::Jp2,
        name: "jp2",
        extensions: &[".jp2", ".j2k", ".jpf", ".jpx", ".j2c"],
        mime_types: &["image/jp2", "image/jpx", "image/jpeg2000"],
    },
    Spec {
        format: DocFormat::Tiff,
        name: "tiff",
        extensions: &[".tiff", ".tif"],
        mime_types: &["image/tiff"],
    },
    Spec {
        format: DocFormat::Gif,
        name: "gif",
        extensions: &[".gif"],
        mime_types: &["image/gif"],
    },
    Spec {
        format: DocFormat::Bmp,
        name: "bmp",
        extensions: &[".bmp"],
        mime_types: &["image/bmp", "image/x-ms-bmp"],
    },
    Spec {
        format: DocFormat::Webp,
        name: "webp",
        extensions: &[".webp"],
        mime_types: &["image/webp"],
    },
    Spec {
        format: DocFormat::Avif,
        name: "avif",
        extensions: &[".avif"],
        mime_types: &["image/avif"],
    },
];

impl DocFormat {
    fn spec(self) -> Option<&'static Spec> {
        SPECS.iter().find(|s| s.format == self)
    }

    /// Short wire name: the canonical extension without the dot.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.spec().map_or("unknown", |s| s.name)
    }

    /// Document or image.
    #[must_use]
    pub fn kind(self) -> FormatKind {
        match self {
            DocFormat::Png
            | DocFormat::Jpeg
            | DocFormat::Jp2
            | DocFormat::Tiff
            | DocFormat::Gif
            | DocFormat::Bmp
            | DocFormat::Webp
            | DocFormat::Avif => FormatKind::Image,
            _ => FormatKind::Document,
        }
    }

    /// The canonical MIME type.
    #[must_use]
    pub fn mime_type(self) -> &'static str {
        self.spec()
            .and_then(|s| s.mime_types.first().copied())
            .unwrap_or("application/octet-stream")
    }

    /// Whether this build can decode the format at all (AVIF needs the `avif` feature).
    #[must_use]
    pub fn compiled_in(self) -> bool {
        !matches!(self, DocFormat::Avif) || cfg!(feature = "avif")
    }

    fn from_extension(ext: &str) -> Option<Self> {
        SPECS
            .iter()
            .find(|s| {
                s.extensions
                    .iter()
                    .any(|e| e[1..].eq_ignore_ascii_case(ext))
            })
            .map(|s| s.format)
    }

    fn from_mime(mime: &str) -> Option<Self> {
        SPECS
            .iter()
            .find(|s| s.mime_types.iter().any(|m| m.eq_ignore_ascii_case(mime)))
            .map(|s| s.format)
    }
}

/// One entry of the `GET /v2/parse/formats` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatInfo {
    /// The format.
    pub doc_format: DocFormat,
    /// Short name, the canonical extension without the dot.
    pub format: &'static str,
    /// Document or image.
    pub kind: FormatKind,
    /// Accepted extensions, canonical first, each with its leading dot.
    pub extensions: &'static [&'static str],
    /// Accepted MIME types.
    pub mime_types: &'static [&'static str],
    /// Whether a parse of this format can succeed right now. Always `true` for documents;
    /// images need an OCR engine (and AVIF the `avif` feature).
    pub available: bool,
}

impl FormatInfo {
    /// The wire object for one format.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "format": self.format,
            "kind": self.kind.as_str(),
            "extensions": self.extensions,
            "mimeTypes": self.mime_types,
            "available": self.available,
        })
    }
}

/// Every format this crate parses. `ocr_available` says whether the caller has an OCR engine
/// ([`crate::DocParser::has_ocr`]); image formats are listed either way and flagged
/// `available: false` without one.
#[must_use]
pub fn supported_formats(ocr_available: bool) -> Vec<FormatInfo> {
    SPECS
        .iter()
        .map(|s| {
            let kind = s.format.kind();
            FormatInfo {
                doc_format: s.format,
                format: s.name,
                kind,
                extensions: s.extensions,
                mime_types: s.mime_types,
                available: match kind {
                    FormatKind::Document => true,
                    FormatKind::Image => ocr_available && s.format.compiled_in(),
                },
            }
        })
        .collect()
}

/// The `data` object of `GET /v2/parse/formats`: `{ "formats": [...] }`.
#[must_use]
pub fn supported_formats_json(ocr_available: bool) -> Value {
    let formats: Vec<Value> = supported_formats(ocr_available)
        .iter()
        .map(FormatInfo::to_json)
        .collect();
    json!({ "formats": formats })
}

/// Identify a document. Returns `None` when neither the bytes nor the hint name a supported
/// format.
#[must_use]
pub fn detect_format(bytes: &[u8], hint: SourceHint<'_>) -> Option<DocFormat> {
    if let Some(format) = sniff_magic(bytes) {
        return Some(format);
    }
    let hinted = hint
        .filename
        .and_then(extension_of)
        .and_then(DocFormat::from_extension)
        .or_else(|| {
            hint.content_type
                .map(essence)
                .and_then(|m| DocFormat::from_mime(&m))
        });
    match hinted {
        // Text formats carry no signature, so the hint decides.
        Some(
            f @ (DocFormat::Html
            | DocFormat::Csv
            | DocFormat::Text
            | DocFormat::Markdown
            | DocFormat::Rtf),
        ) => Some(f),
        // A binary format was announced but its signature is missing. A server that answers a
        // `.pdf` URL with an HTML error page is the common case.
        Some(other) => Some(if looks_like_html(bytes) {
            DocFormat::Html
        } else {
            other
        }),
        None => looks_like_html(bytes).then_some(DocFormat::Html),
    }
}

fn extension_of(name: &str) -> Option<&str> {
    // Tolerate a URL: drop the query and fragment, keep the last path segment.
    let name = name.split(['?', '#']).next().unwrap_or(name);
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then_some(ext)
}

fn essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase()
}

fn sniff_magic(bytes: &[u8]) -> Option<DocFormat> {
    let head = &bytes[..bytes.len().min(1024)];
    if head.windows(5).any(|w| w == b"%PDF-") {
        return Some(DocFormat::Pdf);
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return sniff_zip(bytes);
    }
    if crate::ole::is_cfb(bytes) {
        return sniff_cfb(bytes);
    }
    if bytes.starts_with(b"{\\rtf") {
        return Some(DocFormat::Rtf);
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(DocFormat::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(DocFormat::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(DocFormat::Gif);
    }
    if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        return Some(DocFormat::Tiff);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(DocFormat::Webp);
    }
    if bytes.starts_with(&[
        0, 0, 0, 0x0C, b'j', b'P', b' ', b' ', 0x0D, 0x0A, 0x87, 0x0A,
    ]) || bytes.starts_with(&[0xFF, 0x4F, 0xFF, 0x51])
    {
        return Some(DocFormat::Jp2);
    }
    if is_avif(bytes) {
        return Some(DocFormat::Avif);
    }
    // BMP: "BM", then a file size that is plausible and a zeroed reserved field.
    if bytes.len() >= 26 && bytes.starts_with(b"BM") && bytes[6..10] == [0, 0, 0, 0] {
        return Some(DocFormat::Bmp);
    }
    None
}

/// ISO-BMFF `ftyp` box whose major or compatible brands include `avif` / `avis`.
fn is_avif(bytes: &[u8]) -> bool {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = size.clamp(16, 256).min(bytes.len());
    bytes[8..end]
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        // Chunk 1 is the minor version, not a brand.
        .any(|(i, brand)| i != 1 && (*brand == *b"avif" || *brand == *b"avis"))
}

fn sniff_zip(bytes: &[u8]) -> Option<DocFormat> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let has = |zip: &zip::ZipArchive<Cursor<&[u8]>>, name: &str| zip.index_for_name(name).is_some();
    // ODF and EPUB declare themselves in a small, stored `mimetype` entry.
    if let Ok(mut entry) = zip.by_name("mimetype") {
        use std::io::Read;
        let mut mime = String::new();
        if entry.size() <= 256 && entry.read_to_string(&mut mime).is_ok() {
            match mime.trim() {
                "application/epub+zip" => return Some(DocFormat::Epub),
                m if m.starts_with("application/vnd.oasis.opendocument.text") => {
                    return Some(DocFormat::Odt);
                }
                m if m.starts_with("application/vnd.oasis.opendocument.spreadsheet") => {
                    return Some(DocFormat::Ods);
                }
                m if m.starts_with("application/vnd.oasis.opendocument.presentation") => {
                    return Some(DocFormat::Odp);
                }
                _ => {}
            }
        }
    }
    if has(&zip, "word/document.xml") {
        Some(DocFormat::Docx)
    } else if has(&zip, "xl/workbook.xml") {
        Some(DocFormat::Xlsx)
    } else if has(&zip, "xl/workbook.bin") {
        Some(DocFormat::Xlsb)
    } else if has(&zip, "ppt/presentation.xml") {
        Some(DocFormat::Pptx)
    } else if has(&zip, "META-INF/container.xml") {
        Some(DocFormat::Epub)
    } else {
        None
    }
}

fn sniff_cfb(bytes: &[u8]) -> Option<DocFormat> {
    let cfb = crate::ole::Cfb::open(bytes, "ole").ok()?;
    if cfb.has_stream("WordDocument") {
        Some(DocFormat::Doc)
    } else if cfb.has_stream("Workbook") || cfb.has_stream("Book") {
        Some(DocFormat::Xls)
    } else if cfb.has_stream("PowerPoint Document") {
        Some(DocFormat::Ppt)
    } else {
        None
    }
}

fn looks_like_html(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(2048)];
    let head = head.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(head);
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let text = text.trim_start();
    text.starts_with("<!doctype html")
        || text.starts_with("<html")
        || (text.starts_with("<?xml") && text.contains("<html"))
        || (text.starts_with('<') && (text.contains("<head") || text.contains("<body")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_beats_a_wrong_hint() {
        let pdf = b"%PDF-1.7\n...";
        assert_eq!(
            detect_format(pdf, SourceHint::filename("report.docx")),
            Some(DocFormat::Pdf)
        );
        assert_eq!(
            detect_format(b"{\\rtf1 hi}", SourceHint::default()),
            Some(DocFormat::Rtf)
        );
        assert_eq!(
            detect_format(b"\x89PNG\r\n\x1a\n....", SourceHint::default()),
            Some(DocFormat::Png)
        );
    }

    #[test]
    fn text_formats_need_a_hint() {
        let csv = b"a,b\n1,2\n";
        assert_eq!(detect_format(csv, SourceHint::default()), None);
        assert_eq!(
            detect_format(csv, SourceHint::filename("data.CSV")),
            Some(DocFormat::Csv)
        );
        assert_eq!(
            detect_format(csv, SourceHint::content_type("text/csv; charset=utf-8")),
            Some(DocFormat::Csv)
        );
        assert_eq!(
            detect_format(csv, SourceHint::filename("https://x.test/a/notes.md?dl=1")),
            Some(DocFormat::Markdown)
        );
    }

    #[test]
    fn html_error_page_behind_a_pdf_url_is_html() {
        let html = b"<!DOCTYPE html><html><body>Not found</body></html>";
        assert_eq!(
            detect_format(html, SourceHint::filename("report.pdf")),
            Some(DocFormat::Html)
        );
        assert_eq!(
            detect_format(html, SourceHint::default()),
            Some(DocFormat::Html)
        );
        // An announced binary format with unrecognizable bytes is still attempted (and fails
        // with a format-specific error) rather than reported as unsupported.
        assert_eq!(
            detect_format(b"garbage", SourceHint::filename("report.pdf")),
            Some(DocFormat::Pdf)
        );
    }

    #[test]
    fn avif_brand_is_read_from_ftyp() {
        let mut b = vec![0, 0, 0, 0x1C];
        b.extend_from_slice(b"ftypavif\0\0\0\0avifmif1miaf");
        assert_eq!(
            detect_format(&b, SourceHint::default()),
            Some(DocFormat::Avif)
        );
        let mut heic = vec![0, 0, 0, 0x18];
        heic.extend_from_slice(b"ftypheic\0\0\0\0mif1heic");
        assert_eq!(detect_format(&heic, SourceHint::default()), None);
    }

    #[test]
    fn formats_list_matches_the_pinned_extension_set() {
        // The extensions the pinned spec lists for the `file` part of POST /v2/parse.
        let pinned = [
            ".html", ".htm", ".xhtml", ".pdf", ".docx", ".doc", ".docm", ".odt", ".ods", ".odp",
            ".rtf", ".xlsx", ".xls", ".xlsm", ".xlsb", ".pptx", ".ppt", ".pptm", ".epub", ".csv",
        ];
        let formats = supported_formats(false);
        for ext in pinned {
            let info = formats
                .iter()
                .find(|f| f.extensions.contains(&ext))
                .unwrap_or_else(|| panic!("{ext} is not listed"));
            assert_eq!(info.kind, FormatKind::Document, "{ext}");
            assert!(info.available, "{ext}");
        }
        // Images are listed but unavailable without an OCR engine.
        let png = formats.iter().find(|f| f.format == "png").unwrap();
        assert_eq!(png.kind, FormatKind::Image);
        assert!(!png.available);
        assert!(
            supported_formats(true)
                .iter()
                .find(|f| f.format == "png")
                .unwrap()
                .available
        );
        // Canonical extension first, and it matches the short name.
        for f in &formats {
            assert_eq!(
                f.extensions[0].trim_start_matches('.'),
                f.format,
                "{}",
                f.format
            );
        }
        let json = supported_formats_json(false);
        assert_eq!(json["formats"][1]["format"], "pdf");
        assert_eq!(json["formats"][1]["mimeTypes"][0], "application/pdf");
    }
}
