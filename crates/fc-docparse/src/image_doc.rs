//! Raster images → text through OCR.
//!
//! Every format is decoded to 8-bit RGB after its declared dimensions pass the pixel budget,
//! so a small file that declares a huge canvas is rejected before any allocation. Animated
//! and multi-page files contribute their first frame.

use std::io::Cursor;

use image::{DynamicImage, ImageFormat, ImageReader, RgbImage};

use crate::document::ParsedDocument;
use crate::error::ParseError;
use crate::format::DocFormat;
use crate::ir::{Node, render_html};
use crate::ocr::{OcrEngine, OcrImage};
use crate::options::ParseOptions;
use crate::pdf::layout::{self, Content};

pub(crate) fn parse(
    bytes: &[u8],
    format: DocFormat,
    opts: &ParseOptions,
    ocr: Option<&dyn OcrEngine>,
) -> Result<ParsedDocument, ParseError> {
    // Refuse before decoding: without an engine there is nothing to do with the pixels.
    let engine = ocr.ok_or_else(|| {
        ParseError::OcrUnavailable(format!(
            "{} images are read by OCR and no OCR engine is configured",
            format.name()
        ))
    })?;
    let rgb = decode(bytes, format, opts)?;
    opts.cancel.check()?;
    let image = OcrImage::new(rgb.width(), rgb.height(), rgb.as_raw())?;
    let page = engine.recognize(&image)?;
    let lines = crate::pdf::lines_from_ocr(&page, 1.0);
    let body = layout::body_size(lines.iter());
    let blocks = layout::build_blocks(
        &lines,
        &[],
        (rgb.width() as f32, rgb.height() as f32),
        body,
        true,
    );
    // An image has no document outline: OCR "headings" are just larger text, so everything
    // is emitted as paragraphs, list items and tables.
    let mut nodes: Vec<Node> = Vec::new();
    for block in blocks {
        match block.content {
            Content::Heading { text, .. }
            | Content::Paragraph(text)
            | Content::Caption(text)
            | Content::Formula(text) => nodes.push(Node::paragraph(text)),
            Content::ListItem { marker, text } => nodes.push(Node::ListItem {
                ordered: marker.is_some(),
                depth: 0,
                inlines: vec![crate::ir::Inline::plain(text)],
            }),
            Content::Table(rows) => nodes.push(Node::Table(rows)),
            Content::Furniture(_, text) => nodes.push(Node::paragraph(text)),
            Content::Figure => {}
        }
    }
    let mut doc = ParsedDocument::new(format, crate::ir::render_markdown(&nodes));
    doc.html = Some(render_html(&nodes, None));
    if doc.markdown.is_empty() {
        doc.warnings.push(format!(
            "the {} OCR engine found no text in the image",
            engine.name()
        ));
    }
    Ok(doc)
}

fn check_pixels(width: u32, height: u32, opts: &ParseOptions) -> Result<(), ParseError> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 {
        return Err(ParseError::malformed(
            "image",
            "the image has a zero dimension",
        ));
    }
    if pixels > opts.limits.max_image_pixels {
        return Err(ParseError::LimitExceeded {
            what: "image pixels",
            limit: opts.limits.max_image_pixels,
        });
    }
    Ok(())
}

/// Decode to RGB, flattening any alpha onto white (OCR models expect dark text on light).
pub(crate) fn decode(
    bytes: &[u8],
    format: DocFormat,
    opts: &ParseOptions,
) -> Result<RgbImage, ParseError> {
    let image_format = match format {
        DocFormat::Png => ImageFormat::Png,
        DocFormat::Jpeg => ImageFormat::Jpeg,
        DocFormat::Gif => ImageFormat::Gif,
        DocFormat::Bmp => ImageFormat::Bmp,
        DocFormat::Tiff => ImageFormat::Tiff,
        DocFormat::Webp => ImageFormat::WebP,
        DocFormat::Jp2 => return decode_jp2(bytes, opts),
        DocFormat::Avif => return decode_avif(bytes, opts),
        other => {
            return Err(ParseError::UnsupportedFormat {
                detail: format!("{} is not an image format", other.name()),
            });
        }
    };
    let name = format.name();
    let bad = |e: image::ImageError| ParseError::malformed(name, e.to_string());
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), image_format)
        .into_dimensions()
        .map_err(bad)?;
    check_pixels(width, height, opts)?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), image_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    // Decoded RGBA16 is the largest intermediate: 8 bytes per pixel, plus headroom.
    limits.max_alloc = Some(
        opts.limits
            .max_image_pixels
            .saturating_mul(8)
            .saturating_add(64 * 1024 * 1024),
    );
    reader.limits(limits);
    Ok(flatten(reader.decode().map_err(bad)?))
}

