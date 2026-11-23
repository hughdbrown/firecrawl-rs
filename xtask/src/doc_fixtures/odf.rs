//! OpenDocument fixtures: ODT, ODS and ODP.

use anyhow::Result;

use super::sample::{
    AUTHOR, BULLETS, LINK, NOTE, SECTION_1, SECTION_2, STEPS, SUBJECT, TABLE, TITLE,
};
use super::{esc, zip};

const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";
const NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
    xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
    xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
    xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
    xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" \
    xmlns:presentation=\"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0\" \
    xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
    xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
    xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
    xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\"";

fn meta() -> Vec<u8> {
    format!(
        "{XML}<office:document-meta {NS}><office:meta><dc:title>{}</dc:title>\
         <meta:initial-creator>{}</meta:initial-creator><dc:subject>{}</dc:subject>\
         <meta:keyword>report</meta:keyword><meta:keyword>quarterly</meta:keyword>\
         <dc:language>en-US</dc:language><meta:creation-date>2026-01-02T03:04:05</meta:creation-date>\
         </office:meta></office:document-meta>",
        esc(TITLE),
        esc(AUTHOR),
        esc(SUBJECT)
    )
    .into_bytes()
}

fn manifest(mime: &str) -> Vec<u8> {
    format!(
        "{XML}<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\">\
         <manifest:file-entry manifest:full-path=\"/\" manifest:media-type=\"{mime}\"/>\
         <manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\
         <manifest:file-entry manifest:full-path=\"meta.xml\" manifest:media-type=\"text/xml\"/>\
         </manifest:manifest>"
    )
    .into_bytes()
}

fn package(mime: &str, content: String) -> Result<Vec<u8>> {
    zip(&[
        ("mimetype", mime.as_bytes().to_vec()),
        ("META-INF/manifest.xml", manifest(mime)),
        ("content.xml", content.into_bytes()),
        ("meta.xml", meta()),
    ])
}

/// Automatic styles shared by the text fixtures: bold and italic spans, a bullet list and a
/// numbered list.
const AUTO_STYLES: &str = "<office:automatic-styles>\
    <style:style style:name=\"T1\" style:family=\"text\"><style:text-properties fo:font-weight=\"bold\"/></style:style>\
    <style:style style:name=\"T2\" style:family=\"text\"><style:text-properties fo:font-style=\"italic\"/></style:style>\
    <text:list-style style:name=\"L1\"><text:list-level-style-bullet text:level=\"1\" text:bullet-char=\"*\"/>\
    <text:list-level-style-bullet text:level=\"2\" text:bullet-char=\"-\"/></text:list-style>\
    <text:list-style style:name=\"L2\"><text:list-level-style-number text:level=\"1\"/></text:list-style>\
    </office:automatic-styles>";

fn table(name: &str) -> String {
    let mut out = format!(
        "<table:table table:name=\"{name}\"><table:table-column table:number-columns-repeated=\"3\"/>"
    );
    for row in TABLE {
        out.push_str("<table:table-row>");
        for cell in row {
            out.push_str(&format!(
                "<table:table-cell office:value-type=\"string\"><text:p>{}</text:p></table:table-cell>",
                esc(cell)
            ));
        }
        out.push_str("</table:table-row>");
    }
    out.push_str("</table:table>");
    out
}

pub(super) fn odt() -> Result<Vec<u8>> {
    let body = format!(
        "<text:h text:outline-level=\"1\">{title}</text:h>\
         <text:p>Revenue grew by <text:span text:style-name=\"T1\">12%</text:span> in the third quarter, driven by \
         <text:span text:style-name=\"T2\">new subscriptions</text:span>. See the \
         <text:a xlink:href=\"{LINK}\">full dataset</text:a>.</text:p>\
         <text:h text:outline-level=\"2\">{s1}</text:h>\
         <text:list text:style-name=\"L1\"><text:list-item><text:p>{b0}</text:p>\
         <text:list><text:list-item><text:p>{b1}</text:p></text:list-item></text:list></text:list-item></text:list>\
         <text:list text:style-name=\"L2\"><text:list-item><text:p>{o0}</text:p></text:list-item>\
         <text:list-item><text:p>{o1}</text:p></text:list-item></text:list>\
         {table}\
         <text:h text:outline-level=\"2\">{s2}</text:h>\
         <text:p>{note}<text:line-break/>Second<text:s text:c=\"2\"/>line.<office:annotation><text:p>REVIEW COMMENT</text:p></office:annotation></text:p>",
        title = esc(TITLE),
        s1 = esc(SECTION_1),
        b0 = esc(BULLETS[0]),
        b1 = esc(BULLETS[1]),
        o0 = esc(STEPS[0]),
        o1 = esc(STEPS[1]),
        table = table("Table1"),
        s2 = esc(SECTION_2),
        note = esc(NOTE),
    );
    package(
        "application/vnd.oasis.opendocument.text",
        format!(
            "{XML}<office:document-content {NS}>{AUTO_STYLES}<office:body><office:text>{body}</office:text></office:body></office:document-content>"
        ),
    )
}

