//! Text-based fixtures: EPUB, RTF, HTML, CSV, plain text and Markdown.

use anyhow::Result;

use super::sample::{
    AUTHOR, BULLETS, LINK, NOTE, SECTION_1, SECTION_2, STEPS, SUBJECT, TABLE, TITLE,
};
use super::{esc, zip};

fn html_table() -> String {
    let mut out = String::from("<table>");
    for (i, row) in TABLE.iter().enumerate() {
        let tag = if i == 0 { "th" } else { "td" };
        out.push_str("<tr>");
        for cell in row {
            out.push_str(&format!("<{tag}>{}</{tag}>", esc(cell)));
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
    out
}

fn html_body() -> String {
    format!(
        "<h1>{title}</h1>\n<p>Revenue grew by <strong>12%</strong> in the third quarter, driven by \
         <em>new subscriptions</em>. See the <a href=\"{LINK}\">full dataset</a>.</p>\n\
         <h2>{s1}</h2>\n<ul><li>{b0}<ul><li>{b1}</li></ul></li></ul>\n\
         <ol><li>{o0}</li><li>{o1}</li></ol>\n{table}\n",
        title = esc(TITLE),
        s1 = esc(SECTION_1),
        b0 = esc(BULLETS[0]),
        b1 = esc(BULLETS[1]),
        o0 = esc(STEPS[0]),
        o1 = esc(STEPS[1]),
        table = html_table(),
    )
}

pub(super) fn html() -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n</head>\n<body>\n\
         <nav><a href=\"/\">Home</a></nav>\n<main>\n{}<h2>{}</h2>\n<p>{}</p>\n</main>\n</body>\n</html>\n",
        esc(TITLE),
        html_body(),
        esc(SECTION_2),
        esc(NOTE)
    )
}

pub(super) fn epub() -> Result<Vec<u8>> {
    let xhtml = |title: &str, body: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\">\n\
             <head><title>{}</title><link rel=\"stylesheet\" href=\"style.css\"/></head>\n<body>\n{body}</body>\n</html>\n",
            esc(title)
        )
        .into_bytes()
    };
    let chapter1 = xhtml(TITLE, &html_body());
    let chapter2 = xhtml(
        SECTION_2,
        &format!("<h2>{}</h2>\n<p>{}</p>\n", esc(SECTION_2), esc(NOTE)),
    );
    // The spine lists chapter 1 before chapter 2 although the manifest declares them in the
    // opposite order, and names a part that is not in the archive.
    let opf = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"id\">\
         <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:identifier id=\"id\">urn:uuid:00000000-0000-4000-8000-000000000000</dc:identifier>\
         <dc:title>{}</dc:title><dc:creator>{}</dc:creator><dc:language>en</dc:language>\
         <dc:description>{}</dc:description><dc:subject>report</dc:subject><dc:subject>quarterly</dc:subject></metadata>\
         <manifest><item id=\"c2\" href=\"text/chapter%202.xhtml\" media-type=\"application/xhtml+xml\"/>\
         <item id=\"c1\" href=\"text/chapter1.xhtml\" media-type=\"application/xhtml+xml\"/>\
         <item id=\"css\" href=\"text/style.css\" media-type=\"text/css\"/>\
         <item id=\"gone\" href=\"text/missing.xhtml\" media-type=\"application/xhtml+xml\"/></manifest>\
         <spine><itemref idref=\"c1\"/><itemref idref=\"c2\"/><itemref idref=\"gone\"/></spine></package>",
        esc(TITLE),
        esc(AUTHOR),
        esc(SUBJECT)
    );
    let container = "<?xml version=\"1.0\"?>\n<container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\">\
        <rootfiles><rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container>";
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        ("META-INF/container.xml", container.as_bytes().to_vec()),
        ("OEBPS/content.opf", opf.into_bytes()),
        ("OEBPS/text/chapter1.xhtml", chapter1),
        ("OEBPS/text/chapter 2.xhtml", chapter2),
        ("OEBPS/text/style.css", b"body { margin: 1em; }\n".to_vec()),
    ])
}

/// Escape text for RTF: backslash and braces are escaped, non-ASCII becomes a `\uN?` escape.
fn rtf_text(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\\' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii() => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    // RTF writes UTF-16 code units as signed 16-bit decimals.
                    out.push('\\');
                    out.push('u');
                    out.push_str(&(*unit as i16).to_string());
                    out.push('?');
                }
            }
        }
    }
    out
}

