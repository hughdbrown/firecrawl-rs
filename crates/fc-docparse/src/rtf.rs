//! RTF → block model.
//!
//! A single-pass tokenizer over groups, control words and text. It tracks, per group: whether
//! the group is a skipped destination, bold/italic, and the `\uc` skip count. It reads:
//! paragraphs (`\par`), headings (`\outlinelevelN`, or a style whose stylesheet name is
//! `heading N`), list items (`\lsN` with `\ilvlN`), tables (`\intbl`, `\cell`, `\row`),
//! hyperlink fields, Unicode (`\uN`) and code-page (`\'hh`) characters, and the `\info`
//! title/author/subject/keywords. Pictures, fonts, colours, headers, footers and footnotes
//! are skipped.

use std::collections::HashMap;

use encoding_rs::Encoding;

use crate::document::{DocMetadata, ParsedDocument};
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, inlines_blank, inlines_text, render_html, render_markdown};
use crate::options::ParseOptions;

const FORMAT: &str = "rtf";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dest {
    Body,
    Skip,
    /// The `\info` group; its subgroups hold the document properties.
    Info,
    Title,
    Author,
    Subject,
    Keywords,
    StyleSheet,
    /// One style definition inside the stylesheet; its text is the style name.
    Style,
    FieldInstruction,
}

#[derive(Clone)]
struct Group {
    dest: Dest,
    bold: bool,
    italic: bool,
    uc: usize,
    link: Option<String>,
    /// Style number declared in this group (`\sN`), for stylesheet entries.
    style: Option<i32>,
}

