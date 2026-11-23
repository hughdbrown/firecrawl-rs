//! Spreadsheets (XLSX, XLSM, XLSB, XLS) and CSV → one table per sheet.
//!
//! `calamine` does the format work. Its range type is dense, so a file with two cells at
//! opposite corners of the grid would allocate the whole grid. To keep memory bounded:
//!
//! - XLSX/XLSB are read through calamine's streaming cell readers into a sparse map, and the
//!   used area is checked against the cell budget before a table is built;
//! - XLS (where calamine materializes every sheet on open) is pre-scanned record by record
//!   for its used area, and rejected before calamine sees it if that area is over budget;
//! - ZIP-based workbooks are first inflated into a counting sink (`archive::preflight`),
//!   because calamine reads entries without an expansion limit.

use std::collections::BTreeMap;
use std::io::Cursor;

use calamine::{Data, DataRef, Reader, SheetType, Xls, Xlsb, Xlsx};

use crate::archive::{Archive, preflight};
use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Inline, Node, decode_text, render_html, render_markdown};
use crate::ooxml::core_properties;
use crate::options::ParseOptions;

/// Tracks the cell budget across the sheets of one workbook.
struct CellBudget {
    left: u64,
    limit: u64,
}

impl CellBudget {
    fn new(opts: &ParseOptions) -> Self {
        Self {
            left: opts.limits.max_cells,
            limit: opts.limits.max_cells,
        }
    }

    fn take(&mut self, n: u64) -> Result<(), ParseError> {
        if n > self.left {
            return Err(ParseError::LimitExceeded {
                what: "spreadsheet cells",
                limit: self.limit,
            });
        }
        self.left -= n;
        Ok(())
    }
}

/// Non-empty cells of one sheet, by row then column.
#[derive(Default)]
struct Sparse {
    rows: BTreeMap<u32, BTreeMap<u32, String>>,
}

impl Sparse {
    fn insert(&mut self, row: u32, col: u32, value: String) {
        if !value.trim().is_empty() {
            self.rows.entry(row).or_default().insert(col, value);
        }
    }

    /// A dense table over the used columns, skipping empty rows.
    fn into_table(self, budget: &mut CellBudget) -> Result<Vec<Vec<String>>, ParseError> {
        let min_col = self
            .rows
            .values()
            .filter_map(|r| r.keys().next().copied())
            .min();
        let max_col = self
            .rows
            .values()
            .filter_map(|r| r.keys().next_back().copied())
            .max();
        let (Some(min_col), Some(max_col)) = (min_col, max_col) else {
            return Ok(Vec::new());
        };
        let width = u64::from(max_col - min_col) + 1;
        budget.take(width.saturating_mul(self.rows.len() as u64))?;
        let width = usize::try_from(width).unwrap_or(usize::MAX);
        Ok(self
            .rows
            .into_values()
            .map(|cells| {
                let mut row = vec![String::new(); width];
                for (col, value) in cells {
                    if let Some(slot) = row.get_mut((col - min_col) as usize) {
                        *slot = value;
                    }
                }
                row
            })
            .collect())
    }
}

fn format_float(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{f:.0}")
    } else {
        // Spreadsheet arithmetic leaves binary noise (0.1 + 0.2); 12 significant digits is
        // what a default cell shows.
        let rounded = format!("{f:.12e}").parse::<f64>().unwrap_or(f);
        format!("{rounded}")
    }
}

fn format_datetime(dt: &calamine::ExcelDateTime) -> String {
    if dt.is_duration() {
        let total = (dt.as_f64() * 86_400.0).round() as i64;
        let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
        return format!("{h}:{m:02}:{s:02}");
    }
    let (y, mo, d, h, mi, s, _) = dt.to_ymd_hms_milli();
    if dt.as_f64() < 1.0 {
        format!("{h:02}:{mi:02}:{s:02}")
    } else if h == 0 && mi == 0 && s == 0 {
        format!("{y:04}-{mo:02}-{d:02}")
    } else {
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
    }
}

