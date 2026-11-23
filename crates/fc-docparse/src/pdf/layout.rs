//! Layout analysis: positioned glyphs (or OCR lines) → typed blocks in reading order.
//!
//! There is no layout model here; everything is geometry and typography:
//!
//! 1. glyphs are clustered into lines by baseline and split into segments at wide gaps;
//! 2. a page with a clear vertical gutter between prose columns is reordered column by column;
//! 3. running headers/footers (text repeated at the same edge of several pages) and page
//!    numbers are set aside;
//! 4. consecutive lines whose segments line up in columns become a table; larger or bold
//!    short lines become headings; bullet/number markers start list items; isolated
//!    symbol-heavy lines become formulas; the rest are merged into paragraphs by leading.
//!
//! All coordinates are in page units with the origin at the top-left corner.

use crate::document::BlockType;

/// One glyph as the PDF interpreter placed it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Glyph {
    pub text: String,
    /// Origin x.
    pub x: f32,
    /// Baseline y.
    pub y: f32,
    /// Font size in page units.
    pub size: f32,
    /// Advance width in page units.
    pub advance: f32,
    pub bold: bool,
}

/// A horizontal run of text with no wide gap inside it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Seg {
    pub text: String,
    /// The text with super/subscripts written as `^{..}` / `_{..}`.
    pub math: String,
    pub x0: f32,
    pub x1: f32,
}

/// A text line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Line {
    pub segs: Vec<Seg>,
    /// Baseline.
    pub y: f32,
    pub top: f32,
    pub bottom: f32,
    pub size: f32,
    pub bold: bool,
    /// Set by [`mark_furniture`].
    pub furniture: Option<BlockType>,
    /// OCR confidence of the line, when it came from OCR and the engine reported one.
    pub confidence: Option<f32>,
}

impl Line {
    pub(crate) fn x0(&self) -> f32 {
        self.segs.first().map_or(0.0, |s| s.x0)
    }

    pub(crate) fn x1(&self) -> f32 {
        self.segs.last().map_or(0.0, |s| s.x1)
    }

    pub(crate) fn text(&self) -> String {
        join_segs(self.segs.iter().map(|s| s.text.as_str()))
    }

    fn math(&self) -> String {
        join_segs(self.segs.iter().map(|s| s.math.as_str()))
    }

    fn chars(&self) -> usize {
        self.segs.iter().map(|s| s.text.chars().count()).sum()
    }
}

fn join_segs<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// A gap wider than this many font sizes starts a new segment (a table cell or column).
const SEGMENT_GAP: f32 = 1.0;
/// A gap wider than this many font sizes is a word space even without a space glyph.
const WORD_GAP: f32 = 0.2;

/// Cluster glyphs into lines, top to bottom.
pub(crate) fn lines_from_glyphs(mut glyphs: Vec<Glyph>) -> Vec<Line> {
    glyphs.retain(|g| !g.text.is_empty() && g.size > 0.0 && g.x.is_finite() && g.y.is_finite());
    glyphs.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut lines: Vec<Line> = Vec::new();
    let mut start = 0;
    while start < glyphs.len() {
        let base = glyphs[start].y;
        let mut max_size = glyphs[start].size;
        let mut end = start + 1;
        while end < glyphs.len() {
            let g = &glyphs[end];
            if g.y - base > 0.45 * max_size.max(g.size) {
                break;
            }
            max_size = max_size.max(g.size);
            end += 1;
        }
        if let Some(line) = build_line(&mut glyphs[start..end]) {
            lines.push(line);
        }
        start = end;
    }
    lines.sort_by(|a, b| a.y.total_cmp(&b.y));
    lines
}

