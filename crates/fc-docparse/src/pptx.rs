//! PPTX / PPTM: PresentationML → block model, one section per slide.
//!
//! Slides are read in presentation order. A slide's title placeholder becomes its heading;
//! body placeholders become (nested) list items; other text boxes become paragraphs; DrawingML
//! tables become tables; speaker notes follow under a bold "Notes:" label.

use crate::archive::Archive;
use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, inlines_blank, inlines_text, render_html, render_markdown};
use crate::ooxml::{core_properties, on_off, relationships};
use crate::options::ParseOptions;
use crate::xml::{Xml, local, parse_xml, skip_subtree};

const FORMAT: &str = "pptx";

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let depth = opts.limits.max_nesting;
    let mut archive = Archive::open(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    let main = relationships(&mut archive, "", FORMAT, depth)?
        .into_values()
        .find(|r| r.kind.ends_with("/officeDocument"))
        .map(|r| r.path)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "ppt/presentation.xml".to_owned());
    let presentation = parse_xml(&archive.read_required(&main)?, FORMAT, depth)?;
    let rels = relationships(&mut archive, &main, FORMAT, depth)?;
    // Slide order is the order of `sldId` elements, each naming a relationship.
    let mut slide_paths: Vec<String> = presentation
        .iter()
        .filter_map(|e| match e {
            Xml::Start(el) if el.name() == "sldId" => el.attr_q("r:id").or_else(|| el.attr("id")),
            _ => None,
        })
        .filter_map(|id| rels.get(id))
        .filter(|r| !r.external)
        .map(|r| r.path.clone())
        .collect();
    if slide_paths.is_empty() {
        // No usable slide list: fall back to the conventional part names, in numeric order.
        let mut numbered: Vec<(u32, String)> = archive
            .names()
            .into_iter()
            .filter_map(|name| {
                let n = name
                    .strip_prefix("ppt/slides/slide")?
                    .strip_suffix(".xml")?
                    .parse()
                    .ok()?;
                Some((n, name))
            })
            .collect();
        numbered.sort();
        slide_paths = numbered.into_iter().map(|(_, name)| name).collect();
    }

    let mut nodes = Vec::new();
    for (index, path) in slide_paths.iter().enumerate() {
        opts.cancel.check()?;
        let Some(xml) = archive.read(path)? else {
            continue;
        };
        let slide = read_slide(&parse_xml(&xml, FORMAT, depth)?, false);
        let title = slide
            .title
            .unwrap_or_else(|| format!("Slide {}", index + 1));
        nodes.push(Node::heading(2, title));
        nodes.extend(slide.body);
        let notes = relationships(&mut archive, path, FORMAT, depth)?
            .into_values()
            .find(|r| r.kind.ends_with("/notesSlide") && !r.external)
            .map(|r| r.path);
        if let Some(notes_path) = notes
            && let Some(xml) = archive.read(&notes_path)?
        {
            let notes = read_slide(&parse_xml(&xml, FORMAT, depth)?, true);
            if !notes.body.is_empty() {
                nodes.push(Node::Paragraph(vec![Inline {
                    text: "Notes:".into(),
                    bold: true,
                    ..Inline::default()
                }]));
                nodes.extend(notes.body);
            }
        }
    }
    let mut metadata = core_properties(&mut archive, FORMAT, depth)?;
    if metadata.title.is_none() {
        metadata.title = nodes.iter().find_map(|n| match n {
            Node::Heading { inlines, .. } => Some(inlines_text(inlines)),
            _ => None,
        });
    }
    let mut doc = ParsedDocument::new(DocFormat::Pptx, render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

struct Slide {
    title: Option<String>,
    body: Vec<Node>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placeholder {
    None,
    Title,
    Body,
    /// Slide number, date, footer, and (on notes pages) the slide image: not content.
    Furniture,
}

fn read_slide(events: &[Xml], notes: bool) -> Slide {
    let mut slide = Slide {
        title: None,
        body: Vec::new(),
    };
    let mut placeholder = Placeholder::None;
    let mut para: Option<(u8, Vec<Inline>)> = None;
    let mut bold = false;
    let mut italic = false;
    let mut title_parts: Vec<String> = Vec::new();
    // Table state: rows → cells; a cell collects the text of its paragraphs.
    let mut table: Option<Vec<Vec<String>>> = None;
    let mut cell: Option<String> = None;
    let mut i = 0;
    while i < events.len() {
        match &events[i] {
            Xml::Start(el) => match el.name() {
                "Fallback" => {
                    i = skip_subtree(events, i);
                    continue;
                }
                "sp" | "graphicFrame" => placeholder = Placeholder::None,
                "ph" => {
                    placeholder = match el.attr("type") {
                        Some("title" | "ctrTitle") => Placeholder::Title,
                        Some("sldNum" | "dt" | "ftr" | "hdr" | "sldImg") => Placeholder::Furniture,
                        // On a notes page only the notes body is content.
                        Some("body" | "subTitle" | "obj") | None => Placeholder::Body,
                        Some(_) => Placeholder::Body,
                    };
                }
                "tbl" => table = Some(Vec::new()),
                "tr" => {
                    if let Some(t) = table.as_mut() {
                        t.push(Vec::new());
                    }
                }
                "tc" => cell = Some(String::new()),
                "p" => {
                    para = Some((0, Vec::new()));
                    bold = false;
                    italic = false;
                }
                "pPr" => {
                    if let Some((level, _)) = para.as_mut() {
                        *level = el.attr("lvl").and_then(|v| v.parse().ok()).unwrap_or(0);
                    }
                }
                "rPr" => {
                    bold = el.attr("b").is_some_and(|v| on_off(Some(v)));
                    italic = el.attr("i").is_some_and(|v| on_off(Some(v)));
                }
                "r" => {
                    bold = false;
                    italic = false;
                }
                "br" => {
                    if let Some((_, inlines)) = para.as_mut() {
                        inlines.push(Inline::plain("\n"));
                    }
                }
                "t" => {
                    if let (Some((_, inlines)), Some(Xml::Text(text))) =
                        (para.as_mut(), events.get(i + 1))
                    {
                        inlines.push(Inline {
                            text: text.clone(),
                            bold,
                            italic,
                            link: None,
                        });
                    }
                }
                _ => {}
            },
            Xml::End(name) => match local(name) {
                "p" => {
                    if let Some((level, inlines)) = para.take()
                        && !inlines_blank(&inlines)
                    {
                        if let Some(cell) = cell.as_mut() {
                            if !cell.is_empty() {
                                cell.push('\n');
                            }
                            cell.push_str(inlines_text(&inlines).trim());
                        } else {
                            match placeholder {
                                Placeholder::Furniture => {}
                                Placeholder::Title if !notes => {
                                    title_parts.push(inlines_text(&inlines).replace('\n', " "));
                                }
                                Placeholder::Body if !notes => slide.body.push(Node::ListItem {
                                    ordered: false,
                                    depth: level.min(8),
                                    inlines,
                                }),
                                _ => slide.body.push(Node::Paragraph(inlines)),
                            }
                        }
                    }
                }
                "tc" => {
                    if let (Some(t), Some(text)) = (table.as_mut(), cell.take())
                        && let Some(row) = t.last_mut()
                    {
                        row.push(text);
                    }
                }
                "tbl" => {
                    if let Some(rows) = table.take() {
                        let rows: Vec<Vec<String>> =
                            rows.into_iter().filter(|r| !r.is_empty()).collect();
                        if !rows.is_empty() {
                            slide.body.push(Node::Table(rows));
                        }
                    }
                }
                "sp" | "graphicFrame" => placeholder = Placeholder::None,
                _ => {}
            },
            Xml::Text(_) => {}
        }
        i += 1;
    }
    let title = title_parts.join(" ");
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    slide.title = (!title.is_empty()).then_some(title);
    slide
}
