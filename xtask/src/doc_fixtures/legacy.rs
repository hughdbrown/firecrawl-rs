//! Binary Office fixtures, written from the published format specifications: XLS (BIFF8),
//! XLSB, DOC (Word 97-2003) and PPT (PowerPoint 97-2003).
//!
//! These are the smallest files that exercise each structure the readers rely on. They are
//! not complete documents by Office's standards (no style sheets, no drawing groups).

use std::io::{Cursor, Write};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use super::sample::{AUTHOR, BULLETS, LINK, NOTE, SECTION_1, SECTION_2, STEPS, TABLE, TITLE};
use super::zip;

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Windows-1252 bytes for text that is known to fit (ASCII plus Latin-1 letters).
fn cp1252(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

/// A compound file with the given streams and a fixed timestamp.
fn compound(streams: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut cfb =
        cfb::CompoundFile::create(Cursor::new(Vec::new())).context("creating compound file")?;
    for (name, data) in streams {
        let mut stream = cfb
            .create_stream(format!("/{name}"))
            .with_context(|| format!("creating stream {name}"))?;
        stream
            .write_all(data)
            .with_context(|| format!("writing stream {name}"))?;
    }
    // 2026-01-01T00:00:00Z, so regenerating does not change the bytes.
    let fixed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    cfb.set_created_time("/", fixed)
        .context("fixing creation time")?;
    cfb.set_modified_time("/", fixed)
        .context("fixing modification time")?;
    cfb.flush().context("flushing compound file")?;
    Ok(cfb.into_inner().into_inner())
}

/// The `\x05SummaryInformation` property set with a title and an author.
fn summary_information() -> Vec<u8> {
    let lpstr = |text: &str| {
        let mut bytes = cp1252(text);
        bytes.push(0);
        let mut out = 0x1Eu32.to_le_bytes().to_vec();
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&bytes);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out
    };
    // Property 1: code page 1252 as VT_I2.
    let mut code_page = 2u32.to_le_bytes().to_vec();
    code_page.extend_from_slice(&1252u16.to_le_bytes());
    code_page.extend_from_slice(&[0, 0]);
    let props: Vec<(u32, Vec<u8>)> = vec![(1, code_page), (2, lpstr(TITLE)), (4, lpstr(AUTHOR))];
    let table_len = 8 + props.len() * 8;
    let mut offsets = Vec::new();
    let mut body = Vec::new();
    for (id, value) in &props {
        offsets.push((*id, (table_len + body.len()) as u32));
        body.extend_from_slice(value);
    }
    let mut section = ((table_len + body.len()) as u32).to_le_bytes().to_vec();
    section.extend_from_slice(&(props.len() as u32).to_le_bytes());
    for (id, offset) in offsets {
        section.extend_from_slice(&id.to_le_bytes());
        section.extend_from_slice(&offset.to_le_bytes());
    }
    section.extend_from_slice(&body);

    let mut out = vec![0xFE, 0xFF, 0x00, 0x00];
    out.extend_from_slice(&0x0002_0006u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&1u32.to_le_bytes());
    // FMTID_SummaryInformation.
    out.extend_from_slice(&[
        0xE0, 0x85, 0x9F, 0xF2, 0xF9, 0x4F, 0x68, 0x10, 0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3,
        0xD9,
    ]);
    out.extend_from_slice(&48u32.to_le_bytes());
    out.extend_from_slice(&section);
    out
}

// ---------------------------------------------------------------------------------------------
// XLS (BIFF8)
// ---------------------------------------------------------------------------------------------

fn biff(out: &mut Vec<u8>, id: u16, data: &[u8]) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    out.extend_from_slice(data);
}

fn biff_bof(out: &mut Vec<u8>, kind: u16) {
    let mut data = Vec::new();
    data.extend_from_slice(&0x0600u16.to_le_bytes());
    data.extend_from_slice(&kind.to_le_bytes());
    data.extend_from_slice(&0x0DBBu16.to_le_bytes());
    data.extend_from_slice(&0x07CCu16.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&6u32.to_le_bytes());
    biff(out, 0x0809, &data);
}

enum XlsCell {
    Text(u32),
    Number(f64),
    Bool(bool),
}