fn data_text(data: &Data) -> String {
    match data {
        Data::Int(i) => i.to_string(),
        Data::Float(f) => format_float(*f),
        Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        Data::DateTime(dt) => format_datetime(dt),
        Data::Error(e) => e.to_string(),
        Data::Empty => String::new(),
    }
}

fn data_ref_text(data: &DataRef<'_>) -> String {
    match data {
        DataRef::Int(i) => i.to_string(),
        DataRef::Float(f) => format_float(*f),
        DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => s.clone(),
        DataRef::SharedString(s) => (*s).to_owned(),
        DataRef::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        DataRef::DateTime(dt) => format_datetime(dt),
        DataRef::Error(e) => e.to_string(),
        DataRef::Empty => String::new(),
    }
}

fn push_sheet(nodes: &mut Vec<Node>, name: &str, rows: Vec<Vec<String>>) {
    nodes.push(Node::heading(2, name));
    if rows.is_empty() {
        nodes.push(Node::Paragraph(vec![Inline {
            text: "(empty sheet)".into(),
            italic: true,
            ..Inline::default()
        }]));
    } else {
        nodes.push(Node::Table(rows));
    }
}

fn finish(format: DocFormat, nodes: &[Node]) -> ParsedDocument {
    let mut doc = ParsedDocument::new(format, render_markdown(nodes));
    doc.html = Some(render_html(nodes, None));
    doc
}

fn worksheet_names(sheets: &[calamine::Sheet]) -> Vec<String> {
    sheets
        .iter()
        .filter(|s| s.typ == SheetType::WorkSheet)
        .map(|s| s.name.clone())
        .collect()
}

