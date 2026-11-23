//! Bounded reads from ZIP containers (OOXML, ODF, EPUB).
//!
//! A ZIP entry's declared size is attacker-controlled, so nothing here trusts it: every entry
//! is inflated through a counting reader that stops at the remaining expansion budget. The
//! budget is shared by all reads of one parse.

use std::io::{Cursor, Read};

use zip::ZipArchive;
use zip::result::ZipError;

use crate::error::ParseError;
use crate::options::{CancelFlag, ParseLimits};

pub(crate) struct Archive<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    format: &'static str,
    remaining: u64,
    limit: u64,
    cancel: CancelFlag,
}

impl<'a> Archive<'a> {
    pub(crate) fn open(
        bytes: &'a [u8],
        format: &'static str,
        limits: &ParseLimits,
        cancel: &CancelFlag,
    ) -> Result<Self, ParseError> {
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
            ParseError::malformed(format, format!("not a valid ZIP container: {e}"))
        })?;
        if zip.len() as u64 > limits.max_archive_entries {
            return Err(ParseError::LimitExceeded {
                what: "archive entry count",
                limit: limits.max_archive_entries,
            });
        }
        Ok(Self {
            zip,
            format,
            remaining: limits.max_expanded_bytes,
            limit: limits.max_expanded_bytes,
            cancel: cancel.clone(),
        })
    }

    /// Entry names in archive order.
    pub(crate) fn names(&self) -> Vec<String> {
        self.zip
            .file_names()
            .filter_map(Result::ok)
            .map(std::borrow::Cow::into_owned)
            .collect()
    }

    /// Read one entry, or `None` when it does not exist.
    pub(crate) fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, ParseError> {
        self.cancel.check()?;
        let format = self.format;
        let entry = match self.zip.by_name(name) {
            Ok(entry) => entry,
            Err(ZipError::FileNotFound) => return Ok(None),
            Err(ZipError::UnsupportedArchive(why))
                if why.to_ascii_lowercase().contains("password") =>
            {
                return Err(ParseError::Encrypted { format });
            }
            Err(e) => {
                return Err(ParseError::malformed(
                    format,
                    format!("cannot read `{name}`: {e}"),
                ));
            }
        };
        if entry.encrypted() {
            return Err(ParseError::Encrypted { format });
        }
        let mut data = Vec::new();
        // One byte past the budget distinguishes "exactly at" from "over".
        let read = entry
            .take(self.remaining.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|e| ParseError::malformed(format, format!("cannot inflate `{name}`: {e}")))?;
        if read as u64 > self.remaining {
            return Err(ParseError::LimitExceeded {
                what: "expanded archive size in bytes",
                limit: self.limit,
            });
        }
        self.remaining -= read as u64;
        Ok(Some(data))
    }

    /// Read an entry that must exist.
    pub(crate) fn read_required(&mut self, name: &str) -> Result<Vec<u8>, ParseError> {
        let format = self.format;
        self.read(name)?
            .ok_or_else(|| ParseError::malformed(format, format!("missing part `{name}`")))
    }
}

/// Inflate every entry into a sink and fail if the archive expands past the budget. Used
/// before handing a container to a third-party reader that does not bound its own reads.
pub(crate) fn preflight(
    bytes: &[u8],
    format: &'static str,
    limits: &ParseLimits,
    cancel: &CancelFlag,
) -> Result<(), ParseError> {
    let mut archive = Archive::open(bytes, format, limits, cancel)?;
    let mut buf = vec![0u8; 64 * 1024];
    for index in 0..archive.zip.len() {
        cancel.check()?;
        let mut entry = match archive.zip.by_index(index) {
            Ok(entry) => entry,
            Err(ZipError::UnsupportedArchive(why))
                if why.to_ascii_lowercase().contains("password") =>
            {
                return Err(ParseError::Encrypted { format });
            }
            Err(e) => {
                return Err(ParseError::malformed(
                    format,
                    format!("cannot read entry {index}: {e}"),
                ));
            }
        };
        loop {
            let n = entry.read(&mut buf).map_err(|e| {
                ParseError::malformed(format, format!("cannot inflate entry {index}: {e}"))
            })?;
            if n == 0 {
                break;
            }
            if n as u64 > archive.remaining {
                return Err(ParseError::LimitExceeded {
                    what: "expanded archive size in bytes",
                    limit: archive.limit,
                });
            }
            archive.remaining -= n as u64;
        }
    }
    Ok(())
}

/// Resolve `target` (a relationship or manifest reference) against the directory of `base`,
/// producing a normalized archive path. Percent-escapes are decoded and `..` cannot climb out
/// of the archive root.
pub(crate) fn resolve_path(base: &str, target: &str) -> String {
    let target = target.split(['#', '?']).next().unwrap_or(target);
    let mut parts: Vec<String> = Vec::new();
    if !target.starts_with('/')
        && let Some((dir, _)) = base.rsplit_once('/')
    {
        parts.extend(dir.split('/').filter(|p| !p.is_empty()).map(str::to_owned));
    }
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(percent_decode(p)),
        }
    }
    parts.join("/")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_resolve_relative_to_the_base_part() {
        assert_eq!(
            resolve_path("ppt/slides/slide1.xml", "../notesSlides/n1.xml"),
            "ppt/notesSlides/n1.xml"
        );
        assert_eq!(
            resolve_path("OEBPS/content.opf", "text/ch%201.xhtml#a"),
            "OEBPS/text/ch 1.xhtml"
        );
        assert_eq!(
            resolve_path("word/document.xml", "/word/media/a.png"),
            "word/media/a.png"
        );
        assert_eq!(resolve_path("a.opf", "../../../etc/passwd"), "etc/passwd");
    }
}

/// A small archive that expands past the budget is rejected, however small its input is
/// (the declared entry size is never trusted).
#[test]
fn a_decompression_bomb_is_rejected_at_the_budget() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let limits = ParseLimits {
        max_expanded_bytes: 64 * 1024,
        ..ParseLimits::default()
    };
    let cancel = CancelFlag::new();

    // One stored entry under the budget and one entry far over it. (The crate's zip build has
    // no compressor, so entries are stored; the budget guards the inflated size of any entry,
    // compressed or not, and the declared entry size is never trusted.)
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("ok", options).unwrap();
    writer.write_all(&[0; 1024]).unwrap();
    writer.start_file("bomb", options).unwrap();
    writer.write_all(&[0; 1024 * 1024]).unwrap();
    let bytes = writer.finish().unwrap().into_inner();

    let mut archive = Archive::open(&bytes, "docx", &limits, &cancel).unwrap();
    assert!(archive.read("ok").unwrap().is_some());
    assert!(matches!(
        archive.read("bomb"),
        Err(ParseError::LimitExceeded { what, .. }) if what == "expanded archive size in bytes"
    ));
    assert!(matches!(
        preflight(&bytes, "docx", &limits, &cancel),
        Err(ParseError::LimitExceeded { .. })
    ));
}
