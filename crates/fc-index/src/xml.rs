//! A small element tree for the feeds and articles we read. Depth- and size-bounded; entities
//! other than the predefined ones are dropped, and nothing external is ever resolved.

use fc_net::UpstreamError;
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::Event;

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 200_000;

#[derive(Debug, Default, Clone)]
pub(crate) struct Node {
    /// Local name, without a namespace prefix.
    pub(crate) name: String,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) children: Vec<Child>,
}

#[derive(Debug, Clone)]
pub(crate) enum Child {
    Text(String),
    Node(Node),
}

impl Node {
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn elements<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter_map(move |c| match c {
            Child::Node(n) if n.name == name => Some(n),
            _ => None,
        })
    }

    pub(crate) fn first(&self, name: &str) -> Option<&Node> {
        self.children.iter().find_map(|c| match c {
            Child::Node(n) if n.name == name => Some(n),
            _ => None,
        })
    }

    /// All text below this node, spaces collapsed.
    pub(crate) fn text(&self) -> String {
        let mut out = String::new();
        self.push_text(&mut out);
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn push_text(&self, out: &mut String) {
        for c in &self.children {
            match c {
                Child::Text(t) => out.push_str(t),
                Child::Node(n) => n.push_text(out),
            }
        }
    }
}

fn local(name: &str) -> String {
    name.rsplit(':').next().unwrap_or_default().to_string()
}

/// Parse a document into its root element.
pub(crate) fn parse(input: &str) -> Result<Node, UpstreamError> {
    let bad = |_| UpstreamError::Invalid;
    let mut reader = Reader::from_str(input);
    let mut stack = vec![Node::default()];
    let mut nodes = 0usize;
    loop {
        let (start, empty) = match reader.read_event().map_err(bad)? {
            Event::Eof => break,
            Event::Start(e) => (Some(e), false),
            Event::Empty(e) => (Some(e), true),
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(UpstreamError::Invalid);
                }
                if let Some(done) = stack.pop()
                    && let Some(parent) = stack.last_mut()
                {
                    parent.children.push(Child::Node(done));
                }
                continue;
            }
            Event::Text(t) => {
                push(&mut stack, t.xml10_content().into_owned());
                continue;
            }
            Event::CData(t) => {
                push(&mut stack, t.into_inner().into_owned());
                continue;
            }
            Event::GeneralRef(r) => {
                let resolved = match r.resolve_char_ref() {
                    Ok(Some(c)) => Some(c),
                    Ok(None) => match &*r.into_inner() {
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => None,
                    },
                    Err(_) => None,
                };
                if let Some(c) = resolved {
                    push(&mut stack, c.to_string());
                }
                continue;
            }
            _ => continue,
        };
        let Some(e) = start else { continue };
        nodes += 1;
        if nodes > MAX_NODES || stack.len() > MAX_DEPTH {
            return Err(UpstreamError::TooLarge);
        }
        let node = Node {
            name: local(e.name().as_ref()),
            attrs: e
                .attributes()
                .flatten()
                .map(|a| {
                    let value = a
                        .normalized_value(XmlVersion::Implicit1_0)
                        .map_or_else(|_| a.value.to_string(), std::borrow::Cow::into_owned);
                    (local(a.key.as_ref()), value)
                })
                .collect(),
            children: Vec::new(),
        };
        if empty {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(Child::Node(node));
            }
        } else {
            stack.push(node);
        }
    }
    let root = stack.pop().filter(|_| stack.is_empty());
    root.and_then(|r| {
        r.children.into_iter().find_map(|c| match c {
            Child::Node(n) => Some(n),
            Child::Text(_) => None,
        })
    })
    .ok_or(UpstreamError::Invalid)
}

fn push(stack: &mut [Node], text: String) {
    if let Some(top) = stack.last_mut() {
        top.children.push(Child::Text(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trees_keep_text_attributes_and_entities() {
        let n =
            parse("<?xml version='1.0'?><a:feed x='1&amp;2'><t>A &lt;b&gt; &#65;</t><e/></a:feed>")
                .unwrap();
        assert_eq!(n.name, "feed");
        assert_eq!(n.attr("x"), Some("1&2"));
        assert_eq!(n.first("t").unwrap().text(), "A <b> A");
        assert!(n.first("e").is_some());
    }

    #[test]
    fn hostile_documents_are_refused() {
        assert!(parse(&"<a>".repeat(100)).is_err());
        assert!(parse("<a><b></a>").is_err());
        assert!(parse("").is_err());
        // External and custom entities are never resolved.
        let n =
            parse("<!DOCTYPE a [<!ENTITY x SYSTEM 'file:///etc/passwd'>]><a>1&x;2</a>").unwrap();
        assert_eq!(n.text(), "12");
    }
}