fn biff_sheet(cells: &[(u16, u16, XlsCell)]) -> Vec<u8> {
    let mut out = Vec::new();
    biff_bof(&mut out, 0x0010);
    let rows = cells.iter().map(|c| u32::from(c.0) + 1).max().unwrap_or(0);
    let cols = cells.iter().map(|c| c.1 + 1).max().unwrap_or(0);
    let mut dims = Vec::new();
    dims.extend_from_slice(&0u32.to_le_bytes());
    dims.extend_from_slice(&rows.to_le_bytes());
    dims.extend_from_slice(&0u16.to_le_bytes());
    dims.extend_from_slice(&cols.to_le_bytes());
    dims.extend_from_slice(&0u16.to_le_bytes());
    biff(&mut out, 0x0200, &dims);
    for (row, col, cell) in cells {
        let mut data = Vec::new();
        data.extend_from_slice(&row.to_le_bytes());
        data.extend_from_slice(&col.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        match cell {
            XlsCell::Text(index) => {
                data.extend_from_slice(&index.to_le_bytes());
                biff(&mut out, 0x00FD, &data);
            }
            XlsCell::Number(value) => {
                data.extend_from_slice(&value.to_le_bytes());
                biff(&mut out, 0x0203, &data);
            }
            XlsCell::Bool(value) => {
                data.extend_from_slice(&[u8::from(*value), 0]);
                biff(&mut out, 0x0205, &data);
            }
        }
    }
    biff(&mut out, 0x000A, &[]);
    out
}

pub(super) fn xls() -> Result<Vec<u8>> {
    let strings: Vec<&str> = vec![
        TABLE[0][0],
        TABLE[0][1],
        TABLE[0][2],
        "Final",
        TABLE[1][0],
        TABLE[2][0],
        NOTE,
    ];
    let sales = biff_sheet(&[
        (0, 0, XlsCell::Text(0)),
        (0, 1, XlsCell::Text(1)),
        (0, 2, XlsCell::Text(2)),
        (0, 3, XlsCell::Text(3)),
        (1, 0, XlsCell::Text(4)),
        (1, 1, XlsCell::Number(1200.0)),
        (1, 2, XlsCell::Number(0.08)),
        (1, 3, XlsCell::Bool(true)),
        (2, 0, XlsCell::Text(5)),
        (2, 1, XlsCell::Number(950.0)),
        (2, 2, XlsCell::Number(0.15)),
        (2, 3, XlsCell::Bool(false)),
    ]);
    let notes = biff_sheet(&[(1, 1, XlsCell::Text(6))]);
    let sheets = [("Sales", &sales), ("Notes", &notes)];

    // The globals substream names each sheet by its absolute offset, so build it twice:
    // once to learn its length, once with the real offsets.
    let globals = |offsets: &[u32]| {
        let mut out = Vec::new();
        biff_bof(&mut out, 0x0005);
        biff(&mut out, 0x0042, &1200u16.to_le_bytes());
        for ((name, _), offset) in sheets.iter().zip(offsets) {
            let mut data = offset.to_le_bytes().to_vec();
            data.extend_from_slice(&[0, 0, name.len() as u8, 0]);
            data.extend_from_slice(name.as_bytes());
            biff(&mut out, 0x0085, &data);
        }
        let mut sst = Vec::new();
        sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        for s in &strings {
            sst.extend_from_slice(&(s.encode_utf16().count() as u16).to_le_bytes());
            if s.is_ascii() {
                sst.push(0);
                sst.extend_from_slice(s.as_bytes());
            } else {
                sst.push(1);
                sst.extend_from_slice(&utf16(s));
            }
        }
        biff(&mut out, 0x00FC, &sst);
        biff(&mut out, 0x000A, &[]);
        out
    };
    let globals_len = globals(&[0, 0]).len() as u32;
    let offsets = [globals_len, globals_len + sales.len() as u32];
    let mut workbook = globals(&offsets);
    workbook.extend_from_slice(&sales);
    workbook.extend_from_slice(&notes);
    compound(&[
        ("Workbook", &workbook),
        ("\u{5}SummaryInformation", &summary_information()),
    ])
}

// ---------------------------------------------------------------------------------------------
// XLSB
// ---------------------------------------------------------------------------------------------

/// One BIFF12 record: a 1-2 byte type, a 1-4 byte length, then the data.
fn brt(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
    if kind < 0x80 {
        out.push(kind as u8);
    } else {
        out.push((kind & 0x7F) as u8 | 0x80);
        out.push((kind >> 7) as u8);
    }
    let mut len = data.len();
    loop {
        let byte = (len & 0x7F) as u8;
        len >>= 7;
        if len == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out.extend_from_slice(data);
}

fn wide(text: &str) -> Vec<u8> {
    let mut out = (text.encode_utf16().count() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&utf16(text));
    out
}

enum XlsbCell {
    Shared(u32),
    Real(f64),
    Int(i32),
    Bool(bool),
    Inline(&'static str),
}

fn xlsb_sheet(rows: &[(u32, Vec<(u32, XlsbCell)>)]) -> Vec<u8> {
    let mut out = Vec::new();
    brt(&mut out, 0x0081, &[]);
    let last_row = rows.iter().map(|r| r.0).max().unwrap_or(0);
    let last_col = rows
        .iter()
        .flat_map(|r| r.1.iter().map(|c| c.0))
        .max()
        .unwrap_or(0);
    let mut dim = Vec::new();
    for v in [0, last_row, 0, last_col] {
        dim.extend_from_slice(&v.to_le_bytes());
    }
    brt(&mut out, 0x0094, &dim);
    brt(&mut out, 0x0091, &[]);
    for (row, cells) in rows {
        // BrtRowHdr: row, style, height, flags, span count.
        let mut hdr = row.to_le_bytes().to_vec();
        hdr.extend_from_slice(&[0; 13]);
        brt(&mut out, 0x0000, &hdr);
        for (col, cell) in cells {
            let mut data = col.to_le_bytes().to_vec();
            data.extend_from_slice(&0u32.to_le_bytes());
            match cell {
                XlsbCell::Shared(index) => {
                    data.extend_from_slice(&index.to_le_bytes());
                    brt(&mut out, 0x0007, &data);
                }
                XlsbCell::Real(value) => {
                    data.extend_from_slice(&value.to_le_bytes());
                    brt(&mut out, 0x0005, &data);
                }
                XlsbCell::Int(value) => {
                    // RK number: a 30-bit integer with the "integer" flag.
                    data.extend_from_slice(&((value << 2) | 2).to_le_bytes());
                    brt(&mut out, 0x0002, &data);
                }
                XlsbCell::Bool(value) => {
                    data.push(u8::from(*value));
                    brt(&mut out, 0x0004, &data);
                }
                XlsbCell::Inline(text) => {
                    data.extend_from_slice(&wide(text));
                    brt(&mut out, 0x0006, &data);
                }
            }
        }
    }
    brt(&mut out, 0x0092, &[]);
    brt(&mut out, 0x0082, &[]);
    out
}

pub(super) fn xlsb() -> Result<Vec<u8>> {
    let strings: Vec<&str> = vec![
        TABLE[0][0],
        TABLE[0][1],
        TABLE[0][2],
        TABLE[1][0],
        TABLE[2][0],
        NOTE,
    ];
    let mut sst = Vec::new();
    let mut header = (strings.len() as u32).to_le_bytes().to_vec();
    header.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    brt(&mut sst, 0x009F, &header);
    for s in &strings {
        let mut item = vec![0u8];
        item.extend_from_slice(&wide(s));
        brt(&mut sst, 0x0013, &item);
    }
    brt(&mut sst, 0x00A0, &[]);

    let sales = xlsb_sheet(&[
        (
            0,
            vec![
                (0, XlsbCell::Shared(0)),
                (1, XlsbCell::Shared(1)),
                (2, XlsbCell::Shared(2)),
            ],
        ),
        (
            1,
            vec![
                (0, XlsbCell::Shared(3)),
                (1, XlsbCell::Int(1200)),
                (2, XlsbCell::Real(0.08)),
                (3, XlsbCell::Bool(true)),
            ],
        ),
        (
            2,
            vec![
                (0, XlsbCell::Shared(4)),
                (1, XlsbCell::Int(950)),
                (2, XlsbCell::Real(0.15)),
                (3, XlsbCell::Inline("inline text")),
            ],
        ),
    ]);
    let notes = xlsb_sheet(&[(1, vec![(1, XlsbCell::Shared(5))])]);

    let mut workbook = Vec::new();
    brt(&mut workbook, 0x0083, &[]);
    let mut prop = vec![0u8; 8];
    prop.extend_from_slice(&wide(""));
    brt(&mut workbook, 0x0099, &prop);
    brt(&mut workbook, 0x008F, &[]);
    for (index, (name, rel)) in [("Sales", "rId1"), ("Notes", "rId2")].iter().enumerate() {
        let mut sheet = 0u32.to_le_bytes().to_vec();
        sheet.extend_from_slice(&(index as u32 + 1).to_le_bytes());
        sheet.extend_from_slice(&wide(rel));
        sheet.extend_from_slice(&wide(name));
        brt(&mut workbook, 0x009C, &sheet);
    }
    brt(&mut workbook, 0x0090, &[]);
    brt(&mut workbook, 0x0084, &[]);

    let rel_ns = "http://schemas.openxmlformats.org/package/2006/relationships";
    let doc_rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
    let content_types = format!(
        "{xml}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
         <Default Extension=\"bin\" ContentType=\"application/vnd.ms-excel.sheet.binary.macroEnabled.main\"/></Types>"
    );
    let package_rels = format!(
        "{xml}<Relationships xmlns=\"{rel_ns}\"><Relationship Id=\"rId1\" Type=\"{doc_rel}/officeDocument\" Target=\"xl/workbook.bin\"/></Relationships>"
    );
    let workbook_rels = format!(
        "{xml}<Relationships xmlns=\"{rel_ns}\">\
         <Relationship Id=\"rId1\" Type=\"{doc_rel}/worksheet\" Target=\"worksheets/sheet1.bin\"/>\
         <Relationship Id=\"rId2\" Type=\"{doc_rel}/worksheet\" Target=\"worksheets/sheet2.bin\"/>\
         <Relationship Id=\"rId3\" Type=\"{doc_rel}/sharedStrings\" Target=\"sharedStrings.bin\"/>\
         </Relationships>"
    );
    zip(&[
        ("[Content_Types].xml", content_types.into_bytes()),
        ("_rels/.rels", package_rels.into_bytes()),
        ("xl/workbook.bin", workbook),
        ("xl/_rels/workbook.bin.rels", workbook_rels.into_bytes()),
        ("xl/worksheets/sheet1.bin", sales),
        ("xl/worksheets/sheet2.bin", notes),
        ("xl/sharedStrings.bin", sst),
    ])
}

// ---------------------------------------------------------------------------------------------
// DOC (Word 97-2003)
// ---------------------------------------------------------------------------------------------

/// Paragraph properties as a `GrpPrlAndIstd`: style index, then property modifiers.
#[derive(Clone, PartialEq)]
struct Papx(Vec<u8>);

impl Papx {
    fn style(istd: u16) -> Self {
        Self(istd.to_le_bytes().to_vec())
    }

    fn list(level: u8) -> Self {
        let mut data = 0u16.to_le_bytes().to_vec();
        // sprmPIlvl, then sprmPIlfo = 1.
        data.extend_from_slice(&[0x0A, 0x26, level, 0x0B, 0x46, 0x01, 0x00]);
        Self(data)
    }

    fn cell() -> Self {
        // sprmPFInTable.
        Self(vec![0x00, 0x00, 0x16, 0x24, 0x01])
    }

    fn row_end() -> Self {
        // sprmPFInTable, sprmPFTtp.
        Self(vec![0x00, 0x00, 0x16, 0x24, 0x01, 0x17, 0x24, 0x01])
    }

    /// The `PapxInFkp` encoding: a word count, in one of two forms depending on parity.
    fn in_fkp(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.0.len() % 2 == 1 {
            out.push(self.0.len().div_ceil(2) as u8);
        } else {
            out.push(0);
            out.push((self.0.len() / 2) as u8);
        }
        out.extend_from_slice(&self.0);
        out
    }
}

pub(super) fn doc() -> Result<Vec<u8>> {
    const TEXT_START: usize = 0x600;
    // Paragraphs of the 8-bit piece: text including its terminator, and properties.
    let mut paragraphs: Vec<(String, Option<Papx>)> = vec![
        (format!("{TITLE}\r"), Some(Papx::style(1))),
        (
            format!(
                "Revenue grew by 12% in the third quarter. See the \u{13} HYPERLINK \"{LINK}\" \u{14}full dataset\u{15}.\r"
            ),
            None,
        ),
        (format!("{SECTION_1}\r"), Some(Papx::style(2))),
        (format!("{}\r", BULLETS[0]), Some(Papx::list(0))),
        (format!("{}\r", BULLETS[1]), Some(Papx::list(1))),
        (format!("{}\r", STEPS[0]), Some(Papx::list(0))),
        (format!("{}\r", STEPS[1]), Some(Papx::list(0))),
    ];
    for row in TABLE {
        for cell in row {
            paragraphs.push((format!("{cell}\u{7}"), Some(Papx::cell())));
        }
        paragraphs.push(("\u{7}".to_owned(), Some(Papx::row_end())));
    }
    paragraphs.push((format!("{SECTION_2}\r"), Some(Papx::style(2))));
    paragraphs.push((format!("{NOTE}\u{b}Second line.\r"), None));
    // The last paragraph lives in a UTF-16 piece: it has a character outside Windows-1252.
    let unicode_paragraph = "Unicode piece: snowman \u{2603} and ellipsis\u{2026}\r";

    let ansi: Vec<u8> = paragraphs.iter().flat_map(|(t, _)| cp1252(t)).collect();
    let wide_text = utf16(unicode_paragraph);
    let ansi_chars = ansi.len();
    let wide_chars = unicode_paragraph.encode_utf16().count();
    let wide_start = TEXT_START + ansi_chars;

    // Paragraph boundaries as file offsets.
    let mut bounds = vec![TEXT_START as u32];
    let mut props: Vec<Option<Papx>> = Vec::new();
    for (text, papx) in &paragraphs {
        let last = bounds.last().copied().unwrap_or(0);
        bounds.push(last + cp1252(text).len() as u32);
        props.push(papx.clone());
    }
    bounds.push((wide_start + wide_text.len()) as u32);
    props.push(None);

    // The PAPX FKP: boundaries, one 13-byte BX per paragraph, property blocks packed from the
    // end of the page (identical blocks are shared), and the paragraph count in the last byte.
    let mut fkp = vec![0u8; 512];
    for (i, fc) in bounds.iter().enumerate() {
        fkp[i * 4..i * 4 + 4].copy_from_slice(&fc.to_le_bytes());
    }
    let bx_start = bounds.len() * 4;
    let mut tail = 510usize;
    let mut placed: Vec<(Papx, u8)> = Vec::new();
    for (i, papx) in props.iter().enumerate() {
        let Some(papx) = papx else { continue };
        let offset = match placed.iter().find(|(p, _)| p == papx) {
            Some((_, offset)) => *offset,
            None => {
                let encoded = papx.in_fkp();
                tail = (tail - encoded.len()) & !1;
                fkp[tail..tail + encoded.len()].copy_from_slice(&encoded);
                let offset = (tail / 2) as u8;
                placed.push((papx.clone(), offset));
                offset
            }
        };
        fkp[bx_start + i * 13] = offset;
    }
    anyhow::ensure!(
        bx_start + props.len() * 13 <= tail,
        "the PAPX page overflowed"
    );
    fkp[511] = props.len() as u8;

    // The table stream: the piece table, then the PAPX bin table.
    let mut table = vec![0x02];
    let mut plc_pcd = Vec::new();
    for cp in [0, ansi_chars, ansi_chars + wide_chars] {
        plc_pcd.extend_from_slice(&(cp as u32).to_le_bytes());
    }
    for fc in [(TEXT_START as u32 * 2) | 0x4000_0000, wide_start as u32] {
        plc_pcd.extend_from_slice(&[0, 0]);
        plc_pcd.extend_from_slice(&fc.to_le_bytes());
        plc_pcd.extend_from_slice(&[0, 0]);
    }
    table.extend_from_slice(&(plc_pcd.len() as u32).to_le_bytes());
    table.extend_from_slice(&plc_pcd);
    let clx_len = table.len();
    let text_end = wide_start + wide_text.len();
    let fkp_page = text_end.div_ceil(512);
    let bte_start = table.len();
    table.extend_from_slice(&(TEXT_START as u32).to_le_bytes());
    table.extend_from_slice(&(text_end as u32).to_le_bytes());
    table.extend_from_slice(&(fkp_page as u32).to_le_bytes());
    let bte_len = table.len() - bte_start;

    // The WordDocument stream: FIB, text, FKP.
    let mut word = vec![0u8; TEXT_START];
    let put16 =
        |buf: &mut [u8], at: usize, v: u16| buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 =
        |buf: &mut [u8], at: usize, v: u32| buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put16(&mut word, 0x00, 0xA5EC);
    put16(&mut word, 0x02, 0x00C1);
    // fWhichTblStm: the table stream is `1Table`.
    put16(&mut word, 0x0A, 0x0200);
    put16(&mut word, 0x0C, 0x00BF);
    put32(&mut word, 0x18, TEXT_START as u32);
    put32(&mut word, 0x1C, text_end as u32);
    put16(&mut word, 0x20, 14);
    put16(&mut word, 0x3E, 22);
    put32(&mut word, 0x4C, (ansi_chars + wide_chars) as u32);
    put16(&mut word, 0x98, 93);
    put32(&mut word, 0x9A + 13 * 8, bte_start as u32);
    put32(&mut word, 0x9A + 13 * 8 + 4, bte_len as u32);
    put32(&mut word, 0x9A + 33 * 8, 0);
    put32(&mut word, 0x9A + 33 * 8 + 4, clx_len as u32);
    word.extend_from_slice(&ansi);
    word.extend_from_slice(&wide_text);
    word.resize(fkp_page * 512, 0);
    word.extend_from_slice(&fkp);
    let stream_len = word.len() as u32;
    put32(&mut word, 0x40, stream_len);

    compound(&[
        ("WordDocument", &word),
        ("1Table", &table),
        ("\u{5}SummaryInformation", &summary_information()),
    ])
}

// ---------------------------------------------------------------------------------------------
// PPT (PowerPoint 97-2003)
// ---------------------------------------------------------------------------------------------

fn ppt_record(version: u16, instance: u16, kind: u16, data: &[u8]) -> Vec<u8> {
    let mut out = (version | (instance << 4)).to_le_bytes().to_vec();
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn ppt_container(instance: u16, kind: u16, children: &[Vec<u8>]) -> Vec<u8> {
    ppt_record(0xF, instance, kind, &children.concat())
}

/// A `TextHeaderAtom` and its text, as 8-bit characters when they fit and UTF-16 otherwise.
fn ppt_text(kind: u32, text: &str) -> Vec<u8> {
    let mut out = ppt_record(0, 0, 0x0F9F, &kind.to_le_bytes());
    if text.chars().all(|c| u32::from(c) < 0x100) {
        out.extend_from_slice(&ppt_record(0, 0, 0x0FA8, &cp1252(text)));
    } else {
        out.extend_from_slice(&ppt_record(0, 0, 0x0FA0, &utf16(text)));
    }
    out
}

/// A text box as it sits on a slide: drawing containers down to the client text box.
fn ppt_text_box(kind: u32, text: &str) -> Vec<u8> {
    let client = ppt_container(0, 0xF00D, &[ppt_text(kind, text)]);
    let shape = ppt_container(0, 0xF004, &[client]);
    let group = ppt_container(0, 0xF003, &[shape]);
    let drawing = ppt_container(0, 0xF002, &[group]);
    ppt_container(0, 0x040C, &[drawing])
}

pub(super) fn ppt() -> Result<Vec<u8>> {
    let persist = || ppt_record(0, 0, 0x03F3, &[0u8; 20]);
    let masters = ppt_container(1, 0x0FF0, &[persist(), ppt_text(0, "MASTER TITLE STYLE")]);
    let slides = ppt_container(
        0,
        0x0FF0,
        &[
            persist(),
            ppt_text(6, TITLE),
            ppt_text(1, &format!("{}\r{}", BULLETS[0], BULLETS[1])),
            persist(),
            ppt_text(0, SECTION_1),
            // Forced to UTF-16 by the en dash.
            ppt_text(1, &format!("{NOTE}\rRange 1\u{2013}9")),
        ],
    );
    let notes_list = ppt_container(2, 0x0FF0, &[persist(), ppt_text(2, "NOTES OUTLINE TEXT")]);
    let document = ppt_container(1, 0x03E8, &[masters, slides, notes_list]);
    let master = ppt_container(0, 0x03F8, &[ppt_text_box(4, "MASTER BODY TEXT")]);
    let slide1 = ppt_container(0, 0x03EE, &[ppt_text_box(4, "Source: finance team")]);
    let slide2 = ppt_container(0, 0x03EE, &[ppt_text_box(4, "Free\u{b}form box")]);
    let notes = ppt_container(0, 0x03F0, &[ppt_text_box(2, "NOTES PAGE TEXT")]);
    let stream = [document, master, slide1, slide2, notes].concat();
    compound(&[
        ("PowerPoint Document", &stream),
        ("\u{5}SummaryInformation", &summary_information()),
    ])
}
