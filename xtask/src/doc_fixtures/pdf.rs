//! PDF fixtures, written with `pdf-writer` and the standard Helvetica font (nothing embedded).
//!
//! - `report.pdf`: three pages with a title, sections, wrapped paragraphs, bullet and numbered
//!   lists, a table, captions, a formula with a superscript, an image, and a running header,
//!   footer and page number on every page.
//! - `scanned.pdf`: one page holding only an image of text (a "scan").
//! - `mixed.pdf`: a text page followed by the scan.
//!
//! The scan is this module's own text page rendered to a bitmap with `hayro`.

use std::io::Write;

use anyhow::{Context, Result, anyhow};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use image::GrayImage;
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str, TextStr};

use super::sample::{AUTHOR, TITLE};

const LETTER: (f32, f32) = (612.0, 792.0);
/// The page the "scan" is rendered from, in points, and the render scale.
const SCAN_PAGE: (f32, f32) = (300.0, 100.0);
const SCAN_SCALE: f32 = 2.0;

/// Windows-1252 bytes of text known to fit.
fn ansi(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c {
            '\u{2022}' => 0x95,
            c => u8::try_from(u32::from(c)).unwrap_or(b'?'),
        })
        .collect()
}

fn text(content: &mut Content, size: f32, x: f32, y: f32, value: &str) {
    content
        .begin_text()
        .set_font(Name(b"F1"), size)
        .next_line(x, y)
        .show(Str(&ansi(value)))
        .end_text();
}

/// What one page holds besides its content stream.
struct Page {
    size: (f32, f32),
    content: Content,
    /// An image drawn on this page: `(width, height, 8-bit grey samples, flate-compressed)`.
    image: Option<(u32, u32, Vec<u8>, bool)>,
}

fn assemble(pages: Vec<Page>, info: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let mut next = 1;
    let mut alloc = || {
        let id = Ref::new(next);
        next += 1;
        id
    };
    let catalog = alloc();
    let tree = alloc();
    let font = alloc();
    let ids: Vec<(Ref, Ref, Ref)> = pages.iter().map(|_| (alloc(), alloc(), alloc())).collect();
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree)
        .kids(ids.iter().map(|(page, _, _)| *page))
        .count(i32::try_from(pages.len()).unwrap_or(0));
    pdf.type1_font(font)
        .base_font(Name(b"Helvetica"))
        .encoding_predefined(Name(b"WinAnsiEncoding"));
    for (page, (page_id, content_id, image_id)) in pages.into_iter().zip(ids) {
        {
            let mut writer = pdf.page(page_id);
            writer
                .media_box(Rect::new(0.0, 0.0, page.size.0, page.size.1))
                .parent(tree)
                .contents(content_id);
            let mut resources = writer.resources();
            resources.fonts().pair(Name(b"F1"), font);
            if page.image.is_some() {
                resources.x_objects().pair(Name(b"Im1"), image_id);
            }
            resources.finish();
            writer.finish();
        }
        pdf.stream(content_id, &page.content.finish());
        if let Some((width, height, samples, compressed)) = page.image {
            let mut image = pdf.image_xobject(image_id, &samples);
            image.width(i32::try_from(width).unwrap_or(0));
            image.height(i32::try_from(height).unwrap_or(0));
            image.color_space().device_gray();
            image.bits_per_component(8);
            if compressed {
                image.filter(Filter::FlateDecode);
            }
            image.finish();
        }
    }
    if info {
        let info_id = alloc();
        pdf.document_info(info_id)
            .title(TextStr(TITLE))
            .author(TextStr(AUTHOR));
    }
    pdf.finish()
}

fn furniture(content: &mut Content, page: u32, total: u32) {
    text(content, 9.0, 72.0, 760.0, "ACME Quarterly");
    text(
        content,
        9.0,
        280.0,
        30.0,
        &format!("Page {page} of {total}"),
    );
}

