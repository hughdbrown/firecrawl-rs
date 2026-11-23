//! DOC (Word 97-2003 binary) → block model.
//!
//! Implemented from the published [MS-DOC] structure: the FIB locates the piece table (`Clx`)
//! and the paragraph-property bin table (`PlcfBtePapx`) in the table stream. The piece table
//! maps character positions to 8-bit or UTF-16 text in the `WordDocument` stream; the
//! paragraph properties give each paragraph's style index (built-in headings are style 1-9),
//! list membership and table flags (cell and row ends). Character formatting is not read, so
//! bold and italic are not reproduced. Only the main text is extracted: footnotes, headers,
//! comments and text boxes follow it in the stream and are left out.

use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Node, render_html, render_markdown};
use crate::ole::{Cfb, summary_information, u16_at, u32_at};
use crate::options::ParseOptions;

const FORMAT: &str = "doc";

/// What the reader needs from a paragraph's properties.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ParaProps {
    istd: u16,
    in_table: bool,
    row_end: bool,
    list: bool,
    list_level: u8,
    outline: Option<u8>,
}

struct Piece {
    cp_start: u32,
    cp_end: u32,
    fc: u32,
    compressed: bool,
}

pub(crate) fn parse(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let cfb = Cfb::open(bytes, FORMAT)?;
    let word = cfb.read_stream("WordDocument")?;
    let truncated = || ParseError::malformed(FORMAT, "the file information block is truncated");
    if u16_at(&word, 0) != Some(0xA5EC) {
        return Err(ParseError::malformed(
            FORMAT,
            "not a Word 97-2003 document (Word 6/95 and earlier are not supported)",
        ));
    }
    let flags = u16_at(&word, 0x0A).ok_or_else(truncated)?;
    if flags & 0x0100 != 0 {
        return Err(ParseError::Encrypted { format: FORMAT });
    }
    let table = cfb.read_stream(if flags & 0x0200 != 0 {
        "1Table"
    } else {
        "0Table"
    })?;
    let ccp_text = u32_at(&word, 0x4C).ok_or_else(truncated)?;
    // (fc, lcb) pairs start at 0x9A; PlcfBtePapx is pair 13 and Clx pair 33.
    let pair = |index: usize| -> Result<(usize, usize), ParseError> {
        let at = 0x9A + index * 8;
        Ok((
            u32_at(&word, at).ok_or_else(truncated)? as usize,
            u32_at(&word, at + 4).ok_or_else(truncated)? as usize,
        ))
    };
    let (fc_papx, lcb_papx) = pair(13)?;
    let (fc_clx, lcb_clx) = pair(33)?;
    let clx = table
        .get(fc_clx..fc_clx.saturating_add(lcb_clx))
        .ok_or_else(|| {
            ParseError::malformed(FORMAT, "the piece table lies outside the table stream")
        })?;
    let pieces = read_pieces(clx)?;
    let papx = table
        .get(fc_papx..fc_papx.saturating_add(lcb_papx))
        .map(|plc| read_papx(plc, &word))
        .unwrap_or_default();

    let nodes = build_nodes(&word, &pieces, &papx, ccp_text, opts)?;
    let mut metadata = summary_information(bytes);
    if metadata.title.is_none() {
        metadata.title = crate::docx::first_heading(&nodes);
    }
    let mut doc = ParsedDocument::new(DocFormat::Doc, render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, metadata.title.as_deref()));
    doc.metadata = metadata;
    Ok(doc)
}

/// The piece table: skip the `Prc` blocks, then read the `PlcPcd`.
fn read_pieces(clx: &[u8]) -> Result<Vec<Piece>, ParseError> {
    let bad = || ParseError::malformed(FORMAT, "the piece table is corrupt");
    let mut pos = 0usize;
    loop {
        match clx.get(pos) {
            Some(1) => {
                let size = usize::from(u16_at(clx, pos + 1).ok_or_else(bad)?);
                pos = pos.checked_add(3 + size).ok_or_else(bad)?;
            }
            Some(2) => break,
            _ => return Err(bad()),
        }
    }
    let lcb = u32_at(clx, pos + 1).ok_or_else(bad)? as usize;
    let plc = clx
        .get(pos + 5..(pos + 5).saturating_add(lcb))
        .ok_or_else(bad)?;
    // (n + 1) CPs of 4 bytes, then n PCDs of 8 bytes.
    if plc.len() < 4 {
        return Err(bad());
    }
    let n = (plc.len() - 4) / 12;
    let mut pieces = Vec::with_capacity(n);
    for i in 0..n {
        let cp_start = u32_at(plc, i * 4).ok_or_else(bad)?;
        let cp_end = u32_at(plc, (i + 1) * 4).ok_or_else(bad)?;
        let raw_fc = u32_at(plc, (n + 1) * 4 + i * 8 + 2).ok_or_else(bad)?;
        if cp_end < cp_start {
            return Err(bad());
        }
        let compressed = raw_fc & 0x4000_0000 != 0;
        let fc = raw_fc & 0x3FFF_FFFF;
        pieces.push(Piece {
            cp_start,
            cp_end,
            fc: if compressed { fc / 2 } else { fc },
            compressed,
        });
    }
    Ok(pieces)
}

