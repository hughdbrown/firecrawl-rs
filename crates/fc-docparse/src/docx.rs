//! DOCX / DOCM: WordprocessingML → block model.
//!
//! Reads the main document part, heading styles from `styles.xml`, list formats from
//! `numbering.xml`, hyperlink targets from the part's relationships and Dublin Core
//! properties. Tracked deletions, field instructions, comments, headers and footers are not
//! part of the output.

use std::collections::HashMap;

use crate::archive::Archive;
use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, inlines_blank, inlines_text, render_html, render_markdown};
use crate::ooxml::{core_properties, on_off, relationships};
use crate::options::ParseOptions;
use crate::xml::{Xml, parse_xml, skip_subtree};

const FORMAT: &str = "docx";

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let depth = opts.limits.max_nesting;
    let mut archive = Archive::open(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    // The main part is named by the package relationships; the conventional path is the
    // fallback.
    let main = relationships(&mut archive, "", FORMAT, depth)?
        .into_values()
        .find(|r| r.kind.ends_with("/officeDocument"))
        .map(|r| r.path)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "word/document.xml".to_owned());
    let document = archive.read_required(&main)?;
    let styles_path = crate::archive::resolve_path(&main, "styles.xml");
    let numbering_path = crate::archive::resolve_path(&main, "numbering.xml");
    let styles = match archive.read(&styles_path)? {
        Some(xml) => heading_styles(&parse_xml(&xml, FORMAT, depth)?),
        None => HashMap::new(),
    };
    let numbering = match archive.read(&numbering_path)? {
        Some(xml) => Numbering::read(&parse_xml(&xml, FORMAT, depth)?),
        None => Numbering::default(),
    };
    let links: HashMap<String, String> = relationships(&mut archive, &main, FORMAT, depth)?
        .into_iter()
        .filter(|(_, r)| r.external)
        .map(|(id, r)| (id, r.target))
        .collect();
    let events = parse_xml(&document, FORMAT, depth)?;
    let nodes = Walker {
        styles: &styles,
        numbering: &numbering,
        links: &links,
        out: Vec::new(),
        paras: Vec::new(),
        tables: Vec::new(),
    }
    .walk(&events);
    let mut metadata = core_properties(&mut archive, FORMAT, depth)?;
    if metadata.title.is_none() {
        metadata.title = first_heading(&nodes);
    }
    let mut doc = ParsedDocument::new(DocFormat::Docx, render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

pub(crate) fn first_heading(nodes: &[Node]) -> Option<String> {
    nodes.iter().find_map(|n| match n {
        Node::Heading { level: 1, inlines } => {
            let text = inlines_text(inlines);
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    })
}

/// Style id → heading level, from style names (`heading 1`, `Title`) and outline levels.
fn heading_styles(events: &[Xml]) -> HashMap<String, u8> {
    let mut out = HashMap::new();
    let mut current: Option<String> = None;
    for event in events {
        match event {
            Xml::Start(el) if el.name() == "style" => {
                current = el.attr("styleId").map(str::to_owned);
            }
            Xml::End(name) if crate::xml::local(name) == "style" => current = None,
            Xml::Start(el) => {
                let Some(id) = &current else { continue };
                let level = match el.name() {
                    "name" => el.attr("val").and_then(heading_level_from_name),
                    "outlineLvl" => el
                        .attr("val")
                        .and_then(|v| v.parse::<u8>().ok())
                        .filter(|l| *l < 9)
                        .map(|l| l + 1),
                    _ => None,
                };
                if let Some(level) = level {
                    out.entry(id.clone()).or_insert(level);
                }
            }
            _ => {}
        }
    }
    out
}

fn heading_level_from_name(name: &str) -> Option<u8> {
    let name = name.trim().to_ascii_lowercase();
    match name.as_str() {
        "title" => Some(1),
        "subtitle" => Some(2),
        _ => {
            let rest = name.strip_prefix("heading")?.trim();
            let level: u8 = rest.parse().ok()?;
            (1..=9).contains(&level).then_some(level)
        }
    }
}

/// `numbering.xml`: whether a `(numId, ilvl)` pair is an ordered list.
#[derive(Default)]
struct Numbering {
    /// abstractNumId → ilvl → numFmt
    abstract_formats: HashMap<String, HashMap<u8, String>>,
    /// numId → abstractNumId
    nums: HashMap<String, String>,
}

impl Numbering {
    fn read(events: &[Xml]) -> Self {
        let mut numbering = Numbering::default();
        let mut abstract_id: Option<String> = None;
        let mut num_id: Option<String> = None;
        let mut level: Option<u8> = None;
        for event in events {
            match event {
                Xml::Start(el) => match el.name() {
                    "abstractNum" => abstract_id = el.attr("abstractNumId").map(str::to_owned),
                    "num" => num_id = el.attr("numId").map(str::to_owned),
                    "lvl" => level = el.attr("ilvl").and_then(|v| v.parse().ok()),
                    "numFmt" => {
                        if let (Some(a), Some(l), Some(fmt)) = (&abstract_id, level, el.attr("val"))
                        {
                            numbering
                                .abstract_formats
                                .entry(a.clone())
                                .or_default()
                                .entry(l)
                                .or_insert_with(|| fmt.to_owned());
                        }
                    }
                    "abstractNumId" => {
                        if let (Some(n), Some(a)) = (&num_id, el.attr("val")) {
                            numbering.nums.insert(n.clone(), a.to_owned());
                        }
                    }
                    _ => {}
                },
                Xml::End(name) => match crate::xml::local(name) {
                    "abstractNum" => abstract_id = None,
                    "num" => num_id = None,
                    "lvl" => level = None,
                    _ => {}
                },
                Xml::Text(_) => {}
            }
        }
        numbering
    }

    fn ordered(&self, num_id: &str, level: u8) -> bool {
        self.nums
            .get(num_id)
            .and_then(|a| self.abstract_formats.get(a))
            .and_then(|levels| levels.get(&level))
            .is_some_and(|fmt| fmt != "bullet" && fmt != "none")
    }
}

#[derive(Default)]
struct Para {
    style: Option<String>,
    num: Option<(String, u8)>,
    outline: Option<u8>,
    inlines: Vec<Inline>,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    cell: Option<String>,
    span: usize,
}

struct Walker<'a> {
    styles: &'a HashMap<String, u8>,
    numbering: &'a Numbering,
    links: &'a HashMap<String, String>,
    out: Vec<Node>,
    paras: Vec<Para>,
    tables: Vec<Table>,
}

impl Walker<'_> {
    fn walk(mut self, events: &[Xml]) -> Vec<Node> {
        let mut bold = false;
        let mut italic = false;
        let mut in_run_props = false;
        let mut in_para_props = false;
        let mut link_stack: Vec<Option<String>> = Vec::new();
        let mut i = 0;
        while i < events.len() {
            match &events[i] {
                Xml::Start(el) => match el.name() {
                    // The fallback of an alternate-content block repeats its choice; deleted
                    // runs, comments and embedded objects' data are not document text.
                    "Fallback" | "del" | "moveFrom" | "instrText" | "delText" | "pict"
                    | "object" | "docPartPr" | "sdtPr" => {
                        i = skip_subtree(events, i);
                        continue;
                    }
                    "p" => {
                        self.paras.push(Para::default());
                        bold = false;
                        italic = false;
                    }
                    "pPr" => in_para_props = true,
                    "pStyle" if in_para_props => {
                        if let Some(p) = self.paras.last_mut() {
                            p.style = el.attr("val").map(str::to_owned);
                        }
                    }
                    "numPr" if in_para_props => {
                        if let Some(p) = self.paras.last_mut() {
                            p.num = Some((String::new(), 0));
                        }
                    }
                    "numId" if in_para_props => {
                        if let Some(Some(num)) = self.paras.last_mut().map(|p| p.num.as_mut()) {
                            num.0 = el.attr("val").unwrap_or_default().to_owned();
                        }
                    }
                    "ilvl" if in_para_props => {
                        if let Some(Some(num)) = self.paras.last_mut().map(|p| p.num.as_mut()) {
                            num.1 = el.attr("val").and_then(|v| v.parse().ok()).unwrap_or(0);
                        }
                    }
                    "outlineLvl" if in_para_props => {
                        if let Some(p) = self.paras.last_mut() {
                            p.outline = el.attr("val").and_then(|v| v.parse().ok());
                        }
                    }
                    "r" => {
                        bold = false;
                        italic = false;
                    }
                    "rPr" if !in_para_props => in_run_props = true,
                    "b" if in_run_props => bold = on_off(el.attr("val")),
                    "i" if in_run_props => italic = on_off(el.attr("val")),
                    "hyperlink" => {
                        link_stack.push(
                            el.attr_q("r:id")
                                .or_else(|| el.attr("id"))
                                .and_then(|id| self.links.get(id))
                                .cloned(),
                        );
                    }
                    "t" => {
                        if let Some(Xml::Text(text)) = events.get(i + 1) {
                            self.push_text(
                                text,
                                bold,
                                italic,
                                link_stack.last().cloned().flatten(),
                            );
                        }
                    }
                    "tab" if !in_para_props => self.push_text(" ", false, false, None),
                    "br" | "cr" => {
                        // Page and column breaks are layout, not text.
                        if el.attr("type").is_none_or(|t| t == "textWrapping") {
                            self.push_text("\n", false, false, None);
                        }
                    }
                    "noBreakHyphen" => self.push_text("-", bold, italic, None),
                    "tbl" => self.tables.push(Table::default()),
                    "tr" => {
                        if let Some(t) = self.tables.last_mut() {
                            t.row = Vec::new();
                        }
                    }
                    "tc" => {
                        if let Some(t) = self.tables.last_mut() {
                            t.cell = Some(String::new());
                            t.span = 1;
                        }
                    }
                    "gridSpan" => {
                        if let Some(t) = self.tables.last_mut() {
                            t.span = el
                                .attr("val")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(1)
                                .clamp(1, 64);
                        }
                    }
                    _ => {}
                },
                Xml::End(name) => match crate::xml::local(name) {
                    "pPr" => in_para_props = false,
                    "rPr" => in_run_props = false,
                    "hyperlink" => {
                        link_stack.pop();
                    }
                    "p" => self.end_paragraph(),
                    "tc" => {
                        if let Some(t) = self.tables.last_mut()
                            && let Some(cell) = t.cell.take()
                        {
                            t.row.push(cell.trim().to_owned());
                            for _ in 1..t.span {
                                t.row.push(String::new());
                            }
                        }
                    }
                    "tr" => {
                        if let Some(t) = self.tables.last_mut() {
                            let row = std::mem::take(&mut t.row);
                            if !row.is_empty() {
                                t.rows.push(row);
                            }
                        }
                    }
                    "tbl" => self.end_table(),
                    _ => {}
                },
                Xml::Text(_) => {}
            }
            i += 1;
        }
        self.out
    }

    fn push_text(&mut self, text: &str, bold: bool, italic: bool, link: Option<String>) {
        if let Some(p) = self.paras.last_mut() {
            p.inlines.push(Inline {
                text: text.to_owned(),
                bold,
                italic,
                link,
            });
        }
    }

    fn end_paragraph(&mut self) {
        let Some(para) = self.paras.pop() else { return };
        // Inside a table cell, paragraphs become lines of the cell.
        if let Some(cell) = self.tables.last_mut().and_then(|t| t.cell.as_mut()) {
            let text = inlines_text(&para.inlines);
            let text = text.trim();
            if !text.is_empty() {
                if !cell.is_empty() {
                    cell.push('\n');
                }
                cell.push_str(text);
            }
            return;
        }
        if inlines_blank(&para.inlines) {
            return;
        }
        let style_level = para.style.as_ref().and_then(|s| {
            self.styles
                .get(s)
                .copied()
                .or_else(|| heading_level_from_name(&s.replace("Heading", "heading ")))
        });
        let level = style_level.or(para.outline.filter(|l| *l < 9).map(|l| l + 1));
        let node = if let Some(level) = level {
            Node::Heading {
                level: level.min(6),
                inlines: para.inlines,
            }
        } else if let Some((num_id, ilvl)) = para.num.filter(|(id, _)| !id.is_empty() && id != "0")
        {
            Node::ListItem {
                ordered: self.numbering.ordered(&num_id, ilvl),
                depth: ilvl,
                inlines: para.inlines,
            }
        } else {
            Node::Paragraph(para.inlines)
        };
        self.out.push(node);
    }

    fn end_table(&mut self) {
        let Some(table) = self.tables.pop() else {
            return;
        };
        if table.rows.is_empty() {
            return;
        }
        // A nested table is flattened into its parent cell, one line per row.
        if let Some(cell) = self.tables.last_mut().and_then(|t| t.cell.as_mut()) {
            for row in &table.rows {
                if !cell.is_empty() {
                    cell.push('\n');
                }
                cell.push_str(&row.join(" "));
            }
            return;
        }
        self.out.push(Node::Table(table.rows));
    }
}