pub(super) fn report() -> Vec<u8> {
    // Page 1.
    let mut p1 = Content::new();
    furniture(&mut p1, 1, 3);
    text(&mut p1, 24.0, 72.0, 700.0, TITLE);
    for (i, line) in [
        "Revenue grew by 12 percent in the third quarter, driven by new sub-",
        "scriptions and a strong enterprise tier. Churn fell for the second",
        "quarter in a row.",
    ]
    .iter()
    .enumerate()
    {
        text(&mut p1, 11.0, 72.0, 664.0 - 14.0 * i as f32, line);
    }
    text(&mut p1, 16.0, 72.0, 600.0, "Highlights");
    text(&mut p1, 11.0, 72.0, 574.0, "\u{2022} Subscriptions up");
    text(
        &mut p1,
        11.0,
        72.0,
        560.0,
        "\u{2022} Enterprise tier doubled",
    );
    text(&mut p1, 11.0, 72.0, 534.0, "1. Review the numbers");
    text(&mut p1, 11.0, 72.0, 520.0, "2. Publish the report");
    for (row, cells) in [
        ["Region", "Revenue", "Growth"],
        ["North", "1200", "8%"],
        ["South", "950", "15%"],
    ]
    .iter()
    .enumerate()
    {
        for (cell, x) in cells.iter().zip([72.0, 250.0, 400.0]) {
            text(&mut p1, 11.0, x, 484.0 - 16.0 * row as f32, cell);
        }
    }
    text(&mut p1, 11.0, 72.0, 424.0, "Table 1. Revenue by region");
    // A displayed formula: the 2 is a raised, smaller glyph.
    p1.begin_text()
        .set_font(Name(b"F1"), 11.0)
        .next_line(250.0, 388.0)
        .show(Str(b"E = mc"))
        .set_font(Name(b"F1"), 7.0)
        .set_rise(4.0)
        .show(Str(b"2"))
        .set_rise(0.0)
        .end_text();

    // Page 2.
    let mut p2 = Content::new();
    furniture(&mut p2, 2, 3);
    text(&mut p2, 16.0, 72.0, 700.0, "Method");
    text(
        &mut p2,
        11.0,
        72.0,
        672.0,
        "Figures come from the billing system and are reconciled with the",
    );
    text(&mut p2, 11.0, 72.0, 658.0, "ledger at month end.");
    p2.save_state()
        .transform([200.0, 0.0, 0.0, 100.0, 72.0, 500.0])
        .x_object(Name(b"Im1"))
        .restore_state();
    text(
        &mut p2,
        11.0,
        72.0,
        484.0,
        "Figure 1. A gray gradient standing in for a chart",
    );
    text(
        &mut p2,
        11.0,
        72.0,
        450.0,
        "Amounts are in thousands of dollars.",
    );
    let gradient: Vec<u8> = (0..20u32)
        .flat_map(|_| (0..40u32).map(|x| (x * 6) as u8))
        .collect();

    // Page 3.
    let mut p3 = Content::new();
    furniture(&mut p3, 3, 3);
    text(&mut p3, 16.0, 72.0, 700.0, "Notes");
    text(
        &mut p3,
        11.0,
        72.0,
        672.0,
        "Caf\u{e9} costs *5* and [approx] 3_000 units.",
    );

    assemble(
        vec![
            Page {
                size: LETTER,
                content: p1,
                image: None,
            },
            Page {
                size: LETTER,
                content: p2,
                image: Some((40, 20, gradient, false)),
            },
            Page {
                size: LETTER,
                content: p3,
                image: None,
            },
        ],
        true,
    )
}

/// Render this module's small text page to an 8-bit grey bitmap: the "scan".
pub(super) fn render_scan_image() -> Result<GrayImage> {
    let mut content = Content::new();
    text(&mut content, 18.0, 20.0, 62.0, "Scanned invoice 4821");
    text(&mut content, 18.0, 20.0, 26.0, "Total due: 97 dollars");
    let source = assemble(
        vec![Page {
            size: SCAN_PAGE,
            content,
            image: None,
        }],
        false,
    );
    let pdf = hayro::hayro_syntax::Pdf::new(source)
        .map_err(|e| anyhow!("the generated scan source is not a valid PDF: {e:?}"))?;
    let page = pdf
        .pages()
        .first()
        .context("the generated scan source has no page")?;
    let cache = hayro::RenderCache::new();
    let pixmap = hayro::render(
        page,
        &cache,
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: SCAN_SCALE,
            y_scale: SCAN_SCALE,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    let grey: Vec<u8> = pixmap
        .data_as_u8_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| {
            ((u32::from(px[0]) * 299 + u32::from(px[1]) * 587 + u32::from(px[2]) * 114) / 1000)
                as u8
        })
        .collect();
    GrayImage::from_raw(width, height, grey).context("the rendered scan has an unexpected size")
}

fn scan_page(scan: &GrayImage) -> Result<Page> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(scan.as_raw())
        .context("compressing the scan")?;
    let samples = encoder.finish().context("compressing the scan")?;
    let mut content = Content::new();
    content
        .save_state()
        .transform([SCAN_PAGE.0, 0.0, 0.0, SCAN_PAGE.1, 0.0, 0.0])
        .x_object(Name(b"Im1"))
        .restore_state();
    Ok(Page {
        size: SCAN_PAGE,
        content,
        image: Some((scan.width(), scan.height(), samples, true)),
    })
}

pub(super) fn scanned(scan: &GrayImage) -> Result<Vec<u8>> {
    Ok(assemble(vec![scan_page(scan)?], false))
}

pub(super) fn mixed(scan: &GrayImage) -> Result<Vec<u8>> {
    let mut cover = Content::new();
    text(&mut cover, 24.0, 72.0, 700.0, "Cover page");
    text(
        &mut cover,
        11.0,
        72.0,
        664.0,
        "The next page is a scan with no text layer.",
    );
    Ok(assemble(
        vec![
            Page {
                size: LETTER,
                content: cover,
                image: None,
            },
            scan_page(scan)?,
        ],
        false,
    ))
}