/// Paragraph properties by file-offset range, sorted by start offset. Unreadable pages are
/// skipped: a paragraph without properties is a plain paragraph.
fn read_papx(plc: &[u8], word: &[u8]) -> Vec<(u32, u32, ParaProps)> {
    let mut out = Vec::new();
    if plc.len() < 4 {
        return out;
    }
    let n = (plc.len() - 4) / 8;
    for i in 0..n {
        let Some(pn) = u32_at(plc, (n + 1) * 4 + i * 4) else {
            continue;
        };
        let start = (pn as usize & 0x003F_FFFF).saturating_mul(512);
        let Some(fkp) = word.get(start..start + 512) else {
            continue;
        };
        let count = usize::from(fkp[511]);
        for j in 0..count {
            let (Some(fc0), Some(fc1)) = (u32_at(fkp, j * 4), u32_at(fkp, (j + 1) * 4)) else {
                break;
            };
            // BxPap entries (13 bytes) follow the (count + 1) offsets.
            let Some(&word_offset) = fkp.get((count + 1) * 4 + j * 13) else {
                break;
            };
            let mut props = ParaProps::default();
            if word_offset != 0 {
                let at = usize::from(word_offset) * 2;
                // cb counts words; a zero cb means the real count is in the next byte.
                let (len, body) = match fkp.get(at) {
                    Some(0) => (fkp.get(at + 1).map_or(0, |cb| usize::from(*cb) * 2), at + 2),
                    Some(cb) => (usize::from(*cb) * 2 - 1, at + 1),
                    None => (0, at),
                };
                if let Some(grpprl) = fkp.get(body..(body + len).min(512)) {
                    props = read_para_props(grpprl);
                }
            }
            out.push((fc0, fc1, props));
        }
    }
    out.sort_by_key(|(start, _, _)| *start);
    out
}

/// `GrpPrlAndIstd`: the style index, then single property modifiers.
fn read_para_props(data: &[u8]) -> ParaProps {
    let mut props = ParaProps {
        istd: u16_at(data, 0).unwrap_or(0),
        ..ParaProps::default()
    };
    let mut pos = 2usize;
    while let Some(sprm) = u16_at(data, pos) {
        pos += 2;
        // Operand size is encoded in the top three bits (`spra`).
        let size = match sprm >> 13 {
            0 | 1 => 1,
            2 | 4 | 5 => 2,
            3 => 4,
            7 => 3,
            _ => match sprm {
                // sprmTDefTable has a 16-bit length; sprmPChgTabs a special 255 case that
                // cannot be skipped reliably, so stop there.
                0xD608 => match u16_at(data, pos) {
                    Some(n) => usize::from(n) + 1,
                    None => break,
                },
                _ => match data.get(pos) {
                    Some(255) if sprm == 0xC615 => break,
                    Some(n) => usize::from(*n) + 1,
                    None => break,
                },
            },
        };
        let Some(operand) = data.get(pos..pos + size) else {
            break;
        };
        match sprm {
            0x2416 => props.in_table = operand[0] != 0,
            0x2417 => props.row_end = operand[0] != 0,
            0x460B => props.list = u16_at(operand, 0).is_some_and(|ilfo| ilfo != 0),
            0x260A => props.list_level = operand[0].min(8),
            0x2640 => props.outline = (operand[0] < 9).then_some(operand[0]),
            _ => {}
        }
        pos += size;
    }
    props
}

fn props_at(papx: &[(u32, u32, ParaProps)], fc: u32) -> ParaProps {
    let idx = papx.partition_point(|(start, _, _)| *start <= fc);
    idx.checked_sub(1)
        .and_then(|i| papx.get(i))
        .filter(|(_, end, _)| fc < *end)
        .map(|(_, _, props)| *props)
        .unwrap_or_default()
}