fn build_line(glyphs: &mut [Glyph]) -> Option<Line> {
    // The line's size is the size most of its characters use.
    let mut sizes: Vec<(i32, usize)> = Vec::new();
    for g in glyphs.iter().filter(|g| !g.text.trim().is_empty()) {
        let key = (g.size * 2.0).round() as i32;
        match sizes.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += g.text.chars().count(),
            None => sizes.push((key, g.text.chars().count())),
        }
    }
    let (key, _) = sizes.iter().copied().max_by_key(|(k, n)| (*n, *k))?;
    let size = key as f32 / 2.0;
    let mut baselines: Vec<f32> = glyphs
        .iter()
        .filter(|g| (g.size - size).abs() < 0.26)
        .map(|g| g.y)
        .collect();
    baselines.sort_by(f32::total_cmp);
    let y = baselines.get(baselines.len() / 2).copied()?;

    glyphs.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut segs: Vec<Seg> = Vec::new();
    let mut prev: Option<&Glyph> = None;
    let mut prev_end = 0.0f32;
    let mut pending_space = false;
    // 0 = baseline, 1 = superscript, -1 = subscript: the script run open in `math`.
    let mut script = 0i8;
    let mut bold_chars = 0usize;
    let mut total_chars = 0usize;
    for g in glyphs.iter() {
        if g.text.trim().is_empty() {
            pending_space = true;
            continue;
        }
        // Fake bold is the same glyph painted twice with a tiny offset.
        if prev.is_some_and(|p| p.text == g.text && (g.x - p.x).abs() < 0.08 * size) {
            continue;
        }
        let gap = g.x - prev_end;
        let new_seg = prev.is_none() || gap > SEGMENT_GAP * size;
        if new_seg {
            if script != 0
                && let Some(last) = segs.last_mut()
            {
                last.math.push('}');
            }
            script = 0;
            segs.push(Seg {
                text: String::new(),
                math: String::new(),
                x0: g.x,
                x1: g.x,
            });
        }
        let seg = segs.last_mut()?;
        let this_script = if g.size < 0.85 * size {
            if g.y < y - 0.12 * size {
                1
            } else if g.y > y + 0.08 * size {
                -1
            } else {
                0
            }
        } else {
            0
        };
        if !new_seg && (pending_space || gap > WORD_GAP * size) {
            seg.text.push(' ');
            if script != 0 {
                seg.math.push('}');
                script = 0;
            }
            seg.math.push(' ');
        }
        if this_script != script {
            if script != 0 {
                seg.math.push('}');
            }
            match this_script {
                1 => seg.math.push_str("^{"),
                -1 => seg.math.push_str("_{"),
                _ => {}
            }
            script = this_script;
        }
        seg.text.push_str(&g.text);
        seg.math.push_str(&g.text);
        let advance = if g.advance > 0.0 {
            g.advance
        } else {
            0.5 * g.size
        };
        prev_end = g.x + advance;
        seg.x1 = seg.x1.max(prev_end);
        pending_space = false;
        prev = Some(g);
        let n = g.text.chars().count();
        total_chars += n;
        if g.bold {
            bold_chars += n;
        }
    }
    if script != 0
        && let Some(last) = segs.last_mut()
    {
        last.math.push('}');
    }
    segs.retain(|s| !s.text.trim().is_empty());
    if segs.is_empty() {
        return None;
    }
    Some(Line {
        segs,
        y,
        top: y - 0.8 * size,
        bottom: y + 0.22 * size,
        size,
        bold: total_chars > 0 && bold_chars * 10 >= total_chars * 8,
        furniture: None,
        confidence: None,
    })
}

/// The most common text size of the document, weighted by characters.
pub(crate) fn body_size<'a>(lines: impl Iterator<Item = &'a Line>) -> f32 {
    let mut sizes: Vec<(i32, usize)> = Vec::new();
    for line in lines.filter(|l| l.furniture.is_none()) {
        let key = (line.size * 2.0).round() as i32;
        match sizes.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += line.chars(),
            None => sizes.push((key, line.chars())),
        }
    }
    sizes
        .into_iter()
        .max_by_key(|(k, n)| (*n, -*k))
        .map_or(12.0, |(k, _)| k as f32 / 2.0)
}

/// `Page 3`, `3`, `3 of 10`, `3 / 10`, `- 3 -`.
fn is_page_number(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() || t.len() > 20 {
        return false;
    }
    let t = t.trim_matches(|c: char| c == '-' || c == '–' || c == '—' || c.is_whitespace());
    let t = t.strip_prefix("page").map_or(t, str::trim_start);
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 5 {
        return false;
    }
    let rest = t[digits..].trim();
    if rest.is_empty() {
        return true;
    }
    let rest = rest
        .strip_prefix("of")
        .or_else(|| rest.strip_prefix('/'))
        .map(str::trim);
    rest.is_some_and(|r| !r.is_empty() && r.len() <= 5 && r.chars().all(|c| c.is_ascii_digit()))
}

