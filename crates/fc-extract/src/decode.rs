//! Step 2: bytes → text.

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};

/// How many leading bytes are sniffed for a `<meta>` charset declaration.
const SNIFF_LEN: usize = 4096;

/// Decode an HTML response body to text.
///
/// Precedence: byte-order mark > `charset` parameter of `content_type` > `<meta charset>` /
/// `<meta http-equiv="Content-Type" content="...; charset=...">` within the first 4 KB >
/// UTF-8. Malformed sequences become U+FFFD; this never fails.
#[must_use]
pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        let body = bytes.get(bom_len..).unwrap_or_default();
        return encoding.decode_without_bom_handling(body).0.into_owned();
    }
    let encoding = content_type
        .and_then(charset_from_content_type)
        .or_else(|| sniff_meta_charset(bytes))
        .unwrap_or(UTF_8);
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

/// The encoding named by the `charset` parameter of a `Content-Type` value.
fn charset_from_content_type(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        Encoding::for_label(value.trim().as_bytes())
    })
}

/// The encoding declared by a `<meta>` tag in the first [`SNIFF_LEN`] bytes.
fn sniff_meta_charset(bytes: &[u8]) -> Option<&'static Encoding> {
    let head = bytes.get(..SNIFF_LEN.min(bytes.len())).unwrap_or_default();
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    let mut from = 0;
    while let Some(pos) = find(&lower[from..], b"<meta") {
        let start = from + pos + 5;
        let end = lower[start..]
            .iter()
            .position(|&b| b == b'>')
            .map_or(lower.len(), |p| start + p);
        if let Some(encoding) = charset_in_tag(&lower[start..end]) {
            // Per the HTML spec, a UTF-16 declaration in an ASCII-compatible prescan means UTF-8,
            // and x-user-defined means windows-1252.
            return Some(if encoding == UTF_16LE || encoding == UTF_16BE {
                UTF_8
            } else if encoding.name() == "x-user-defined" {
                WINDOWS_1252
            } else {
                encoding
            });
        }
        from = end;
    }
    None
}

/// Find `charset = value` inside the (lowercased) attribute text of one `<meta>` tag.
fn charset_in_tag(tag: &[u8]) -> Option<&'static Encoding> {
    let mut from = 0;
    while let Some(pos) = find(&tag[from..], b"charset") {
        let mut i = from + pos + "charset".len();
        while tag.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if tag.get(i) != Some(&b'=') {
            from = i;
            continue;
        }
        i += 1;
        while tag
            .get(i)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'"' || *b == b'\'')
        {
            i += 1;
        }
        let start = i;
        while tag
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
        {
            i += 1;
        }
        if let Some(encoding) = tag.get(start..i).and_then(Encoding::for_label) {
            return Some(encoding);
        }
        from = i.max(from + pos + 1);
    }
    None
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_wins_over_everything() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("<meta charset=\"windows-1252\">caf\u{e9}".as_bytes());
        let text = decode_html(&bytes, Some("text/html; charset=shift_jis"));
        assert!(text.ends_with("caf\u{e9}"));
        assert!(!text.starts_with('\u{feff}'));

        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("hi".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_html(&utf16, None), "hi");
    }

    #[test]
    fn header_charset_beats_meta() {
        let bytes = b"<meta charset=\"utf-8\"><p>caf\xe9</p>";
        let text = decode_html(bytes, Some("text/html; Charset=\"ISO-8859-1\""));
        assert!(text.contains("caf\u{e9}"));
    }

    #[test]
    fn meta_charset_is_sniffed() {
        let bytes = b"<html><head><meta charset=windows-1252><title>\x93q\x94</title>";
        assert!(decode_html(bytes, Some("text/html")).contains("\u{201c}q\u{201d}"));

        let http_equiv = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=Shift_JIS\">\x93\xfa\x96\x7b";
        assert!(decode_html(http_equiv, None).ends_with("\u{65e5}\u{672c}"));
    }

    #[test]
    fn meta_utf16_means_utf8() {
        let bytes = "<meta charset=\"utf-16\">\u{e9}".as_bytes();
        assert!(decode_html(bytes, None).ends_with('\u{e9}'));
    }

    #[test]
    fn meta_beyond_sniff_window_is_ignored() {
        let mut bytes = vec![b' '; SNIFF_LEN];
        bytes.extend_from_slice(b"<meta charset=windows-1252>\xe9");
        assert!(decode_html(&bytes, None).ends_with('\u{fffd}'));
    }

    #[test]
    fn fallback_is_lossy_utf8() {
        assert_eq!(decode_html(b"ok \xff", None), "ok \u{fffd}");
        assert_eq!(decode_html(b"", None), "");
        assert_eq!(
            decode_html(
                "plain \u{2713}".as_bytes(),
                Some("text/html; charset=bogus")
            ),
            "plain \u{2713}"
        );
    }
}