#[derive(Default)]
struct ParaState {
    inlines: Vec<Inline>,
    in_table: bool,
    outline: Option<u8>,
    style: Option<i32>,
    list: bool,
    list_level: u8,
}

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    if !bytes.starts_with(b"{\\rtf") {
        return Err(ParseError::malformed(FORMAT, "missing the {\\rtf header"));
    }
    let mut reader = Reader::new(bytes, opts);
    reader.run()?;
    reader.end_paragraph();
    reader.flush_table();
    let mut metadata = reader.metadata;
    if metadata.title.is_none() {
        metadata.title = crate::docx::first_heading(&reader.nodes);
    }
    let mut doc = ParsedDocument::new(DocFormat::Rtf, render_markdown(&reader.nodes));
    doc.html = Some(render_html(&reader.nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
    opts: &'a ParseOptions,
    encoding: &'static Encoding,
    stack: Vec<Group>,
    group: Group,
    /// Code-page bytes not yet decoded (`\'hh` runs and raw high bytes).
    pending: Vec<u8>,
    /// Characters still to skip after a `\uN`.
    skip: usize,
    para: ParaState,
    nodes: Vec<Node>,
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    heading_styles: HashMap<i32, u8>,
    style_name: String,
    field_instruction: String,
    /// Link target of the field whose result is being read.
    field_link: Option<String>,
    metadata: DocMetadata,
    info: String,
}

impl<'a> Reader<'a> {
    fn new(src: &'a [u8], opts: &'a ParseOptions) -> Self {
        Self {
            src,
            pos: 0,
            opts,
            encoding: encoding_rs::WINDOWS_1252,
            stack: Vec::new(),
            group: Group {
                dest: Dest::Body,
                bold: false,
                italic: false,
                uc: 1,
                link: None,
                style: None,
            },
            pending: Vec::new(),
            skip: 0,
            para: ParaState::default(),
            nodes: Vec::new(),
            rows: Vec::new(),
            row: Vec::new(),
            heading_styles: HashMap::new(),
            style_name: String::new(),
            field_instruction: String::new(),
            field_link: None,
            metadata: DocMetadata::default(),
            info: String::new(),
        }
    }

    fn run(&mut self) -> Result<(), ParseError> {
        let mut steps = 0u64;
        while let Some(&byte) = self.src.get(self.pos) {
            steps += 1;
            if steps.is_multiple_of(65_536) {
                self.opts.cancel.check()?;
            }
            match byte {
                b'{' => {
                    self.pos += 1;
                    self.flush_pending();
                    if self.stack.len() as u64 >= self.opts.limits.max_nesting {
                        return Err(ParseError::LimitExceeded {
                            what: "RTF group nesting depth",
                            limit: self.opts.limits.max_nesting,
                        });
                    }
                    self.stack.push(self.group.clone());
                    self.group.style = None;
                    if self.group.dest == Dest::StyleSheet {
                        self.group.dest = Dest::Style;
                        self.style_name.clear();
                    }
                }
                b'}' => {
                    self.pos += 1;
                    self.flush_pending();
                    self.close_group();
                }
                b'\\' => {
                    self.pos += 1;
                    self.control()?;
                }
                b'\r' | b'\n' => self.pos += 1,
                _ => {
                    self.pos += 1;
                    if self.skip > 0 {
                        self.skip -= 1;
                    } else if byte < 0x80 {
                        self.flush_pending();
                        self.text(char::from(byte).encode_utf8(&mut [0; 4]));
                    } else {
                        self.pending.push(byte);
                    }
                }
            }
        }
        self.flush_pending();
        Ok(())
    }

    fn close_group(&mut self) {
        let closing = self.group.dest;
        let Some(parent) = self.stack.pop() else {
            return;
        };
        match closing {
            Dest::Style if parent.dest == Dest::StyleSheet => {
                let name = self
                    .style_name
                    .trim()
                    .trim_end_matches(';')
                    .trim()
                    .to_ascii_lowercase();
                // The default paragraph style may omit `\s0`.
                if let Some(level) = name
                    .strip_prefix("heading")
                    .and_then(|rest| rest.trim().parse::<u8>().ok())
                    .filter(|l| (1..=9).contains(l))
                    && let Some(style) = self.group.style
                {
                    self.heading_styles.insert(style, level);
                }
            }
            Dest::Title | Dest::Author | Dest::Subject | Dest::Keywords
                if parent.dest != closing =>
            {
                let value = std::mem::take(&mut self.info);
                let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
                let value = (!value.is_empty()).then_some(value);
                match closing {
                    Dest::Title => self.metadata.title = value,
                    Dest::Author => self.metadata.author = value,
                    Dest::Subject => self.metadata.description = value,
                    _ => self.metadata.keywords = value,
                }
            }
            Dest::FieldInstruction if parent.dest != Dest::FieldInstruction => {
                let instruction = std::mem::take(&mut self.field_instruction);
                self.field_link = hyperlink_target(&instruction);
            }
            _ => {}
        }
        self.group = parent;
    }

    /// Handle what follows a backslash.
    fn control(&mut self) -> Result<(), ParseError> {
        let Some(&first) = self.src.get(self.pos) else {
            return Ok(());
        };
        if !first.is_ascii_alphabetic() {
            self.pos += 1;
            return self.control_symbol(first);
        }
        let start = self.pos;
        while self.src.get(self.pos).is_some_and(u8::is_ascii_alphabetic) {
            self.pos += 1;
        }
        let word = std::str::from_utf8(&self.src[start..self.pos]).unwrap_or_default();
        let num_start = self.pos;
        if self.src.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        let param: Option<i32> = std::str::from_utf8(&self.src[num_start..self.pos])
            .ok()
            .filter(|s| !s.is_empty() && *s != "-")
            .and_then(|s| s.parse().ok());
        // One space after a control word is its delimiter, not text.
        if self.src.get(self.pos) == Some(&b' ') {
            self.pos += 1;
        }
        if word == "bin" {
            // Raw binary follows; skip it without interpreting.
            let n = usize::try_from(param.unwrap_or(0)).unwrap_or(0);
            self.pos = self.pos.saturating_add(n).min(self.src.len());
            return Ok(());
        }
        if self.skip > 0 && word != "u" {
            // A control word counts as one skipped character of a \u fallback.
            self.skip -= 1;
            return Ok(());
        }
        self.flush_pending();
        self.control_word(word, param);
        Ok(())
    }

    fn control_symbol(&mut self, symbol: u8) -> Result<(), ParseError> {
        match symbol {
            b'\'' => {
                let hex = self
                    .src
                    .get(self.pos..self.pos + 2)
                    .and_then(|h| std::str::from_utf8(h).ok());
                if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    self.pos += 2;
                    if self.skip > 0 {
                        self.skip -= 1;
                    } else {
                        self.pending.push(byte);
                    }
                }
            }
            b'*' => {
                // `{\*\dest ...}`: an optional destination. Known ones are picked up by their
                // control word; mark the group skippable until then.
                self.flush_pending();
                self.group.dest = match self.group.dest {
                    Dest::Body => Dest::Skip,
                    other => other,
                };
            }
            b'~' => self.text_flushed("\u{a0}"),
            b'_' => self.text_flushed("-"),
            b'-' => self.flush_pending(),
            b'{' | b'}' | b'\\' => self.text_flushed(char::from(symbol).encode_utf8(&mut [0; 4])),
            b'\r' | b'\n' => {
                self.flush_pending();
                self.control_word("par", None);
            }
            _ => self.flush_pending(),
        }
        Ok(())
    }

    fn text_flushed(&mut self, text: &str) {
        self.flush_pending();
        if self.skip > 0 {
            self.skip -= 1;
        } else {
            self.text(text);
        }
    }

    fn control_word(&mut self, word: &str, param: Option<i32>) {
        let on = param != Some(0);
        match word {
            // Destinations that carry no body text.
            "fonttbl" | "colortbl" | "pict" | "header" | "headerl" | "headerr" | "headerf"
            | "footer" | "footerl" | "footerr" | "footerf" | "footnote" | "object" | "listtext"
            | "pntext" | "pntxta" | "pntxtb" | "themedata" | "datastore" | "latentstyles"
            | "generator" | "xmlnstbl" | "listtable" | "listoverridetable" | "revtbl"
            | "rsidtbl" | "filetbl" | "bkmkstart" | "bkmkend" | "annotation" | "atnid"
            | "atnauthor" | "comment" | "operator" | "company" | "manager" | "category"
            | "doccomm" | "hlinkbase" | "userprops" | "nonshppict" | "shpinst" | "panose"
            | "falt" | "mmathPr" | "template" | "passwordhash" | "private" => {
                self.group.dest = Dest::Skip;
            }
            "stylesheet" => self.group.dest = Dest::StyleSheet,
            "info" => self.group.dest = Dest::Info,
            "title" if self.in_info() => self.group.dest = Dest::Title,
            "author" if self.in_info() => self.group.dest = Dest::Author,
            "subject" if self.in_info() => self.group.dest = Dest::Subject,
            "keywords" if self.in_info() => self.group.dest = Dest::Keywords,
            "fldinst" => self.group.dest = Dest::FieldInstruction,
            "fldrslt" => {
                self.group.dest = Dest::Body;
                self.group.link = self.field_link.take();
            }
            "field" => self.field_link = None,
            "ansicpg" => {
                if let Some(cp) = param
                    && let Some(encoding) = Encoding::for_label(format!("windows-{cp}").as_bytes())
                        .or_else(|| Encoding::for_label(format!("cp{cp}").as_bytes()))
                {
                    self.encoding = encoding;
                }
            }
            "uc" => self.group.uc = usize::try_from(param.unwrap_or(1)).unwrap_or(1).min(16),
            "u" => {
                if let Some(code) = param {
                    // Negative values are 16-bit two's complement.
                    let unit = (code as i64).rem_euclid(65_536) as u32;
                    let c = char::from_u32(unit).unwrap_or('\u{fffd}');
                    self.text(c.encode_utf8(&mut [0; 4]));
                    self.skip = self.group.uc;
                }
            }
            "par" => self.end_paragraph(),
            "sect" | "page" => self.end_paragraph(),
            "line" => self.text("\n"),
            "tab" => self.text(" "),
            "cell" | "nestcell" => self.end_cell(),
            "row" | "nestrow" => self.end_row(),
            "pard" => {
                self.para.in_table = false;
                self.para.outline = None;
                self.para.style = None;
                self.para.list = false;
                self.para.list_level = 0;
            }
            "plain" => {
                self.group.bold = false;
                self.group.italic = false;
            }
            "intbl" => self.para.in_table = true,
            "outlinelevel" => {
                self.para.outline = param.and_then(|l| u8::try_from(l).ok()).filter(|l| *l < 9);
            }
            "s" => match self.group.dest {
                Dest::Style | Dest::StyleSheet => self.group.style = param,
                _ => self.para.style = param,
            },
            "ls" => self.para.list = param.is_some_and(|l| l > 0),
            "ilvl" => {
                self.para.list_level = param.and_then(|l| u8::try_from(l).ok()).unwrap_or(0).min(8);
            }
            "b" => self.group.bold = on,
            "i" => self.group.italic = on,
            "emdash" => self.text("\u{2014}"),
            "endash" => self.text("\u{2013}"),
            "bullet" => self.text("\u{2022}"),
            "lquote" => self.text("\u{2018}"),
            "rquote" => self.text("\u{2019}"),
            "ldblquote" => self.text("\u{201c}"),
            "rdblquote" => self.text("\u{201d}"),
            "emspace" | "enspace" | "qmspace" => self.text(" "),
            _ => {}
        }
    }

    fn in_info(&self) -> bool {
        self.stack.last().is_some_and(|g| g.dest == Dest::Info)
    }

    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.pending);
        let text = self
            .encoding
            .decode_without_bom_handling(&bytes)
            .0
            .into_owned();
        self.text(&text);
    }

    fn text(&mut self, text: &str) {
        match self.group.dest {
            Dest::Body => self.para.inlines.push(Inline {
                text: text.to_owned(),
                bold: self.group.bold,
                italic: self.group.italic,
                link: self.group.link.clone(),
            }),
            Dest::Title | Dest::Author | Dest::Subject | Dest::Keywords => self.info.push_str(text),
            Dest::Style => self.style_name.push_str(text),
            Dest::FieldInstruction => self.field_instruction.push_str(text),
            Dest::Skip | Dest::Info | Dest::StyleSheet => {}
        }
    }

    fn end_paragraph(&mut self) {
        self.flush_pending();
        let inlines = std::mem::take(&mut self.para.inlines);
        if self.para.in_table {
            // A paragraph break inside a cell: keep the text, add a line break.
            self.para.inlines = inlines;
            if !inlines_blank(&self.para.inlines) {
                self.para.inlines.push(Inline::plain("\n"));
            }
            return;
        }
        self.flush_table();
        if inlines_blank(&inlines) {
            return;
        }
        let level = self.para.outline.map(|l| l + 1).or_else(|| {
            self.para
                .style
                .and_then(|s| self.heading_styles.get(&s).copied())
        });
        self.nodes.push(match level {
            Some(level) => Node::Heading {
                level: level.min(6),
                inlines,
            },
            None if self.para.list => Node::ListItem {
                ordered: false,
                depth: self.para.list_level,
                inlines,
            },
            None => Node::Paragraph(inlines),
        });
    }

    fn end_cell(&mut self) {
        self.flush_pending();
        let inlines = std::mem::take(&mut self.para.inlines);
        self.row.push(inlines_text(&inlines).trim().to_owned());
        self.para.in_table = true;
    }

    fn end_row(&mut self) {
        self.para.inlines.clear();
        let row = std::mem::take(&mut self.row);
        if !row.is_empty() {
            self.rows.push(row);
        }
    }

    fn flush_table(&mut self) {
        if !self.row.is_empty() {
            let row = std::mem::take(&mut self.row);
            self.rows.push(row);
        }
        if !self.rows.is_empty() {
            self.nodes.push(Node::Table(std::mem::take(&mut self.rows)));
        }
    }
}

