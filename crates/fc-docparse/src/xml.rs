//! A small event model over `quick-xml`, shared by the OOXML, ODF and EPUB readers.
//!
//! Each part is parsed into a flat event list with owned names and already-resolved text, so
//! the format readers are plain loops with no lifetime or entity handling. DTDs are skipped and
//! only the five predefined entities and numeric references are resolved, so there is no
//! entity expansion to bound.

use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::Event;

use crate::error::ParseError;

/// One XML event. Empty elements are reported as `Start` followed by `End`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Xml {
    Start(Element),
    End(String),
    Text(String),
}

/// An element start tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Element {
    /// Qualified name as written (`w:p`).
    pub qname: String,
    /// Attributes as `(qualified name, value)`.
    pub attrs: Vec<(String, String)>,
}

impl Element {
    /// Local name (`p` for `w:p`).
    pub(crate) fn name(&self) -> &str {
        local(&self.qname)
    }

    /// Value of the first attribute whose local name is `name`.
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| local(k) == name)
            .map(|(_, v)| v.as_str())
    }

    /// Value of the attribute whose qualified name is exactly `qname`.
    pub(crate) fn attr_q(&self, qname: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == qname)
            .map(|(_, v)| v.as_str())
    }
}

/// Local part of a qualified name.
pub(crate) fn local(qname: &str) -> &str {
    qname.rsplit_once(':').map_or(qname, |(_, l)| l)
}

/// Decode an XML part: honour a BOM, otherwise UTF-8 (lossy).
pub(crate) fn decode_xml(bytes: &[u8]) -> String {
    match encoding_rs::Encoding::for_bom(bytes) {
        Some((encoding, bom_len)) => encoding
            .decode_without_bom_handling(&bytes[bom_len..])
            .0
            .into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Parse a whole XML part. `format` names the container for error messages and `max_depth`
/// bounds element nesting.
pub(crate) fn parse_xml(
    bytes: &[u8],
    format: &'static str,
    max_depth: u64,
) -> Result<Vec<Xml>, ParseError> {
    let text = decode_xml(bytes);
    let mut reader = Reader::from_str(&text);
    reader.config_mut().expand_empty_elements = true;
    let mut out: Vec<Xml> = Vec::new();
    let mut depth: u64 = 0;
    let bad = |detail: String| ParseError::malformed(format, format!("invalid XML: {detail}"));
    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                depth += 1;
                if depth > max_depth {
                    return Err(ParseError::LimitExceeded {
                        what: "XML nesting depth",
                        limit: max_depth,
                    });
                }
                let mut attrs = Vec::new();
                for attr in start.attributes().with_checks(false) {
                    let attr = attr.map_err(|e| bad(e.to_string()))?;
                    let value = attr
                        .normalized_value(XmlVersion::Implicit1_0)
                        .map_or_else(|_| attr.value.to_string(), |v| v.into_owned());
                    attrs.push((attr.key.into_inner().to_owned(), value));
                }
                out.push(Xml::Start(Element {
                    qname: start.name().into_inner().to_owned(),
                    attrs,
                }));
            }
            Ok(Event::End(end)) => {
                depth = depth.saturating_sub(1);
                out.push(Xml::End(end.name().into_inner().to_owned()));
            }
            // Text outside the root element (whitespace around the prolog) is not content.
            Ok(Event::Text(_) | Event::CData(_)) if depth == 0 => {}
            Ok(Event::Text(t)) => push_text(&mut out, &t.xml10_content()),
            Ok(Event::CData(t)) => push_text(&mut out, &t.into_inner()),
            Ok(Event::GeneralRef(r)) => {
                let resolved = match r.resolve_char_ref() {
                    Ok(Some(c)) => Some(c),
                    Ok(None) => match &*r.into_inner() {
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some('\u{a0}'),
                        _ => None,
                    },
                    Err(_) => None,
                };
                if let Some(c) = resolved {
                    push_text(&mut out, c.encode_utf8(&mut [0; 4]));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(bad(e.to_string())),
        }
    }
    Ok(out)
}

fn push_text(out: &mut Vec<Xml>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Xml::Text(prev)) = out.last_mut() {
        prev.push_str(text);
    } else {
        out.push(Xml::Text(text.to_owned()));
    }
}

/// Index just past the `End` that closes the `Start` at `start` (which must be a `Start`).
/// Used to skip a subtree.
pub(crate) fn skip_subtree(events: &[Xml], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < events.len() {
        match &events[i] {
            Xml::Start(_) => depth += 1,
            Xml::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            Xml::Text(_) => {}
        }
        i += 1;
    }
    events.len()
}

/// All text inside the subtree whose `Start` is at `start`.
pub(crate) fn subtree_text(events: &[Xml], start: usize) -> String {
    let end = skip_subtree(events, start);
    let mut text = String::new();
    for event in &events[start..end] {
        if let Xml::Text(t) = event {
            text.push_str(t);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_text_entities_and_attributes() {
        let xml = br#"<?xml version="1.0"?><!DOCTYPE a [<!ENTITY x "boom">]>
<w:a xmlns:w="u" w:val="1 &amp; 2" r:id="rId1"><b/>x &lt; y &#65;&unknown;<![CDATA[<raw>]]></w:a>"#;
        let events = parse_xml(xml, "docx", 16).unwrap();
        let Xml::Start(a) = &events[0] else {
            panic!("expected start")
        };
        assert_eq!(a.name(), "a");
        assert_eq!(a.attr("val"), Some("1 & 2"));
        assert_eq!(a.attr_q("r:id"), Some("rId1"));
        assert_eq!(subtree_text(&events, 0), "x < y A<raw>");
        assert_eq!(skip_subtree(&events, 0), events.len());
        assert!(matches!(&events[1], Xml::Start(b) if b.name() == "b"));
        assert_eq!(events[2], Xml::End("b".into()));
    }

    #[test]
    fn depth_is_bounded_and_garbage_is_an_error() {
        let deep = "<a>".repeat(40);
        assert!(matches!(
            parse_xml(deep.as_bytes(), "docx", 32),
            Err(ParseError::LimitExceeded { .. })
        ));
        assert!(matches!(
            parse_xml(b"<a><b></a>", "docx", 32),
            Err(ParseError::Malformed { .. })
        ));
    }
}
