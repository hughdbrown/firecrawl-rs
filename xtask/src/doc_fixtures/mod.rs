//! `cargo xtask gen-doc-fixtures`: write the document corpus `fc-docparse` is tested against.
//!
//! Every file under `fixtures/docs/` is produced here from text in this module, so the corpus
//! carries no third-party content and can be regenerated. Output is deterministic: ZIP entries
//! use the DOS epoch, compound files get a fixed timestamp, and PDFs carry no dates or ids.
//!
//! Two image formats have no permissively licensed pure-Rust encoder (JPEG 2000 and AVIF).
//! `--native-images` converts the generated PNG with macOS `sips`; without it the committed
//! `text.jp2` and `text.avif` are left in place.

mod legacy;
mod odf;
mod ooxml;
mod pdf;
mod text;

use std::io::{Cursor, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// The sample document every text format tells in its own vocabulary.
pub(crate) mod sample {
    pub const TITLE: &str = "Quarterly Report";
    pub const AUTHOR: &str = "ferrocrawl xtask";
    pub const SUBJECT: &str = "Generated test document";
    pub const LINK: &str = "https://example.test/data";
    pub const SECTION_1: &str = "Highlights";
    pub const SECTION_2: &str = "Notes";
    pub const BULLETS: [&str; 2] = ["Subscriptions up", "Enterprise tier"];
    pub const STEPS: [&str; 2] = ["Review the numbers", "Publish the report"];
    pub const TABLE: [[&str; 3]; 3] = [
        ["Region", "Revenue", "Growth"],
        ["North", "1200", "8%"],
        ["South", "950", "15%"],
    ];
    /// Characters that must survive every format and be escaped in Markdown.
    pub const NOTE: &str = "Caf\u{e9} & na\u{ef}ve <markup> stay *literal*.";
}

/// XML-escape text content and attribute values.
pub(crate) fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Build a ZIP with the DOS-epoch timestamp. A `mimetype` entry is stored uncompressed, as
/// ODF and EPUB require; everything else is deflated.
pub(crate) fn zip(entries: &[(&str, Vec<u8>)]) -> Result<Vec<u8>> {
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let method = if *name == "mimetype" {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let options = SimpleFileOptions::default()
            .compression_method(method)
            .last_modified_time(zip::DateTime::default());
        writer
            .start_file(*name, options)
            .with_context(|| format!("starting zip entry {name}"))?;
        writer
            .write_all(data)
            .with_context(|| format!("writing zip entry {name}"))?;
    }
    Ok(writer.finish().context("finishing zip")?.into_inner())
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = dir.join(name);
    std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    println!("  {name:<16} {:>8} bytes", bytes.len());
    Ok(())
}

pub fn run(root: &Path, native_images: bool) -> Result<()> {
    let dir = root.join("fixtures").join("docs");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    println!("gen-doc-fixtures: writing {}", dir.display());

    write(&dir, "report.docx", &ooxml::docx(false)?)?;
    write(&dir, "report.docm", &ooxml::docx(true)?)?;
    write(&dir, "deck.pptx", &ooxml::pptx()?)?;
    write(&dir, "sales.xlsx", &ooxml::xlsx()?)?;
    write(&dir, "sales.xlsb", &legacy::xlsb()?)?;
    write(&dir, "sales.xls", &legacy::xls()?)?;
    write(&dir, "report.doc", &legacy::doc()?)?;
    write(&dir, "deck.ppt", &legacy::ppt()?)?;
    write(&dir, "report.odt", &odf::odt()?)?;
    write(&dir, "sales.ods", &odf::ods()?)?;
    write(&dir, "deck.odp", &odf::odp()?)?;
    write(&dir, "book.epub", &text::epub()?)?;
    write(&dir, "report.rtf", text::rtf().as_bytes())?;
    write(&dir, "page.html", text::html().as_bytes())?;
    write(&dir, "sales.csv", text::csv().as_bytes())?;
    write(&dir, "notes.txt", text::txt().as_bytes())?;
    write(&dir, "notes.md", text::markdown().as_bytes())?;

    write(&dir, "report.pdf", &pdf::report())?;
    let scan = pdf::render_scan_image()?;
    write(&dir, "scanned.pdf", &pdf::scanned(&scan)?)?;
    write(&dir, "mixed.pdf", &pdf::mixed(&scan)?)?;

    for (name, format) in [
        ("text.png", image::ImageFormat::Png),
        ("text.jpg", image::ImageFormat::Jpeg),
        ("text.gif", image::ImageFormat::Gif),
        ("text.bmp", image::ImageFormat::Bmp),
        ("text.tiff", image::ImageFormat::Tiff),
        ("text.webp", image::ImageFormat::WebP),
    ] {
        let mut out = Cursor::new(Vec::new());
        // GIF needs a palette-friendly colour type; the rest take 8-bit grey directly.
        let dynamic = image::DynamicImage::ImageLuma8(scan.clone());
        let dynamic = match format {
            image::ImageFormat::Gif => image::DynamicImage::ImageRgba8(dynamic.to_rgba8()),
            image::ImageFormat::WebP => image::DynamicImage::ImageRgb8(dynamic.to_rgb8()),
            _ => dynamic,
        };
        dynamic
            .write_to(&mut out, format)
            .with_context(|| format!("encoding {name}"))?;
        write(&dir, name, &out.into_inner())?;
    }

    if native_images {
        for (name, format) in [("text.jp2", "jp2"), ("text.avif", "avif")] {
            sips(&dir.join("text.png"), &dir.join(name), format)?;
            let size = std::fs::metadata(dir.join(name))
                .with_context(|| format!("reading {name}"))?
                .len();
            println!("  {name:<16} {size:>8} bytes (sips)");
        }
    } else {
        for name in ["text.jp2", "text.avif"] {
            if !dir.join(name).is_file() {
                bail!(
                    "{name} is missing; run `cargo xtask gen-doc-fixtures --native-images` on macOS to create it"
                );
            }
        }
        println!("  text.jp2, text.avif kept (regenerate with --native-images on macOS)");
    }
    Ok(())
}

/// Convert an image with macOS `sips` (no pure-Rust encoder exists for these formats).
fn sips(source: &Path, target: &Path, format: &str) -> Result<()> {
    let status = std::process::Command::new("sips")
        .args(["-s", "format", format])
        .arg(source)
        .arg("--out")
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()
        .context("running `sips` (macOS only)")?;
    if !status.success() {
        bail!("`sips` could not write {}", target.display());
    }
    Ok(())
}