pub(super) fn ods() -> Result<Vec<u8>> {
    // The first sheet ends the way spreadsheets written by office suites do: with cells and
    // rows "repeated" out to the grid limit. A reader must not expand them.
    let mut sales = String::from("<table:table table:name=\"Sales\">");
    for row in TABLE {
        sales.push_str("<table:table-row>");
        for (i, cell) in row.iter().enumerate() {
            if i > 0 && cell.chars().all(|c| c.is_ascii_digit()) {
                sales.push_str(&format!(
                    "<table:table-cell office:value-type=\"float\" office:value=\"{cell}\"><text:p>{cell}</text:p></table:table-cell>"
                ));
            } else {
                sales.push_str(&format!(
                    "<table:table-cell office:value-type=\"string\"><text:p>{}</text:p></table:table-cell>",
                    esc(cell)
                ));
            }
        }
        sales.push_str(
            "<table:table-cell table:number-columns-repeated=\"1021\"/></table:table-row>",
        );
    }
    sales.push_str(
        "<table:table-row table:number-rows-repeated=\"1048573\"><table:table-cell table:number-columns-repeated=\"1024\"/></table:table-row></table:table>",
    );
    let notes = format!(
        "<table:table table:name=\"Notes\"><table:table-row><table:table-cell table:number-columns-repeated=\"2\"/>\
         <table:table-cell office:value-type=\"string\"><text:p>{}</text:p></table:table-cell></table:table-row></table:table>",
        esc(NOTE)
    );
    package(
        "application/vnd.oasis.opendocument.spreadsheet",
        format!(
            "{XML}<office:document-content {NS}><office:body><office:spreadsheet>{sales}{notes}</office:spreadsheet></office:body></office:document-content>"
        ),
    )
}

pub(super) fn odp() -> Result<Vec<u8>> {
    let body = format!(
        "<draw:page draw:name=\"page1\">\
         <draw:frame presentation:class=\"title\"><draw:text-box><text:p>{title}</text:p></draw:text-box></draw:frame>\
         <draw:frame presentation:class=\"outline\"><draw:text-box><text:list text:style-name=\"L1\">\
         <text:list-item><text:p>{b0}</text:p><text:list><text:list-item><text:p>{b1}</text:p></text:list-item></text:list></text:list-item>\
         </text:list></draw:text-box></draw:frame>\
         <presentation:notes><draw:frame presentation:class=\"notes\"><draw:text-box><text:p>SPEAKER NOTES</text:p></draw:text-box></draw:frame></presentation:notes>\
         </draw:page>\
         <draw:page draw:name=\"page2\">\
         <draw:frame presentation:class=\"title\"><draw:text-box><text:p>{s1}</text:p></draw:text-box></draw:frame>\
         <draw:frame><draw:text-box><text:p>{note}</text:p></draw:text-box></draw:frame>\
         <draw:frame>{table}</draw:frame>\
         </draw:page>",
        title = esc(TITLE),
        b0 = esc(BULLETS[0]),
        b1 = esc(BULLETS[1]),
        s1 = esc(SECTION_1),
        note = esc(NOTE),
        table = table("Table1"),
    );
    package(
        "application/vnd.oasis.opendocument.presentation",
        format!(
            "{XML}<office:document-content {NS}>{AUTO_STYLES}<office:body><office:presentation>{body}</office:presentation></office:body></office:document-content>"
        ),
    )
}