/// Mark page numbers and running headers/footers across the pages of a document.
/// `pages` yields each page's height and lines.
pub(crate) fn mark_furniture(pages: &mut [(f32, &mut Vec<Line>)]) {
    let zone = |line: &Line, height: f32| -> Option<BlockType> {
        if height <= 0.0 {
            None
        } else if line.bottom < 0.08 * height {
            Some(BlockType::PageHeader)
        } else if line.top > 0.92 * height {
            Some(BlockType::PageFooter)
        } else {
            None
        }
    };
    let key = |line: &Line| -> String {
        line.text()
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .collect()
    };
    // (zone, normalized text) → number of pages it appears on.
    let mut seen: Vec<(BlockType, String, usize)> = Vec::new();
    for (height, lines) in pages.iter() {
        let mut on_page: Vec<(BlockType, String)> = Vec::new();
        for line in lines.iter() {
            if let Some(z) = zone(line, *height) {
                let k = (z, key(line));
                if !on_page.contains(&k) {
                    on_page.push(k);
                }
            }
        }
        for (z, k) in on_page {
            match seen.iter_mut().find(|(sz, sk, _)| *sz == z && *sk == k) {
                Some((_, _, n)) => *n += 1,
                None => seen.push((z, k, 1)),
            }
        }
    }
    let page_count = pages.len();
    let repeated = |z: BlockType, k: &str| {
        seen.iter()
            .any(|(sz, sk, n)| *sz == z && sk == k && (*n >= 3 || (*n >= 2 && *n == page_count)))
    };
    for (height, lines) in pages.iter_mut() {
        for line in lines.iter_mut() {
            let Some(z) = zone(line, *height) else {
                continue;
            };
            if is_page_number(&line.text()) {
                line.furniture = Some(BlockType::PageNumber);
            } else if repeated(z, &key(line)) {
                line.furniture = Some(z);
            }
        }
    }
}

/// Reorder a two-column prose page: within each band between full-width lines, the left
/// column's lines come before the right column's. Pages without a clear gutter (and tables,
/// whose "columns" hold short cells) are returned unchanged.
pub(crate) fn order_columns(lines: Vec<Line>, body: f32) -> Vec<Line> {
    let content: Vec<&Line> = lines.iter().filter(|l| l.furniture.is_none()).collect();
    if content.len() < 12 {
        return lines;
    }
    let x_min = content.iter().map(|l| l.x0()).fold(f32::INFINITY, f32::min);
    let x_max = content
        .iter()
        .map(|l| l.x1())
        .fold(f32::NEG_INFINITY, f32::max);
    let width = x_max - x_min;
    if !(width.is_finite() && width > 20.0 * body) {
        return lines;
    }
    // Coverage histogram in 2-unit bins over the middle of the text area.
    const BIN: f32 = 2.0;
    let bins = (width / BIN).ceil() as usize + 1;
    let mut cover = vec![0u32; bins];
    for line in &content {
        for seg in &line.segs {
            let a = (((seg.x0 - x_min) / BIN).floor().max(0.0) as usize).min(bins - 1);
            let b = (((seg.x1 - x_min) / BIN).ceil().max(0.0) as usize).min(bins - 1);
            for slot in &mut cover[a..=b] {
                *slot += 1;
            }
        }
    }
    let lo = (bins as f32 * 0.3) as usize;
    let hi = (bins as f32 * 0.7) as usize;
    let Some(min_cover) = cover[lo..hi].iter().copied().min() else {
        return lines;
    };
    // Widest run of minimally covered bins.
    let (mut best_start, mut best_len, mut run_start, mut run_len) = (lo, 0usize, lo, 0usize);
    for (i, c) in cover.iter().enumerate().take(hi).skip(lo) {
        if *c == min_cover {
            if run_len == 0 {
                run_start = i;
            }
            run_len += 1;
            if run_len > best_len {
                best_len = run_len;
                best_start = run_start;
            }
        } else {
            run_len = 0;
        }
    }
    if (best_len as f32) * BIN < 0.8 * body || min_cover as usize * 4 > content.len() {
        return lines;
    }
    let gutter = x_min + (best_start as f32 + best_len as f32 / 2.0) * BIN;
    let spans = |l: &Line| l.segs.iter().any(|s| s.x0 < gutter && s.x1 > gutter);
    let side_lens = |left: bool| -> Vec<usize> {
        content
            .iter()
            .filter(|l| !spans(l))
            .flat_map(|l| l.segs.iter())
            .filter(|s| (s.x1 <= gutter) == left)
            .map(|s| s.text.chars().count())
            .collect()
    };
    let (mut left, mut right) = (side_lens(true), side_lens(false));
    if left.len() < 6 || right.len() < 6 {
        return lines;
    }
    left.sort_unstable();
    right.sort_unstable();
    // Prose columns hold long runs; table columns hold short cells.
    if left[left.len() / 2] < 20 || right[right.len() / 2] < 20 {
        return lines;
    }

    let mut out: Vec<Line> = Vec::with_capacity(lines.len());
    let mut band_left: Vec<Line> = Vec::new();
    let mut band_right: Vec<Line> = Vec::new();
    for line in lines {
        if line.furniture.is_some() || spans(&line) {
            out.append(&mut band_left);
            out.append(&mut band_right);
            out.push(line);
            continue;
        }
        let (l, r): (Vec<Seg>, Vec<Seg>) = line.segs.iter().cloned().partition(|s| s.x1 <= gutter);
        if !l.is_empty() {
            band_left.push(Line {
                segs: l,
                ..line.clone()
            });
        }
        if !r.is_empty() {
            band_right.push(Line { segs: r, ..line });
        }
    }
    out.append(&mut band_left);
    out.append(&mut band_right);
    out
}