pub(crate) fn parse_xlsx(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    const FORMAT: &str = "xlsx";
    preflight(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    let bad = |e: calamine::XlsxError| match e {
        calamine::XlsxError::Password => ParseError::Encrypted { format: FORMAT },
        other => ParseError::malformed(FORMAT, other.to_string()),
    };
    let mut workbook: Xlsx<_> = Xlsx::new(Cursor::new(bytes)).map_err(bad)?;
    let mut budget = CellBudget::new(opts);
    let mut nodes = Vec::new();
    for name in worksheet_names(workbook.sheets_metadata()) {
        opts.cancel.check()?;
        let mut sparse = Sparse::default();
        {
            let mut cells = workbook.worksheet_cells_reader(&name).map_err(bad)?;
            while let Some(cell) = cells.next_cell().map_err(bad)? {
                budget.take(1)?;
                let (row, col) = cell.get_position();
                sparse.insert(row, col, data_ref_text(cell.get_value()));
            }
        }
        push_sheet(&mut nodes, &name, sparse.into_table(&mut budget)?);
    }
    let mut doc = finish(DocFormat::Xlsx, &nodes);
    let mut archive = Archive::open(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    doc.metadata = core_properties(&mut archive, FORMAT, opts.limits.max_nesting)?;
    Ok(doc)
}

pub(crate) fn parse_xlsb(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    const FORMAT: &str = "xlsb";
    preflight(bytes, FORMAT, &opts.limits, &opts.cancel)?;
    let bad = |e: calamine::XlsbError| match e {
        calamine::XlsbError::Password => ParseError::Encrypted { format: FORMAT },
        other => ParseError::malformed(FORMAT, other.to_string()),
    };
    let mut workbook: Xlsb<_> = Xlsb::new(Cursor::new(bytes)).map_err(bad)?;
    let mut budget = CellBudget::new(opts);
    let mut nodes = Vec::new();
    for name in worksheet_names(workbook.sheets_metadata()) {
        opts.cancel.check()?;
        let mut sparse = Sparse::default();
        {
            let mut cells = workbook.worksheet_cells_reader(&name).map_err(bad)?;
            while let Some(cell) = cells.next_cell().map_err(bad)? {
                budget.take(1)?;
                let (row, col) = cell.get_position();
                sparse.insert(row, col, data_ref_text(cell.get_value()));
            }
        }
        push_sheet(&mut nodes, &name, sparse.into_table(&mut budget)?);
    }
    Ok(finish(DocFormat::Xlsb, &nodes))
}

pub(crate) fn parse_xls(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    const FORMAT: &str = "xls";
    prescan_biff(bytes, opts)?;
    let bad = |e: calamine::XlsError| match e {
        calamine::XlsError::Password => ParseError::Encrypted { format: FORMAT },
        other => ParseError::malformed(FORMAT, other.to_string()),
    };
    let mut workbook: Xls<_> = Xls::new(Cursor::new(bytes)).map_err(bad)?;
    let names = worksheet_names(workbook.sheets_metadata());
    let mut budget = CellBudget::new(opts);
    let mut nodes = Vec::new();
    for name in names {
        opts.cancel.check()?;
        let range = workbook.worksheet_range(&name).map_err(bad)?;
        let mut sparse = Sparse::default();
        if let Some((row0, col0)) = range.start() {
            for (r, row) in range.rows().enumerate() {
                for (c, cell) in row.iter().enumerate() {
                    if !matches!(cell, Data::Empty) {
                        budget.take(1)?;
                        sparse.insert(row0 + r as u32, col0 + c as u32, data_text(cell));
                    }
                }
            }
        }
        push_sheet(&mut nodes, &name, sparse.into_table(&mut budget)?);
    }
    let mut doc = finish(DocFormat::Xls, &nodes);
    doc.metadata = crate::ole::summary_information(bytes);
    Ok(doc)
}

/// Walk the BIFF record stream and add up each sheet's used area (the bounding box of its
/// cell records), failing before calamine allocates it.
fn prescan_biff(bytes: &[u8], opts: &ParseOptions) -> Result<(), ParseError> {
    const FORMAT: &str = "xls";
    let cfb = crate::ole::Cfb::open(bytes, FORMAT)?;
    let name = ["Workbook", "Book"]
        .into_iter()
        .find(|name| cfb.has_stream(name))
        .ok_or_else(|| ParseError::malformed(FORMAT, "no Workbook stream"))?;
    let stream = cfb.read_stream(name)?;

    let mut budget = CellBudget::new(opts);
    // (min_row, max_row, min_col, max_col) of the open substream.
    let mut bbox: Option<(u32, u32, u32, u32)> = None;
    let mut close = |bbox: &mut Option<(u32, u32, u32, u32)>| -> Result<(), ParseError> {
        if let Some((r0, r1, c0, c1)) = bbox.take() {
            budget.take(u64::from(r1 - r0 + 1).saturating_mul(u64::from(c1 - c0 + 1)))?;
        }
        Ok(())
    };
    let u16_at = |data: &[u8], at: usize| {
        data.get(at..at + 2)
            .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let mut pos = 0usize;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        let Some(data) = stream.get(pos + 4..pos + 4 + len) else {
            break;
        };
        pos += 4 + len;
        let span = match id {
            // BOF / EOF delimit substreams.
            0x0809 | 0x000A => {
                close(&mut bbox)?;
                None
            }
            // BLANK, NUMBER, LABEL, BOOLERR, FORMULA, RK, LABELSST, RSTRING.
            0x0201 | 0x0203 | 0x0204 | 0x0205 | 0x0006 | 0x027E | 0x00FD | 0x00D6 => {
                u16_at(data, 0).zip(u16_at(data, 2)).map(|(r, c)| (r, c, c))
            }
            // MULRK, MULBLANK: row, first column, ..., last column.
            0x00BD | 0x00BE if data.len() >= 6 => u16_at(data, 0)
                .zip(u16_at(data, 2))
                .zip(u16_at(data, data.len() - 2))
                .map(|((r, c0), c1)| (r, c0, c1.max(c0))),
            _ => None,
        };
        if let Some((row, c0, c1)) = span {
            bbox = Some(match bbox {
                None => (row, row, c0, c1),
                Some((r0, r1, b0, b1)) => (r0.min(row), r1.max(row), b0.min(c0), b1.max(c1)),
            });
        }
    }
    close(&mut bbox)
}

pub(crate) fn parse_csv(bytes: &[u8], opts: &ParseOptions) -> Result<ParsedDocument, ParseError> {
    let text = decode_text(bytes);
    let delimiter = sniff_delimiter(&text);
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    let mut budget = CellBudget::new(opts);
    let mut rows: Vec<Vec<String>> = Vec::new();
    for (i, record) in reader.records().enumerate() {
        if i % 4096 == 0 {
            opts.cancel.check()?;
        }
        let record = record.map_err(|e| ParseError::malformed("csv", e.to_string()))?;
        if record.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        budget.take(record.len() as u64)?;
        rows.push(record.iter().map(|f| f.trim().to_owned()).collect());
    }
    let nodes = if rows.is_empty() {
        Vec::new()
    } else {
        vec![Node::Table(rows)]
    };
    Ok(finish(DocFormat::Csv, &nodes))
}

/// Pick `,`, `;` or tab: whichever splits the first non-empty line into the most fields
/// outside quotes.
fn sniff_delimiter(text: &str) -> u8 {
    let Some(line) = text.lines().find(|l| !l.trim().is_empty()) else {
        return b',';
    };
    let mut counts = [0usize; 3];
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => counts[0] += 1,
            ';' if !quoted => counts[1] += 1,
            '\t' if !quoted => counts[2] += 1,
            _ => {}
        }
    }
    if counts[2] > counts[0] && counts[2] >= counts[1] {
        b'\t'
    } else if counts[1] > counts[0] {
        b';'
    } else {
        b','
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_render_like_a_cell_shows_them() {
        assert_eq!(format_float(42.0), "42");
        assert_eq!(format_float(-3.5), "-3.5");
        assert_eq!(format_float(0.1 + 0.2), "0.3");
        assert_eq!(format_float(1e20), "100000000000000000000");
        assert_eq!(format_float(1234.5678), "1234.5678");
    }

    #[test]
    fn csv_handles_quotes_delimiters_and_ragged_rows() {
        let opts = ParseOptions::default();
        let doc = parse_csv(
            b"name;note\n\"Smith; J\";\"said \"\"hi\"\"\"\n\nsolo\n",
            &opts,
        )
        .unwrap();
        assert_eq!(
            doc.markdown,
            "| name | note |\n| --- | --- |\n| Smith; J | said \"hi\" |\n| solo |  |"
        );
        assert_eq!(sniff_delimiter("a\tb\tc,d"), b'\t');
        assert_eq!(parse_csv(b"\n\n", &opts).unwrap().markdown, "");
    }

    #[test]
    fn csv_cell_budget_is_enforced() {
        let mut opts = ParseOptions::default();
        opts.limits.max_cells = 5;
        assert!(matches!(
            parse_csv(b"a,b,c\n1,2,3\n", &opts),
            Err(ParseError::LimitExceeded {
                what: "spreadsheet cells",
                ..
            })
        ));
    }

    #[test]
    fn sparse_table_spans_used_columns_and_checks_area() {
        let mut sparse = Sparse::default();
        sparse.insert(2, 3, "a".into());
        sparse.insert(9, 5, "b".into());
        sparse.insert(4, 4, "  ".into());
        let mut budget = CellBudget { left: 6, limit: 6 };
        assert_eq!(
            sparse.into_table(&mut budget).unwrap(),
            vec![
                vec!["a".to_owned(), String::new(), String::new()],
                vec![String::new(), String::new(), "b".to_owned()]
            ]
        );
        let mut wide = Sparse::default();
        wide.insert(0, 0, "a".into());
        wide.insert(1, 16_000, "b".into());
        let mut budget = CellBudget {
            left: 1000,
            limit: 1000,
        };
        assert!(wide.into_table(&mut budget).is_err());
    }
}
