//! OpenDocument text (ODT), presentation (ODP) and spreadsheet (ODS): `content.xml` → block
//! model.
//!
//! One walker handles all three because they share the text and table vocabularies: headings
//! (`text:h`), paragraphs, lists, tables, spans whose automatic style is bold/italic, links.
//! ODP adds one section per `draw:page`; ODS is tables only, one section per sheet. Repeated
//! cells and rows (`number-columns-repeated`) are expanded only up to the cell budget, so a
//! sheet "filled" to the grid limit costs nothing.

use std::collections::{HashMap, HashSet};

use crate::archive::Archive;
use crate::document::{DocMetadata, ParsedDocument};
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, inlines_blank, inlines_text, render_html, render_markdown};
use crate::options::ParseOptions;
use crate::xml::{Xml, local, parse_xml, skip_subtree, subtree_text};

pub(crate) fn parse(
    bytes: &[u8],
    format: DocFormat,
    opts: &ParseOptions,
) -> Result<ParsedDocument, ParseError> {
    let name = format.name();
    let depth = opts.limits.max_nesting;
    let mut archive = Archive::open(bytes, name, &opts.limits, &opts.cancel)?;
    if let Some(manifest) = archive.read("META-INF/manifest.xml")?
        && String::from_utf8_lossy(&manifest).contains("encryption-data")
    {
        return Err(ParseError::Encrypted { format: name });
    }
    let content = archive.read_required("content.xml")?;
    let events = parse_xml(&content, name, depth)?;
    let styles = Styles::read(&events);
    let mut walker = Walker {
        styles: &styles,
        format,
        out: Vec::new(),
        cells_left: opts.limits.max_cells,
        cell_limit: opts.limits.max_cells,
    };
    walker.walk(&events)?;
    let nodes = walker.out;
    let mut metadata = match archive.read("meta.xml")? {
        Some(xml) => read_meta(&xml, name, depth),
        None => DocMetadata::default(),
    };
    if metadata.title.is_none() && format == DocFormat::Odt {
        metadata.title = crate::docx::first_heading(&nodes);
    }
    let mut doc = ParsedDocument::new(format, render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

fn read_meta(xml: &[u8], format: &'static str, depth: u64) -> DocMetadata {
    let mut meta = DocMetadata::default();
    let Ok(events) = parse_xml(xml, format, depth) else {
        return meta;
    };
    let mut keywords: Vec<String> = Vec::new();
    for (i, event) in events.iter().enumerate() {
        let Xml::Start(el) = event else { continue };
        let value = || {
            let text = subtree_text(&events, i);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        match el.name() {
            "title" => meta.title = value(),
            "initial-creator" => meta.author = value(),
            "creator" if meta.author.is_none() => meta.author = value(),
            "subject" | "description" if meta.description.is_none() => meta.description = value(),
            "keyword" => keywords.extend(value()),
            "language" => meta.language = value(),
            "creation-date" => meta.created = value(),
            "date" => meta.modified = value(),
            _ => {}
        }
    }
    if !keywords.is_empty() {
        meta.keywords = Some(keywords.join(", "));
    }
    meta
}

/// What the automatic styles say about text spans and lists.
#[derive(Default)]
struct Styles {
    bold: HashSet<String>,
    italic: HashSet<String>,
    /// List style name → levels (1-based) that are numbered.
    numbered: HashMap<String, HashSet<u8>>,
}

impl Styles {
    fn read(events: &[Xml]) -> Self {
        let mut styles = Styles::default();
        let mut style: Option<String> = None;
        let mut list_style: Option<String> = None;
        for event in events {
            match event {
                Xml::Start(el) => match el.name() {
                    "style" => style = el.attr("name").map(str::to_owned),
                    "text-properties" => {
                        if let Some(name) = &style {
                            if el.attr("font-weight").is_some_and(|w| {
                                w == "bold" || w.parse::<u32>().is_ok_and(|n| n >= 600)
                            }) {
                                styles.bold.insert(name.clone());
                            }
                            if el
                                .attr("font-style")
                                .is_some_and(|s| s == "italic" || s == "oblique")
                            {
                                styles.italic.insert(name.clone());
                            }
                        }
                    }
                    "list-style" => list_style = el.attr("name").map(str::to_owned),
                    "list-level-style-number" => {
                        if let (Some(name), Some(level)) =
                            (&list_style, el.attr("level").and_then(|l| l.parse().ok()))
                        {
                            styles
                                .numbered
                                .entry(name.clone())
                                .or_default()
                                .insert(level);
                        }
                    }
                    _ => {}
                },
                Xml::End(name) => match local(name) {
                    "style" => style = None,
                    "list-style" => list_style = None,
                    _ => {}
                },
                Xml::Text(_) => {}
            }
        }
        styles
    }
}

enum Block {
    Heading(u8),
    Paragraph,
}

struct Para {
    block: Block,
    inlines: Vec<Inline>,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    row_repeat: u64,
    cell: Option<String>,
    cell_repeat: u64,
}

struct Walker<'a> {
    styles: &'a Styles,
    format: DocFormat,
    out: Vec<Node>,
    cells_left: u64,
    cell_limit: u64,
}

impl Walker<'_> {
    fn take_cells(&mut self, n: u64) -> Result<(), ParseError> {
        if n > self.cells_left {
            return Err(ParseError::LimitExceeded {
                what: "spreadsheet cells",
                limit: self.cell_limit,
            });
        }
        self.cells_left -= n;
        Ok(())
    }

    fn walk(&mut self, events: &[Xml]) -> Result<(), ParseError> {
        let mut paras: Vec<Para> = Vec::new();
        let mut tables: Vec<Table> = Vec::new();
        // Open lists: (style name, ordered).
        let mut lists: Vec<(Option<String>, bool)> = Vec::new();
        // Formatting of open spans and links.
        let mut spans: Vec<(bool, bool)> = Vec::new();
        let mut links: Vec<Option<String>> = Vec::new();
        // ODP: the presentation class of the open frame.
        let mut frame_class: Option<String> = None;
        let mut in_body = false;
        let mut i = 0;
        while i < events.len() {
            match &events[i] {
                Xml::Start(el) => {
                    let name = el.name();
                    if !in_body {
                        in_body = name == "body";
                        i += 1;
                        continue;
                    }
                    match name {
                        // Not document text: review comments, change history, footnote
                        // bodies, form controls, slide notes and embedded objects.
                        "annotation"
                        | "tracked-changes"
                        | "note"
                        | "forms"
                        | "notes"
                        | "object"
                        | "plugin"
                        | "table-header-rows-placeholder" => {
                            i = skip_subtree(events, i);
                            continue;
                        }
                        "page" => {
                            let title = el
                                .attr_q("draw:name")
                                .map(str::to_owned)
                                .unwrap_or_else(|| "Slide".to_owned());
                            self.out.push(Node::heading(2, title));
                        }
                        "frame" => {
                            frame_class = el.attr_q("presentation:class").map(str::to_owned);
                        }
                        "h" => {
                            let level = el
                                .attr("outline-level")
                                .and_then(|l| l.parse::<u8>().ok())
                                .unwrap_or(1)
                                .clamp(1, 6);
                            paras.push(Para {
                                block: Block::Heading(level),
                                inlines: Vec::new(),
                            });
                        }
                        "p" => paras.push(Para {
                            block: Block::Paragraph,
                            inlines: Vec::new(),
                        }),
                        "list" => {
                            let style = el
                                .attr("style-name")
                                .map(str::to_owned)
                                .or_else(|| lists.last().and_then(|(s, _)| s.clone()));
                            let level = u8::try_from(lists.len() + 1).unwrap_or(u8::MAX);
                            let ordered = style
                                .as_ref()
                                .and_then(|s| self.styles.numbered.get(s))
                                .is_some_and(|levels| levels.contains(&level));
                            lists.push((style, ordered));
                        }
                        "span" => {
                            let style = el.attr("style-name").unwrap_or_default();
                            let (b, i_) = spans.last().copied().unwrap_or((false, false));
                            spans.push((
                                b || self.styles.bold.contains(style),
                                i_ || self.styles.italic.contains(style),
                            ));
                        }
                        "a" => links.push(el.attr_q("xlink:href").map(str::to_owned)),
                        "s" => {
                            let n = el
                                .attr("c")
                                .and_then(|c| c.parse::<usize>().ok())
                                .unwrap_or(1)
                                .min(64);
                            if let Some(p) = paras.last_mut() {
                                p.inlines.push(Inline::plain(" ".repeat(n)));
                            }
                        }
                        "tab" => {
                            if let Some(p) = paras.last_mut() {
                                p.inlines.push(Inline::plain(" "));
                            }
                        }
                        "line-break" => {
                            if let Some(p) = paras.last_mut() {
                                p.inlines.push(Inline::plain("\n"));
                            }
                        }
                        "table" => {
                            if self.format == DocFormat::Ods && tables.is_empty() {
                                let title = el.attr_q("table:name").unwrap_or("Sheet").to_owned();
                                self.out.push(Node::heading(2, title));
                            }
                            tables.push(Table::default());
                        }
                        "table-row" => {
                            if let Some(t) = tables.last_mut() {
                                t.row = Vec::new();
                                t.row_repeat = repeat(el.attr("number-rows-repeated"));
                            }
                        }
                        "table-cell" | "covered-table-cell" => {
                            if let Some(t) = tables.last_mut() {
                                t.cell = Some(String::new());
                                t.cell_repeat = repeat(el.attr("number-columns-repeated"));
                            }
                        }
                        _ => {}
                    }
                }
                Xml::Text(text) => {
                    if let Some(p) = paras.last_mut() {
                        let (bold, italic) = spans.last().copied().unwrap_or((false, false));
                        p.inlines.push(Inline {
                            text: text.clone(),
                            bold,
                            italic,
                            link: links.last().cloned().flatten(),
                        });
                    }
                }
                Xml::End(name) => match local(name) {
                    "span" => {
                        spans.pop();
                    }
                    "a" => {
                        links.pop();
                    }
                    "list" => {
                        lists.pop();
                    }
                    "frame" => frame_class = None,
                    "h" | "p" => {
                        let Some(para) = paras.pop() else {
                            i += 1;
                            continue;
                        };
                        if let Some(cell) = tables.last_mut().and_then(|t| t.cell.as_mut()) {
                            let text = inlines_text(&para.inlines);
                            if !text.trim().is_empty() {
                                if !cell.is_empty() {
                                    cell.push('\n');
                                }
                                cell.push_str(text.trim());
                            }
                        } else if !inlines_blank(&para.inlines) {
                            let node = match para.block {
                                Block::Heading(level) => Node::Heading {
                                    level,
                                    inlines: para.inlines,
                                },
                                Block::Paragraph if frame_class.as_deref() == Some("title") => {
                                    // The slide title replaces the placeholder heading the
                                    // `draw:page` start pushed.
                                    self.replace_slide_heading(inlines_text(&para.inlines));
                                    i += 1;
                                    continue;
                                }
                                Block::Paragraph => match lists.last() {
                                    Some((_, ordered)) => Node::ListItem {
                                        ordered: *ordered,
                                        depth: u8::try_from(lists.len() - 1).unwrap_or(8).min(8),
                                        inlines: para.inlines,
                                    },
                                    None => Node::Paragraph(para.inlines),
                                },
                            };
                            self.out.push(node);
                        }
                    }
                    "table-cell" | "covered-table-cell" => {
                        if let Some(t) = tables.last_mut()
                            && let Some(cell) = t.cell.take()
                        {
                            let repeat = t.cell_repeat;
                            if cell.is_empty() {
                                // Trailing empty repeats are dropped at the row end, so only
                                // remember how many there were.
                                let n = usize::try_from(repeat).unwrap_or(usize::MAX);
                                t.row.push(format!("\u{0}{n}"));
                            } else {
                                let n = repeat.min(1024);
                                for _ in 0..n {
                                    t.row.push(cell.clone());
                                }
                            }
                        }
                    }
                    "table-row" => {
                        if let Some(t) = tables.last_mut() {
                            let mut row = std::mem::take(&mut t.row);
                            // Drop trailing empty runs, then expand the inner ones.
                            while row.last().is_some_and(|c| c.starts_with('\u{0}')) {
                                row.pop();
                            }
                            let mut expanded: Vec<String> = Vec::new();
                            for cell in row {
                                match cell.strip_prefix('\u{0}') {
                                    Some(n) => {
                                        let n = n.parse::<u64>().unwrap_or(1);
                                        self.take_cells(n)?;
                                        expanded.extend((0..n).map(|_| String::new()));
                                    }
                                    None => {
                                        self.take_cells(1)?;
                                        expanded.push(cell);
                                    }
                                }
                            }
                            let repeat = t.row_repeat;
                            let t = tables.last_mut();
                            if let Some(t) = t {
                                if expanded.is_empty() {
                                    // Empty rows matter only between non-empty ones.
                                    t.rows.push(Vec::new());
                                } else {
                                    let n = repeat.min(1024);
                                    self.cells_left = self.cells_left.saturating_sub(
                                        (n - 1).saturating_mul(expanded.len() as u64),
                                    );
                                    for _ in 0..n {
                                        t.rows.push(expanded.clone());
                                    }
                                }
                            }
                        }
                    }
                    "table" => {
                        if let Some(table) = tables.pop() {
                            let rows = finish_rows(table.rows);
                            if let Some(cell) = tables.last_mut().and_then(|t| t.cell.as_mut()) {
                                for row in &rows {
                                    if !cell.is_empty() {
                                        cell.push('\n');
                                    }
                                    cell.push_str(&row.join(" "));
                                }
                            } else if !rows.is_empty() {
                                self.out.push(Node::Table(rows));
                            } else if self.format == DocFormat::Ods {
                                self.out.push(Node::Paragraph(vec![Inline {
                                    text: "(empty sheet)".into(),
                                    italic: true,
                                    ..Inline::default()
                                }]));
                            }
                        }
                    }
                    _ => {}
                },
            }
            i += 1;
        }
        Ok(())
    }

    fn replace_slide_heading(&mut self, title: String) {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(Node::Heading { inlines, .. }) = self
            .out
            .iter_mut()
            .rev()
            .find(|n| matches!(n, Node::Heading { level: 2, .. }))
        {
            *inlines = vec![Inline::plain(title)];
        } else {
            self.out.push(Node::heading(2, title));
        }
    }
}

fn repeat(attr: Option<&str>) -> u64 {
    attr.and_then(|v| v.parse::<u64>().ok()).unwrap_or(1).max(1)
}

/// Drop trailing empty rows (and the markers that stand for runs of them) and turn inner
/// empty-row runs into single blank rows.
fn finish_rows(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    let is_blank = |r: &Vec<String>| r.is_empty() || r.iter().all(|c| c.starts_with('\u{0}'));
    while rows.last().is_some_and(is_blank) {
        rows.pop();
    }
    let mut out: Vec<Vec<String>> = Vec::new();
    for row in rows {
        if is_blank(&row) {
            if out.last().is_some_and(Vec::is_empty) {
                continue;
            }
            out.push(Vec::new());
        } else {
            out.push(row);
        }
    }
    // Columns left of the first used one are padding, as in the other spreadsheet readers.
    let lead = out
        .iter()
        .filter(|r| !r.is_empty())
        .map(|r| r.iter().take_while(|c| c.trim().is_empty()).count())
        .min()
        .unwrap_or(0);
    if lead > 0 {
        for row in &mut out {
            row.drain(..lead.min(row.len()));
        }
    }
    out
}