/// What a block holds, before Markdown rendering.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Content {
    /// A heading candidate; its level is assigned once all pages are known.
    Heading {
        text: String,
        size: f32,
        by_size: bool,
    },
    Paragraph(String),
    ListItem {
        marker: Option<String>,
        text: String,
    },
    Table(Vec<Vec<String>>),
    Formula(String),
    Caption(String),
    Figure,
    Furniture(BlockType, String),
}

/// A block with its geometry in page units.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawBlock {
    pub content: Content,
    /// `[x0, y0, x1, y1]`.
    pub bbox: [f32; 4],
    pub confidence: Option<f32>,
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn line_box(line: &Line) -> [f32; 4] {
    [line.x0(), line.top, line.x1(), line.bottom]
}

fn lines_box(lines: &[Line]) -> [f32; 4] {
    lines.iter().map(line_box).reduce(union).unwrap_or([0.0; 4])
}

fn lines_confidence(lines: &[Line]) -> Option<f32> {
    let values: Vec<f32> = lines.iter().filter_map(|l| l.confidence).collect();
    (!values.is_empty()).then(|| values.iter().sum::<f32>() / values.len() as f32)
}

/// A list marker at the start of `text`: `(ordered marker, rest)`.
fn list_marker(text: &str) -> Option<(Option<String>, &str)> {
    let t = text.trim_start();
    let mut chars = t.chars();
    let first = chars.next()?;
    if matches!(
        first,
        '•' | '◦' | '▪' | '■' | '‣' | '·' | '○' | '●' | '–' | '-' | '*'
    ) {
        let rest = chars.as_str();
        return (rest.starts_with(' ') && !rest.trim().is_empty())
            .then(|| (None, rest.trim_start()));
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    let (label_len, after) = if (1..=3).contains(&digits) {
        (digits, &t[digits..])
    } else if first.is_ascii_alphabetic() && t[first.len_utf8()..].starts_with(')') {
        (first.len_utf8(), &t[first.len_utf8()..])
    } else {
        return None;
    };
    let delim = after.chars().next()?;
    if !(delim == '.' || delim == ')') {
        return None;
    }
    let rest = &after[1..];
    (rest.starts_with(' ') && !rest.trim().is_empty())
        .then(|| (Some(format!("{}.", &t[..label_len])), rest.trim_start()))
}

const MATH_WORDS: &[&str] = &[
    "sqrt", "sinh", "cosh", "tanh", "alpha", "beta", "gamma", "delta", "theta", "lambda", "sigma",
    "omega", "epsilon", "frac",
];

/// Whether a whole line reads as a displayed formula: it has a relation or big operator and
/// no ordinary words.
fn is_formula(text: &str) -> bool {
    let t = text.trim();
    let n = t.chars().count();
    if !(3..=120).contains(&n) {
        return false;
    }
    if !t.chars().any(|c| "=≈≠≤≥∑∏∫√∂∇∈∝".contains(c)) {
        return false;
    }
    !t.split(|c: char| !c.is_alphabetic())
        .any(|w| w.chars().count() >= 4 && !MATH_WORDS.contains(&w.to_lowercase().as_str()))
}

fn is_caption(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    ["figure ", "fig. ", "table ", "chart "]
        .iter()
        .any(|prefix| {
            lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
}

struct Typography {
    body: f32,
    /// OCR line heights are noisy, so size-based headings need a wider margin there.
    heading_ratio: f32,
}

impl Typography {
    /// `(is heading, decided by size rather than weight)`.
    fn heading(&self, line: &Line) -> (bool, bool) {
        let text = line.text();
        let n = text.chars().count();
        if n == 0 || n > 200 || !text.chars().any(char::is_alphabetic) || line.segs.len() > 1 {
            return (false, false);
        }
        if line.size >= self.body * self.heading_ratio {
            return (true, true);
        }
        let bold_heading = line.bold
            && line.size >= self.body * 0.98
            && n <= 100
            && !text.trim_end().ends_with(['.', ':', ',', ';']);
        (bold_heading, false)
    }
}

/// Columns of a candidate table: merged x-intervals of the rows' segments.
fn merge_columns(columns: &mut Vec<(f32, f32)>, line: &Line) {
    for seg in &line.segs {
        columns.push((seg.x0, seg.x1));
    }
    columns.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f32, f32)> = Vec::with_capacity(columns.len());
    for (a, b) in columns.drain(..) {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    *columns = merged;
}

fn column_of(columns: &[(f32, f32)], seg: &Seg) -> usize {
    let center = (seg.x0 + seg.x1) / 2.0;
    columns
        .iter()
        .position(|(a, b)| center >= *a && center <= *b)
        .unwrap_or_else(|| {
            columns
                .iter()
                .enumerate()
                .min_by(|(_, x), (_, y)| {
                    let dx = ((x.0 + x.1) / 2.0 - center).abs();
                    let dy = ((y.0 + y.1) / 2.0 - center).abs();
                    dx.total_cmp(&dy)
                })
                .map_or(0, |(i, _)| i)
        })
}

/// The number of lines starting at `start` that form a table, and its columns.
fn table_run(lines: &[Line], start: usize) -> Option<(usize, Vec<(f32, f32)>)> {
    let first = lines.get(start)?;
    if first.segs.len() < 2 || first.furniture.is_some() {
        return None;
    }
    let mut columns: Vec<(f32, f32)> = Vec::new();
    merge_columns(&mut columns, first);
    let mut len = 1;
    let mut multi = 1;
    while let Some(line) = lines.get(start + len) {
        let prev = &lines[start + len - 1];
        let gap = line.y - prev.y;
        if line.furniture.is_some() || gap <= 0.0 || gap > 3.0 * prev.size.max(line.size) {
            break;
        }
        let mut candidate = columns.clone();
        merge_columns(&mut candidate, line);
        if candidate.len() < 2 {
            break;
        }
        if line.segs.len() < 2 {
            // A row with a single filled cell: accept only inside an established table,
            // tightly spaced, and when the text sits within one existing column.
            let fits = columns
                .iter()
                .any(|(a, b)| line.x0() >= *a - 1.0 && line.x1() <= *b + 1.0);
            if multi < 2 || !fits || gap > 1.6 * prev.size.max(line.size) {
                break;
            }
        } else {
            multi += 1;
        }
        columns = candidate;
        len += 1;
    }
    // Trailing single-cell rows are more likely the text after the table.
    while len > 1 && lines[start + len - 1].segs.len() < 2 {
        len -= 1;
    }
    if multi < 2 || len < 2 {
        return None;
    }
    let mut columns: Vec<(f32, f32)> = Vec::new();
    for line in &lines[start..start + len] {
        merge_columns(&mut columns, line);
    }
    (columns.len() >= 2).then_some((len, columns))
}

fn join_wrapped(out: &mut String, next: &str) {
    let next = next.trim();
    if next.is_empty() {
        return;
    }
    // A hyphen at a line end, between a letter and a lowercase continuation, is a break.
    let hyphenated = out.ends_with('-')
        && out.chars().rev().nth(1).is_some_and(char::is_alphabetic)
        && next.chars().next().is_some_and(char::is_lowercase);
    if hyphenated {
        out.pop();
    } else if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(next);
}

/// Build the blocks of one page from its (ordered) lines and figure rectangles.
pub(crate) fn build_blocks(
    lines: &[Line],
    figures: &[[f32; 4]],
    page: (f32, f32),
    body: f32,
    ocr: bool,
) -> Vec<RawBlock> {
    let typo = Typography {
        body,
        heading_ratio: if ocr { 1.3 } else { 1.15 },
    };
    let mut blocks: Vec<RawBlock> = Vec::new();
    let tight = |a: &Line, b: &Line, factor: f32| {
        let gap = b.y - a.y;
        gap > 0.0 && gap <= factor * a.size.max(b.size)
    };
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        if let Some(kind) = line.furniture {
            blocks.push(RawBlock {
                content: Content::Furniture(kind, line.text()),
                bbox: line_box(line),
                confidence: line.confidence,
            });
            i += 1;
            continue;
        }
        if let Some((len, columns)) = table_run(lines, i) {
            let run = &lines[i..i + len];
            let mut rows: Vec<Vec<String>> = Vec::with_capacity(len);
            for row_line in run {
                let mut row = vec![String::new(); columns.len()];
                for seg in &row_line.segs {
                    let cell = &mut row[column_of(&columns, seg)];
                    if !cell.is_empty() {
                        cell.push(' ');
                    }
                    cell.push_str(seg.text.trim());
                }
                // A row with only a continuation cell extends the row above it.
                let filled = row.iter().filter(|c| !c.is_empty()).count();
                if filled == 1
                    && row_line.segs.len() == 1
                    && let Some(prev) = rows.last_mut()
                {
                    for (cell, extra) in prev.iter_mut().zip(&row) {
                        if !extra.is_empty() {
                            if !cell.is_empty() {
                                cell.push(' ');
                            }
                            cell.push_str(extra);
                        }
                    }
                } else {
                    rows.push(row);
                }
            }
            blocks.push(RawBlock {
                content: Content::Table(rows),
                bbox: lines_box(run),
                confidence: lines_confidence(run),
            });
            i += len;
            continue;
        }
        let text = line.text();
        let isolated_above = i == 0 || !tight(&lines[i - 1], line, 1.45);
        let isolated_below = lines.get(i + 1).is_none_or(|next| !tight(line, next, 1.45));
        if isolated_above && isolated_below && is_formula(&text) {
            blocks.push(RawBlock {
                content: Content::Formula(line.math()),
                bbox: line_box(line),
                confidence: line.confidence,
            });
            i += 1;
            continue;
        }
        let (heading, by_size) = typo.heading(line);
        if heading {
            // A heading wrapped over several lines.
            let mut end = i + 1;
            let mut text = text;
            while let Some(next) = lines.get(end) {
                let (next_heading, next_by_size) = typo.heading(next);
                if !(next_heading
                    && next_by_size == by_size
                    && next.furniture.is_none()
                    && (next.size - line.size).abs() < 0.3
                    && tight(&lines[end - 1], next, 1.5))
                {
                    break;
                }
                join_wrapped(&mut text, &next.text());
                end += 1;
            }
            blocks.push(RawBlock {
                content: Content::Heading {
                    text,
                    size: line.size,
                    by_size,
                },
                bbox: lines_box(&lines[i..end]),
                confidence: lines_confidence(&lines[i..end]),
            });
            i = end;
            continue;
        }
        let continues = |prev: &Line, next: &Line| {
            next.furniture.is_none()
                && (next.size - line.size).abs() < 0.6
                && tight(prev, next, 1.6)
                && !typo.heading(next).0
                && list_marker(&next.text()).is_none()
        };
        if let Some((marker, rest)) = list_marker(&text) {
            let mut end = i + 1;
            let mut item = rest.to_owned();
            while let Some(next) = lines.get(end) {
                // Continuation lines hang under the item's text, right of its marker.
                if !(continues(&lines[end - 1], next)
                    && next.x0() > line.x0() + 0.4 * line.size
                    && table_run(lines, end).is_none())
                {
                    break;
                }
                join_wrapped(&mut item, &next.text());
                end += 1;
            }
            blocks.push(RawBlock {
                content: Content::ListItem { marker, text: item },
                bbox: lines_box(&lines[i..end]),
                confidence: lines_confidence(&lines[i..end]),
            });
            i = end;
            continue;
        }
        // A paragraph: lines at the paragraph's leading, until an indent or a wider gap.
        let mut end = i + 1;
        let mut para = text;
        while let Some(next) = lines.get(end) {
            if !continues(&lines[end - 1], next) || table_run(lines, end).is_some() {
                break;
            }
            // A first-line indent starts a new paragraph.
            let left = lines[i + 1..end]
                .iter()
                .map(Line::x0)
                .fold(f32::INFINITY, f32::min);
            if end > i + 1 && next.x0() > left + 0.9 * line.size {
                break;
            }
            join_wrapped(&mut para, &next.text());
            end += 1;
        }
        let run = &lines[i..end];
        blocks.push(RawBlock {
            content: if is_caption(&para) && para.chars().count() <= 300 {
                Content::Caption(para)
            } else {
                Content::Paragraph(para)
            },
            bbox: lines_box(run),
            confidence: lines_confidence(run),
        });
        i = end;
    }

    // Figures go where their top edge falls among the blocks.
    let (width, height) = page;
    let page_area = width * height;
    let has_text = lines.iter().any(|l| l.furniture.is_none());
    for fig in figures {
        let area = (fig[2] - fig[0]).max(0.0) * (fig[3] - fig[1]).max(0.0);
        if page_area <= 0.0 || area < 0.01 * page_area {
            continue;
        }
        // A page-sized image under text is a scan or a background, not a figure.
        if has_text && area > 0.85 * page_area {
            continue;
        }
        let at = blocks
            .iter()
            .position(|b| b.bbox[1] > fig[1])
            .unwrap_or(blocks.len());
        blocks.insert(
            at,
            RawBlock {
                content: Content::Figure,
                bbox: *fig,
                confidence: None,
            },
        );
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lay out `text` from `x` on baseline `y` with a fixed advance of half the size.
    fn glyphs(text: &str, x: f32, y: f32, size: f32) -> Vec<Glyph> {
        text.chars()
            .enumerate()
            .map(|(i, c)| Glyph {
                text: c.to_string(),
                x: x + i as f32 * size * 0.5,
                y,
                size,
                advance: size * 0.5,
                bold: false,
            })
            .collect()
    }

    fn page(parts: &[(&str, f32, f32, f32)]) -> Vec<Line> {
        lines_from_glyphs(
            parts
                .iter()
                .flat_map(|(t, x, y, s)| glyphs(t, *x, *y, *s))
                .collect(),
        )
    }

    fn kinds(blocks: &[RawBlock]) -> Vec<&'static str> {
        blocks
            .iter()
            .map(|b| match &b.content {
                Content::Heading { .. } => "heading",
                Content::Paragraph(_) => "paragraph",
                Content::ListItem { .. } => "list",
                Content::Table(_) => "table",
                Content::Formula(_) => "formula",
                Content::Caption(_) => "caption",
                Content::Figure => "figure",
                Content::Furniture(..) => "furniture",
            })
            .collect()
    }

    #[test]
    fn glyphs_become_lines_words_and_segments() {
        let mut g = glyphs("Hello world", 10.0, 100.0, 10.0);
        // A far-away run on the same baseline is a second segment.
        g.extend(glyphs("42", 300.0, 100.2, 10.0));
        // A second line, given out of order.
        g.splice(0..0, glyphs("Next", 10.0, 114.0, 10.0));
        let lines = lines_from_glyphs(g);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].segs.len(), 2);
        assert_eq!(lines[0].segs[0].text, "Hello world");
        assert_eq!(lines[0].segs[1].text, "42");
        assert_eq!(lines[1].text(), "Next");
        assert_eq!(lines[0].size, 10.0);
    }

    #[test]
    fn gaps_without_space_glyphs_still_separate_words() {
        let mut g = glyphs("ab", 10.0, 50.0, 10.0);
        g.extend(glyphs("cd", 24.0, 50.0, 10.0));
        assert_eq!(lines_from_glyphs(g)[0].text(), "ab cd");
    }

    #[test]
    fn superscripts_join_their_line_and_are_marked_in_math() {
        let mut g = glyphs("E = mc", 10.0, 100.0, 10.0);
        g.push(Glyph {
            text: "2".into(),
            x: 40.0,
            y: 96.0,
            size: 7.0,
            advance: 3.5,
            bold: false,
        });
        let lines = lines_from_glyphs(g);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text(), "E = mc2");
        assert_eq!(lines[0].math(), "E = mc^{2}");
        assert!(is_formula(&lines[0].text()));
    }

    #[test]
    fn formulas_need_a_relation_and_no_prose() {
        assert!(is_formula("a² + b² = c²"));
        assert!(is_formula("sin(x) = cos(y)"));
        assert!(!is_formula("Total = 100 dollars"));
        assert!(!is_formula("no symbols here"));
        assert!(!is_formula("x"));
    }

    #[test]
    fn list_markers_are_recognized_conservatively() {
        assert_eq!(list_marker("• item"), Some((None, "item")));
        assert_eq!(list_marker("- item"), Some((None, "item")));
        assert_eq!(
            list_marker("12. twelfth"),
            Some((Some("12.".into()), "twelfth"))
        );
        assert_eq!(list_marker("a) first"), Some((Some("a.".into()), "first")));
        assert_eq!(list_marker("1.5 million"), None);
        assert_eq!(list_marker("-5 degrees"), None);
        assert_eq!(list_marker("2024. A year"), None);
    }

    #[test]
    fn page_numbers_in_their_usual_spellings() {
        for ok in ["3", "Page 3", "page 12 of 40", "3 / 10", "- 7 -"] {
            assert!(is_page_number(ok), "{ok}");
        }
        for no in ["Chapter 3", "3 apples", "", "123456"] {
            assert!(!is_page_number(no), "{no}");
        }
    }

    #[test]
    fn blocks_cover_headings_paragraphs_lists_tables_and_formulas() {
        let lines = page(&[
            ("Annual Report", 50.0, 60.0, 24.0),
            ("First line of the paragraph that con-", 50.0, 100.0, 10.0),
            ("tinues on the second line.", 50.0, 112.0, 10.0),
            ("A new paragraph after a gap.", 50.0, 140.0, 10.0),
            ("• first item", 50.0, 170.0, 10.0),
            ("• second item", 50.0, 182.0, 10.0),
            ("Name", 50.0, 220.0, 10.0),
            ("Qty", 200.0, 220.0, 10.0),
            ("Apples", 50.0, 232.0, 10.0),
            ("3", 200.0, 232.0, 10.0),
            ("Pears", 50.0, 244.0, 10.0),
            ("12", 200.0, 244.0, 10.0),
            ("E = mc", 250.0, 290.0, 10.0),
            ("Closing paragraph.", 50.0, 330.0, 10.0),
        ]);
        let body = body_size(lines.iter());
        assert_eq!(body, 10.0);
        let blocks = build_blocks(
            &lines,
            &[[100.0, 400.0, 400.0, 600.0]],
            (612.0, 792.0),
            body,
            false,
        );
        assert_eq!(
            kinds(&blocks),
            [
                "heading",
                "paragraph",
                "paragraph",
                "list",
                "list",
                "table",
                "formula",
                "paragraph",
                "figure"
            ]
        );
        assert_eq!(
            blocks[1].content,
            Content::Paragraph(
                "First line of the paragraph that continues on the second line.".into()
            )
        );
        assert_eq!(
            blocks[5].content,
            Content::Table(vec![
                vec!["Name".into(), "Qty".into()],
                vec!["Apples".into(), "3".into()],
                vec!["Pears".into(), "12".into()],
            ])
        );
        // Boxes enclose their text.
        assert!(blocks[0].bbox[0] <= 50.0 && blocks[0].bbox[3] > 60.0 && blocks[0].bbox[1] < 60.0);
    }

    #[test]
    fn repeated_edges_and_page_numbers_are_furniture() {
        let mut pages: Vec<Vec<Line>> = (1..=3)
            .map(|n| {
                page(&[
                    ("ACME Confidential", 50.0, 30.0, 8.0),
                    ("Body text of the page.", 50.0, 300.0, 10.0),
                    (&format!("Page {n} of 3"), 280.0, 770.0, 8.0),
                ])
            })
            .collect();
        let mut refs: Vec<(f32, &mut Vec<Line>)> = pages.iter_mut().map(|p| (792.0, p)).collect();
        mark_furniture(&mut refs);
        for p in &pages {
            assert_eq!(p[0].furniture, Some(BlockType::PageHeader));
            assert_eq!(p[1].furniture, None);
            assert_eq!(p[2].furniture, Some(BlockType::PageNumber));
        }
    }

    #[test]
    fn two_prose_columns_read_left_then_right() {
        let mut parts: Vec<(String, f32, f32, f32)> =
            vec![("A full width title line".into(), 50.0, 60.0, 16.0)];
        for row in 0..12 {
            let y = 100.0 + row as f32 * 12.0;
            parts.push((
                format!("left column prose line number {row}"),
                50.0,
                y,
                10.0,
            ));
            parts.push((
                format!("right column prose line number {row}"),
                320.0,
                y,
                10.0,
            ));
        }
        let borrowed: Vec<(&str, f32, f32, f32)> = parts
            .iter()
            .map(|(t, x, y, s)| (t.as_str(), *x, *y, *s))
            .collect();
        let lines = page(&borrowed);
        let ordered = order_columns(lines, 10.0);
        let texts: Vec<String> = ordered.iter().map(Line::text).collect();
        assert_eq!(texts[0], "A full width title line");
        assert_eq!(texts[1], "left column prose line number 0");
        assert_eq!(texts[12], "left column prose line number 11");
        assert_eq!(texts[13], "right column prose line number 0");
        assert!(ordered.iter().all(|l| l.segs.len() == 1));
    }

    #[test]
    fn a_two_column_table_is_not_mistaken_for_prose_columns() {
        let mut parts: Vec<(String, f32, f32, f32)> = Vec::new();
        for row in 0..14 {
            let y = 100.0 + row as f32 * 12.0;
            parts.push((format!("Item {row}"), 50.0, y, 10.0));
            parts.push((format!("{}", row * 7), 320.0, y, 10.0));
        }
        let borrowed: Vec<(&str, f32, f32, f32)> = parts
            .iter()
            .map(|(t, x, y, s)| (t.as_str(), *x, *y, *s))
            .collect();
        let lines = order_columns(page(&borrowed), 10.0);
        assert!(lines.iter().all(|l| l.segs.len() == 2));
        let blocks = build_blocks(&lines, &[], (612.0, 792.0), 10.0, false);
        assert_eq!(kinds(&blocks), ["table"]);
    }
}