fn flatten(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (out, px) in rgb.pixels_mut().zip(rgba.pixels()) {
        let alpha = u32::from(px[3]);
        for c in 0..3 {
            out[c] = ((u32::from(px[c]) * alpha + 255 * (255 - alpha)) / 255) as u8;
        }
    }
    rgb
}

fn rgb_from_samples(
    width: u32,
    height: u32,
    channels: usize,
    has_alpha: bool,
    cmyk: bool,
    data: &[u8],
    format: &'static str,
) -> Result<RgbImage, ParseError> {
    let pixels = width as usize * height as usize;
    if channels == 0 || data.len() != pixels * channels {
        return Err(ParseError::malformed(
            format,
            "unexpected decoded sample layout",
        ));
    }
    let color = channels - usize::from(has_alpha);
    let mut out = Vec::with_capacity(pixels * 3);
    for px in data.chunks_exact(channels) {
        let (r, g, b) = match (color, cmyk) {
            (4, true) => {
                let k = 255 - u32::from(px[3]);
                let ch = |v: u8| ((255 - u32::from(v)) * k / 255) as u8;
                (ch(px[0]), ch(px[1]), ch(px[2]))
            }
            (c, _) if c >= 3 => (px[0], px[1], px[2]),
            _ => (px[0], px[0], px[0]),
        };
        let alpha = if has_alpha {
            u32::from(px[channels - 1])
        } else {
            255
        };
        let over_white = |v: u8| ((u32::from(v) * alpha + 255 * (255 - alpha)) / 255) as u8;
        out.extend_from_slice(&[over_white(r), over_white(g), over_white(b)]);
    }
    RgbImage::from_raw(width, height, out).ok_or_else(|| {
        ParseError::malformed(format, "decoded buffer does not match the dimensions")
    })
}

fn decode_jp2(bytes: &[u8], opts: &ParseOptions) -> Result<RgbImage, ParseError> {
    use hayro_jpeg2000::{ColorSpace, DecodeSettings, DecoderContext, Image};
    const FORMAT: &str = "jp2";
    let bad = |e: hayro_jpeg2000::DecodeError| ParseError::malformed(FORMAT, e.to_string());
    let image = Image::new(bytes, &DecodeSettings::default()).map_err(bad)?;
    check_pixels(image.width(), image.height(), opts)?;
    let has_alpha = image.has_alpha();
    let cmyk = matches!(image.color_space(), ColorSpace::CMYK);
    let channels = usize::from(image.color_space().num_channels()) + usize::from(has_alpha);
    let (width, height) = (image.width(), image.height());
    let mut context = DecoderContext::default();
    let decoded = image.decode(&mut context).map_err(bad)?;
    let data = decoded.data_u8();
    rgb_from_samples(width, height, channels, has_alpha, cmyk, &data, FORMAT)
}