fn build_nodes(
    word: &[u8],
    pieces: &[Piece],
    papx: &[(u32, u32, ParaProps)],
    ccp_text: u32,
    opts: &ParseOptions,
) -> Result<Vec<Node>, ParseError> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut para = String::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    // Field state: instructions (between 0x13 and 0x14) are hidden, results shown.
    let mut field_instr_depth = 0u32;
    let mut field_stack: Vec<bool> = Vec::new();

    let flush_table = |nodes: &mut Vec<Node>, rows: &mut Vec<Vec<String>>| {
        if !rows.is_empty() {
            nodes.push(Node::Table(std::mem::take(rows)));
        }
    };

    for piece in pieces {
        opts.cancel.check()?;
        if piece.cp_start >= ccp_text {
            break;
        }
        let cp_end = piece.cp_end.min(ccp_text);
        let width: u32 = if piece.compressed { 1 } else { 2 };
        let start = piece.fc as usize;
        let len = (cp_end - piece.cp_start) as usize * width as usize;
        let Some(raw) = word.get(start..start.saturating_add(len)) else {
            return Err(ParseError::malformed(
                FORMAT,
                "a text piece lies outside the document stream",
            ));
        };
        let text = if piece.compressed {
            encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(raw)
                .0
                .into_owned()
        } else {
            crate::ole::utf16le(raw)
        };
        // Offsets are tracked in code units; a surrogate pair advances two.
        let mut fc = piece.fc;
        for c in text.chars() {
            let char_fc = fc;
            fc = fc.saturating_add(width * c.len_utf16() as u32);
            match c {
                '\u{13}' => {
                    field_stack.push(true);
                    field_instr_depth += 1;
                }
                '\u{14}' => {
                    if let Some(in_instr) = field_stack.last_mut()
                        && *in_instr
                    {
                        *in_instr = false;
                        field_instr_depth = field_instr_depth.saturating_sub(1);
                    }
                }
                '\u{15}' => {
                    if field_stack.pop() == Some(true) {
                        field_instr_depth = field_instr_depth.saturating_sub(1);
                    }
                }
                '\r' | '\u{7}' | '\u{c}' => {
                    let props = props_at(papx, char_fc);
                    let text = std::mem::take(&mut para);
                    if c == '\u{7}' {
                        // A cell mark ends a cell; the row mark that follows the last cell
                        // carries the row-end flag and ends the row.
                        if !cell.is_empty() && !text.trim().is_empty() {
                            cell.push('\n');
                        }
                        cell.push_str(text.trim());
                        if props.row_end {
                            cell.clear();
                            if !row.is_empty() {
                                rows.push(std::mem::take(&mut row));
                            }
                        } else {
                            row.push(std::mem::take(&mut cell));
                        }
                    } else if props.in_table && c == '\r' {
                        // A paragraph inside a cell.
                        if !text.trim().is_empty() {
                            if !cell.is_empty() {
                                cell.push('\n');
                            }
                            cell.push_str(text.trim());
                        }
                    } else {
                        flush_table(&mut nodes, &mut rows);
                        if !text.trim().is_empty() {
                            nodes.push(paragraph_node(&text, props));
                        }
                    }
                }
                _ if field_instr_depth > 0 => {}
                // Embedded object anchors, footnote and annotation reference marks.
                '\u{1}' | '\u{2}' | '\u{5}' | '\u{8}' => {}
                '\u{b}' => para.push('\n'),
                '\u{1e}' => para.push('-'),
                '\u{1f}' => {}
                '\t' => para.push(' '),
                c if (c as u32) < 0x20 => {}
                c => para.push(c),
            }
        }
    }
    flush_table(&mut nodes, &mut rows);
    if !para.trim().is_empty() {
        nodes.push(Node::paragraph(para));
    }
    Ok(nodes)
}

fn paragraph_node(text: &str, props: ParaProps) -> Node {
    // Built-in heading styles occupy style indices 1-9.
    let level = match props.istd {
        1..=9 => Some(props.istd as u8),
        _ => props.outline.map(|l| l + 1),
    };
    let inlines = vec![crate::ir::Inline::plain(text.trim())];
    match level {
        Some(level) => Node::Heading {
            level: level.min(6),
            inlines,
        },
        None if props.list => Node::ListItem {
            ordered: false,
            depth: props.list_level,
            inlines,
        },
        None => Node::Paragraph(inlines),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprm_walk_reads_flags_and_skips_unknown_operands() {
        // istd 2, then: sprmPJc (1 byte), sprmPDxaLeft (2 bytes), sprmPFInTable, a variable
        // length sprm, sprmPFTtp.
        let grpprl = [
            0x02, 0x00, 0x03, 0x24, 0x01, 0x0F, 0x84, 0x10, 0x00, 0x16, 0x24, 0x01, 0x0D, 0xC6,
            0x02, 0xAA, 0xBB, 0x17, 0x24, 0x01,
        ];
        let props = read_para_props(&grpprl);
        assert_eq!(props.istd, 2);
        assert!(props.in_table && props.row_end);
        assert!(!props.list);
    }

    #[test]
    fn truncated_property_data_does_not_panic() {
        assert_eq!(read_para_props(&[0x01]), ParaProps::default());
        assert_eq!(read_para_props(&[0x01, 0x00, 0x16]).istd, 1);
        assert!(read_pieces(&[1, 0xFF, 0xFF]).is_err());
        assert!(read_pieces(&[2, 0xFF, 0xFF, 0xFF, 0x7F]).is_err());
        assert!(read_papx(&[0; 3], &[]).is_empty());
    }
}