pub(super) fn rtf() -> String {
    let b = '\\';
    let mut out = String::new();
    out.push_str(&format!("{{{b}rtf1{b}ansi{b}ansicpg1252{b}deff0\n"));
    out.push_str(&format!("{{{b}fonttbl{{{b}f0{b}fswiss Helvetica;}}}}\n"));
    out.push_str(&format!("{{{b}colortbl;{b}red0{b}green0{b}blue0;}}\n"));
    out.push_str(&format!(
        "{{{b}stylesheet{{{b}s0 Normal;}}{{{b}s1{b}outlinelevel0 heading 1;}}{{{b}s2{b}outlinelevel1 heading 2;}}}}\n"
    ));
    out.push_str(&format!(
        "{{{b}info{{{b}title {}}}{{{b}author {}}}{{{b}subject {}}}{{{b}keywords report, quarterly}}}}\n",
        rtf_text(TITLE),
        rtf_text(AUTHOR),
        rtf_text(SUBJECT)
    ));
    out.push_str(&format!("{b}pard{b}s1 {}{b}par\n", rtf_text(TITLE)));
    out.push_str(&format!(
        "{b}pard Revenue grew by {{{b}b 12%}} in the third quarter, driven by {{{b}i new subscriptions}}. See the \
         {{{b}field{{{b}*{b}fldinst HYPERLINK \"{LINK}\"}}{{{b}fldrslt full dataset}}}}.{b}par\n"
    ));
    out.push_str(&format!("{b}pard{b}s2 {}{b}par\n", rtf_text(SECTION_1)));
    out.push_str(&format!(
        "{b}pard{{{b}listtext{b}tab {b}'95}}{b}ls1{b}ilvl0 {}{b}par\n",
        rtf_text(BULLETS[0])
    ));
    out.push_str(&format!(
        "{b}pard{{{b}listtext{b}tab {b}'95}}{b}ls1{b}ilvl1 {}{b}par\n",
        rtf_text(BULLETS[1])
    ));
    for row in TABLE {
        out.push_str(&format!(
            "{b}trowd{b}cellx2000{b}cellx4000{b}cellx6000{b}pard{b}intbl "
        ));
        for cell in row {
            out.push_str(&format!("{}{b}cell ", rtf_text(cell)));
        }
        out.push_str(&format!("{b}row\n"));
    }
    out.push_str(&format!("{b}pard{b}s2 {}{b}par\n", rtf_text(SECTION_2)));
    // The note once as Unicode escapes and once with code-page bytes for the accents.
    out.push_str(&format!(
        "{b}pard {}{b}line Second line.{b}par\n",
        rtf_text(NOTE)
    ));
    out.push_str(&format!(
        "{b}pard Caf{b}'e9 {b}endash  na{b}'efve again.{b}par\n"
    ));
    out.push_str(&format!("{{{b}pict{b}pngblip 89504e470d0a1a0a}}\n"));
    out.push_str("}\n");
    out
}

pub(super) fn csv() -> String {
    let mut out = String::new();
    for row in TABLE {
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }
    // Quoting, an embedded delimiter, an embedded quote and a multi-line field.
    out.push_str("\"East, coastal\",\"1,050\",\"said \"\"flat\"\"\"\r\n");
    out.push_str("West,700,\"two\nlines\"\r\n");
    out
}

pub(super) fn txt() -> String {
    format!(
        "{TITLE}\r\n\r\nRevenue grew by 12% in the third quarter.\r\n* not a list in plain text\r\n{NOTE}\r\n"
    )
}

pub(super) fn markdown() -> String {
    format!(
        "# {TITLE}\n\nRevenue grew by **12%** in the third quarter. See the [full dataset]({LINK}).\n\n## {SECTION_1}\n\n- {}\n  - {}\n\n| {} | {} | {} |\n| --- | --- | --- |\n| {} | {} | {} |\n",
        BULLETS[0],
        BULLETS[1],
        TABLE[0][0],
        TABLE[0][1],
        TABLE[0][2],
        TABLE[1][0],
        TABLE[1][1],
        TABLE[1][2],
    )
}