/// Width and height from the first `ispe` (image spatial extents) property of an AVIF file.
fn avif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let head = &bytes[..bytes.len().min(1 << 20)];
    let at = head.windows(4).position(|w| w == b"ispe")?;
    // Box type, then version/flags (4), width (4), height (4).
    let field = |offset: usize| {
        head.get(at + offset..at + offset + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    Some((field(8)?, field(12)?))
}

#[cfg(feature = "avif")]
fn decode_avif(bytes: &[u8], opts: &ParseOptions) -> Result<RgbImage, ParseError> {
    use avif_decode::{Decoder, Image};
    const FORMAT: &str = "avif";
    let (width, height) = avif_dimensions(bytes)
        .ok_or_else(|| ParseError::malformed(FORMAT, "the file declares no image dimensions"))?;
    check_pixels(width, height, opts)?;
    let bad = |e: avif_decode::Error| ParseError::malformed(FORMAT, e.to_string());
    let image = Decoder::from_avif(bytes)
        .map_err(bad)?
        .to_image()
        .map_err(bad)?;
    let high = |v: u16| (v >> 8) as u8;
    let (w, h, channels, has_alpha, data): (usize, usize, usize, bool, Vec<u8>) = match &image {
        Image::Rgb8(img) => (
            img.width(),
            img.height(),
            3,
            false,
            img.pixels().flat_map(|p| [p.r, p.g, p.b]).collect(),
        ),
        Image::Rgba8(img) => (
            img.width(),
            img.height(),
            4,
            true,
            img.pixels().flat_map(|p| [p.r, p.g, p.b, p.a]).collect(),
        ),
        Image::Rgb16(img) => (
            img.width(),
            img.height(),
            3,
            false,
            img.pixels()
                .flat_map(|p| [high(p.r), high(p.g), high(p.b)])
                .collect(),
        ),
        Image::Rgba16(img) => (
            img.width(),
            img.height(),
            4,
            true,
            img.pixels()
                .flat_map(|p| [high(p.r), high(p.g), high(p.b), high(p.a)])
                .collect(),
        ),
        Image::Gray8(img) => (
            img.width(),
            img.height(),
            1,
            false,
            img.pixels().map(|p| p.value()).collect(),
        ),
        Image::Gray16(img) => (
            img.width(),
            img.height(),
            1,
            false,
            img.pixels().map(|p| high(p.value())).collect(),
        ),
    };
    let (w, h) = (
        u32::try_from(w).unwrap_or(u32::MAX),
        u32::try_from(h).unwrap_or(u32::MAX),
    );
    check_pixels(w, h, opts)?;
    rgb_from_samples(w, h, channels, has_alpha, false, &data, FORMAT)
}

#[cfg(not(feature = "avif"))]
fn decode_avif(bytes: &[u8], _opts: &ParseOptions) -> Result<RgbImage, ParseError> {
    let _ = avif_dimensions(bytes);
    Err(ParseError::UnsupportedFormat {
        detail: "AVIF support is not compiled into this build (cargo feature `avif`)".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_convert_gray_alpha_and_cmyk_to_rgb() {
        let gray = rgb_from_samples(2, 1, 1, false, false, &[0, 200], "t").unwrap();
        assert_eq!(gray.as_raw(), &[0, 0, 0, 200, 200, 200]);
        // Fully transparent black becomes white.
        let rgba = rgb_from_samples(1, 1, 4, true, false, &[0, 0, 0, 0], "t").unwrap();
        assert_eq!(rgba.as_raw(), &[255, 255, 255]);
        let cmyk = rgb_from_samples(1, 1, 4, false, true, &[0, 255, 255, 0], "t").unwrap();
        assert_eq!(cmyk.as_raw(), &[255, 0, 0]);
        assert!(rgb_from_samples(2, 2, 3, false, false, &[0; 5], "t").is_err());
    }

    #[test]
    fn avif_dimensions_come_from_ispe() {
        let mut b = b"....ftypavif....".to_vec();
        b.extend_from_slice(b"\0\0\0\x14ispe\0\0\0\0\0\0\x01\x00\0\0\0\x80");
        assert_eq!(avif_dimensions(&b), Some((256, 128)));
        assert_eq!(avif_dimensions(b"no box here"), None);
    }

    #[test]
    fn declared_dimensions_are_checked_before_decoding() {
        let mut opts = ParseOptions::default();
        opts.limits.max_image_pixels = 100;
        assert!(check_pixels(10, 10, &opts).is_ok());
        assert!(matches!(
            check_pixels(11, 10, &opts),
            Err(ParseError::LimitExceeded {
                what: "image pixels",
                ..
            })
        ));
        assert!(check_pixels(0, 10, &opts).is_err());
    }
}