/// The URL of a `HYPERLINK "url"` field instruction.
fn hyperlink_target(instruction: &str) -> Option<String> {
    let rest = instruction.trim().strip_prefix("HYPERLINK")?.trim();
    // Skip switches such as `\l` (which make it an in-document link).
    if rest.starts_with('\\') {
        return None;
    }
    let url = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split_whitespace().next()?,
    };
    (!url.is_empty()).then(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(rtf: &str) -> String {
        parse(rtf.as_bytes(), &ParseOptions::default())
            .unwrap()
            .markdown
    }

    #[test]
    fn paragraphs_formatting_and_escapes() {
        let out = md(
            r"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Arial;}}{\colortbl;\red0;}
\pard Plain {\b bold} and {\i italic}\par
caf\'e9 \u8364?5 \{braces\} \emdash  dash\par}",
        );
        assert_eq!(
            out,
            "Plain **bold** and *italic*\n\ncafé €5 {braces} — dash"
        );
    }

    #[test]
    fn headings_lists_tables_links_and_info() {
        let doc = parse(
            br#"{\rtf1\ansi{\stylesheet{\s0 Normal;}{\s1 heading 1;}{\s2 heading 2;}}
{\info{\title The Title}{\author A. Writer}{\keywords k1, k2}}
\pard\s1 Chapter\par
\pard\outlinelevel1 Section\par
\pard{\listtext\tab 1.}\ls1\ilvl0 First item\par
\pard{\listtext\tab 2.}\ls1\ilvl1 Nested item\par
\pard See {\field{\*\fldinst HYPERLINK "https://example.test/x"}{\fldrslt the site}}.\par
\trowd\cellx1000\cellx2000\pard\intbl Name\cell Qty\cell\row
\trowd\cellx1000\cellx2000\pard\intbl Apple\cell 3\cell\row
\pard After\par}"#,
            &ParseOptions::default(),
        )
        .unwrap();
        assert_eq!(
            doc.markdown,
            "# Chapter\n\n## Section\n\n- First item\n  - Nested item\n\n\
             See [the site](https://example.test/x).\n\n\
             | Name | Qty |\n| --- | --- |\n| Apple | 3 |\n\nAfter"
        );
        assert_eq!(doc.metadata.title.as_deref(), Some("The Title"));
        assert_eq!(doc.metadata.author.as_deref(), Some("A. Writer"));
        assert_eq!(doc.metadata.keywords.as_deref(), Some("k1, k2"));
    }

    #[test]
    fn nesting_is_bounded_and_garbage_rejected() {
        let mut opts = ParseOptions::default();
        opts.limits.max_nesting = 8;
        let deep = format!("{{\\rtf1 {}", "{".repeat(20));
        assert!(matches!(
            parse(deep.as_bytes(), &opts),
            Err(ParseError::LimitExceeded { .. })
        ));
        assert!(parse(b"not rtf", &opts).is_err());
        // Unbalanced closers and a truncated control word are tolerated.
        assert_eq!(md(r"{\rtf1 ok}}}}\par"), "ok");
    }
}
