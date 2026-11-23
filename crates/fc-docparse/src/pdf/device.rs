//! A `hayro` device that records text and image placement instead of drawing.

use hayro::hayro_interpret::font::{Glyph as PdfGlyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::hayro_syntax::page::Page;
use hayro::kurbo::{Affine, BezPath, Point, Rect};

use super::layout::Glyph;

/// Stop recording after this many glyphs on one page: beyond it the page is a stress test,
/// not a document.
const MAX_GLYPHS_PER_PAGE: usize = 400_000;
const MAX_IMAGES_PER_PAGE: usize = 4_096;

pub(crate) struct Extracted {
    pub glyphs: Vec<Glyph>,
    /// Image rectangles `[x0, y0, x1, y1]` in page units, top-left origin.
    pub images: Vec<[f32; 4]>,
    /// Glyphs whose font gave no Unicode mapping.
    pub unmapped: usize,
}

struct Recorder {
    out: Extracted,
    width: f64,
    height: f64,
}

impl Recorder {
    fn on_page(&self, p: Point) -> bool {
        // A small margin keeps text that touches the edge.
        p.x >= -4.0 && p.y >= -4.0 && p.x <= self.width + 4.0 && p.y <= self.height + 4.0
    }
}

impl<'a> Device<'a> for Recorder {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}

    fn push_clip_path(&mut self, _: &ClipPath) {}

    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        // Invisible text (render mode 3) is recorded too: it is the text layer of a scanned
        // document that has already been through OCR.
        let mut bold: Option<bool> = None;
        for glyph in run.glyphs() {
            if self.out.glyphs.len() >= MAX_GLYPHS_PER_PAGE {
                return;
            }
            let transform: Affine = props.transform * glyph.transform();
            let [a, b, c, d, _, _] = transform.as_coeffs();
            let origin = transform * Point::ZERO;
            if !self.on_page(origin) {
                continue;
            }
            // Glyph space is 1000 units per em; the column lengths of the matrix are the
            // horizontal and vertical scale.
            let x_scale = (a * a + b * b).sqrt();
            let y_scale = (c * c + d * d).sqrt();
            let size = (y_scale * 1000.0) as f32;
            // Text rotated a quarter turn (margin labels, watermarks) would be scattered
            // across lines as single letters; leave it out.
            if b.abs() > a.abs() || !(size.is_finite() && size > 0.5) {
                continue;
            }
            let (unicode, advance) = match &**glyph {
                PdfGlyph::Outline(outline) => {
                    if bold.is_none() {
                        bold = Some(outline.font_data().is_some_and(|font| {
                            font.weight.is_some_and(|w| w >= 600)
                                || font
                                    .postscript_name
                                    .as_deref()
                                    .is_some_and(|n| n.to_ascii_lowercase().contains("bold"))
                        }));
                    }
                    (outline.as_unicode(), outline.advance_width())
                }
                PdfGlyph::Type3(type3) => (type3.as_unicode(), type3.advance_width()),
            };
            let text = match unicode {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s.to_string(),
                None => {
                    self.out.unmapped += 1;
                    continue;
                }
            };
            // Private-use and control code points are fonts mapping glyphs to nothing useful.
            if text.chars().all(|c| {
                c.is_control() || ('\u{e000}'..='\u{f8ff}').contains(&c) || c == '\u{fffd}'
            }) {
                self.out.unmapped += 1;
                continue;
            }
            self.out.glyphs.push(Glyph {
                text,
                x: origin.x as f32,
                y: origin.y as f32,
                size,
                advance: advance.map_or(0.0, |w| (f64::from(w) * x_scale) as f32),
                bold: bold.unwrap_or(false),
            });
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        if self.out.images.len() >= MAX_IMAGES_PER_PAGE {
            return;
        }
        // The transform maps the image's own pixel grid onto the page.
        let pixels = Rect::new(
            0.0,
            0.0,
            f64::from(image.width()),
            f64::from(image.height()),
        );
        let rect = props.transform.transform_rect_bbox(pixels);
        let page = Rect::new(0.0, 0.0, self.width, self.height);
        let visible = rect.intersect(page);
        if visible.width() > 0.0 && visible.height() > 0.0 {
            self.out.images.push([
                visible.x0 as f32,
                visible.y0 as f32,
                visible.x1 as f32,
                visible.y1 as f32,
            ]);
        }
    }

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}
}

/// Interpret one page and return what it draws.
pub(crate) fn extract<'a>(
    page: &Page<'a>,
    cache: &InterpreterCache<'a>,
    settings: &InterpreterSettings,
) -> Extracted {
    let (width, height) = page.render_dimensions();
    let (width, height) = (f64::from(width), f64::from(height));
    let mut recorder = Recorder {
        out: Extracted {
            glyphs: Vec::new(),
            images: Vec::new(),
            unmapped: 0,
        },
        width,
        height,
    };
    // `true` flips the y axis, so coordinates grow downward from the top-left corner, with
    // page rotation and the crop box already applied.
    let transform = page.initial_transform(true).to_kurbo();
    let mut context = Context::new(
        transform,
        Rect::new(0.0, 0.0, width, height),
        cache,
        page.xref(),
        settings.clone(),
    );
    interpret_page(page, &mut context, &mut recorder);
    recorder.out
}
