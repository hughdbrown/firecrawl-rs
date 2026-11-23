//! OOXML fixtures: DOCX/DOCM, PPTX and XLSX, written as raw parts.

use anyhow::Result;

use super::sample::{
    AUTHOR, BULLETS, LINK, NOTE, SECTION_1, SECTION_2, STEPS, SUBJECT, TABLE, TITLE,
};
use super::{esc, zip};

const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const DOC_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn core_props() -> Vec<u8> {
    format!(
        "{XML}<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\">\
         <dc:title>{}</dc:title><dc:creator>{}</dc:creator><dc:subject>{}</dc:subject>\
         <cp:keywords>report, quarterly</cp:keywords><dc:language>en-US</dc:language>\
         <dcterms:created>2026-01-02T03:04:05Z</dcterms:created></cp:coreProperties>",
        esc(TITLE),
        esc(AUTHOR),
        esc(SUBJECT)
    )
    .into_bytes()
}

fn package_rels(main: &str) -> Vec<u8> {
    format!(
        "{XML}<Relationships xmlns=\"{REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{DOC_REL}/officeDocument\" Target=\"{main}\"/>\
         <Relationship Id=\"rId2\" Type=\"{REL_NS}/metadata/core-properties\" Target=\"docProps/core.xml\"/>\
         </Relationships>"
    )
    .into_bytes()
}

fn content_types(overrides: &[(&str, &str)]) -> Vec<u8> {
    let mut out = format!(
        "{XML}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
         <Default Extension=\"xml\" ContentType=\"application/xml\"/>"
    );
    for (part, content_type) in overrides {
        out.push_str(&format!(
            "<Override PartName=\"{part}\" ContentType=\"{content_type}\"/>"
        ));
    }
    out.push_str("</Types>");
    out.into_bytes()
}

// ---------------------------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------------------------

fn w_run(text: &str, props: &str) -> String {
    let props = if props.is_empty() {
        String::new()
    } else {
        format!("<w:rPr>{props}</w:rPr>")
    };
    format!(
        "<w:r>{props}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
        esc(text)
    )
}

fn w_para(props: &str, runs: &str) -> String {
    let props = if props.is_empty() {
        String::new()
    } else {
        format!("<w:pPr>{props}</w:pPr>")
    };
    format!("<w:p>{props}{runs}</w:p>")
}

fn w_list_item(num_id: u32, level: u32, text: &str) -> String {
    w_para(
        &format!(
            "<w:pStyle w:val=\"ListParagraph\"/><w:numPr><w:ilvl w:val=\"{level}\"/><w:numId w:val=\"{num_id}\"/></w:numPr>"
        ),
        &w_run(text, ""),
    )
}

pub(super) fn docx(macro_enabled: bool) -> Result<Vec<u8>> {
    let mut body = String::new();
    body.push_str(&w_para("<w:pStyle w:val=\"Heading1\"/>", &w_run(TITLE, "")));
    body.push_str(&w_para(
        "",
        &[
            w_run("Revenue grew by ", ""),
            w_run("12%", "<w:b/>"),
            w_run(" in the third quarter, driven by ", ""),
            w_run("new subscriptions", "<w:i/>"),
            w_run(". See the ", ""),
            format!(
                "<w:hyperlink r:id=\"rId9\">{}</w:hyperlink>",
                w_run("full dataset", "")
            ),
            w_run(".", ""),
        ]
        .concat(),
    ));
    body.push_str(&w_para(
        "<w:pStyle w:val=\"Heading2\"/>",
        &w_run(SECTION_1, ""),
    ));
    body.push_str(&w_list_item(1, 0, BULLETS[0]));
    body.push_str(&w_list_item(1, 1, BULLETS[1]));
    body.push_str(&w_list_item(2, 0, STEPS[0]));
    body.push_str(&w_list_item(2, 0, STEPS[1]));
    body.push_str("<w:tbl><w:tblPr/>");
    for row in TABLE {
        body.push_str("<w:tr>");
        for cell in row {
            body.push_str(&format!(
                "<w:tc><w:tcPr/>{}</w:tc>",
                w_para("", &w_run(cell, ""))
            ));
        }
        body.push_str("</w:tr>");
    }
    body.push_str("</w:tbl>");
    // A heading given by outline level rather than by style.
    body.push_str(&w_para(
        "<w:outlineLvl w:val=\"1\"/>",
        &w_run(SECTION_2, ""),
    ));
    body.push_str(&w_para(
        "",
        &[
            w_run(NOTE, ""),
            "<w:r><w:br/></w:r>".to_owned(),
            w_run("Second line.", ""),
            // Tracked deletion and a field instruction: neither is document text.
            "<w:del w:id=\"1\" w:author=\"x\"><w:r><w:delText>REMOVED</w:delText></w:r></w:del>"
                .to_owned(),
            "<w:r><w:instrText> PAGE </w:instrText></w:r>".to_owned(),
        ]
        .concat(),
    ));
    // A text box: the fallback repeats the choice and must not be read twice.
    body.push_str(
        "<w:p><w:r><mc:AlternateContent><mc:Choice Requires=\"wps\"><w:drawing><wps:txbx><w:txbxContent>\
         <w:p><w:r><w:t>Boxed aside.</w:t></w:r></w:p></w:txbxContent></wps:txbx></w:drawing></mc:Choice>\
         <mc:Fallback><w:pict><w:txbxContent><w:p><w:r><w:t>Boxed aside.</w:t></w:r></w:p></w:txbxContent></w:pict>\
         </mc:Fallback></mc:AlternateContent></w:r></w:p>",
    );
    let document = format!(
        "{XML}<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" \
         xmlns:r=\"{DOC_REL}\" xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\" \
         xmlns:wps=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\">\
         <w:body>{body}<w:sectPr/></w:body></w:document>"
    );
    let styles = format!(
        "{XML}<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/></w:style>\
         <w:style w:type=\"paragraph\" w:styleId=\"Heading1\"><w:name w:val=\"heading 1\"/><w:pPr><w:outlineLvl w:val=\"0\"/></w:pPr></w:style>\
         <w:style w:type=\"paragraph\" w:styleId=\"Heading2\"><w:name w:val=\"heading 2\"/><w:pPr><w:outlineLvl w:val=\"1\"/></w:pPr></w:style>\
         <w:style w:type=\"paragraph\" w:styleId=\"ListParagraph\"><w:name w:val=\"List Paragraph\"/></w:style>\
         </w:styles>"
    );
    let numbering = format!(
        "{XML}<w:numbering xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:abstractNum w:abstractNumId=\"0\"><w:lvl w:ilvl=\"0\"><w:numFmt w:val=\"bullet\"/></w:lvl>\
         <w:lvl w:ilvl=\"1\"><w:numFmt w:val=\"bullet\"/></w:lvl></w:abstractNum>\
         <w:abstractNum w:abstractNumId=\"1\"><w:lvl w:ilvl=\"0\"><w:numFmt w:val=\"decimal\"/></w:lvl></w:abstractNum>\
         <w:num w:numId=\"1\"><w:abstractNumId w:val=\"0\"/></w:num>\
         <w:num w:numId=\"2\"><w:abstractNumId w:val=\"1\"/></w:num></w:numbering>"
    );
    let document_rels = format!(
        "{XML}<Relationships xmlns=\"{REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{DOC_REL}/styles\" Target=\"styles.xml\"/>\
         <Relationship Id=\"rId2\" Type=\"{DOC_REL}/numbering\" Target=\"numbering.xml\"/>\
         <Relationship Id=\"rId9\" Type=\"{DOC_REL}/hyperlink\" Target=\"{LINK}\" TargetMode=\"External\"/>\
         </Relationships>"
    );
    let main_type = if macro_enabled {
        "application/vnd.ms-word.document.macroEnabled.main+xml"
    } else {
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"
    };
    zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                ("/word/document.xml", main_type),
                (
                    "/word/styles.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml",
                ),
                (
                    "/word/numbering.xml",
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml",
                ),
                (
                    "/docProps/core.xml",
                    "application/vnd.openxmlformats-package.core-properties+xml",
                ),
            ]),
        ),
        ("_rels/.rels", package_rels("word/document.xml")),
        ("word/document.xml", document.into_bytes()),
        ("word/styles.xml", styles.into_bytes()),
        ("word/numbering.xml", numbering.into_bytes()),
        ("word/_rels/document.xml.rels", document_rels.into_bytes()),
        ("docProps/core.xml", core_props()),
    ])
}

// ---------------------------------------------------------------------------------------------
// PPTX
// ---------------------------------------------------------------------------------------------

const P_NS: &str = "xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
                    xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
                    xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";

/// A shape. `placeholder` is the `<p:ph>` type (`None` for a free text box); paragraphs are
/// `(level, bold, text)`.
fn p_shape(id: u32, placeholder: Option<&str>, paragraphs: &[(u32, bool, &str)]) -> String {
    let ph = placeholder
        .map(|t| format!("<p:ph type=\"{t}\"/>"))
        .unwrap_or_default();
    let mut body = String::new();
    for (level, bold, text) in paragraphs {
        let ppr = if *level > 0 {
            format!("<a:pPr lvl=\"{level}\"/>")
        } else {
            String::new()
        };
        let rpr = if *bold {
            "<a:rPr b=\"1\"/>"
        } else {
            "<a:rPr/>"
        };
        body.push_str(&format!(
            "<a:p>{ppr}<a:r>{rpr}<a:t>{}</a:t></a:r></a:p>",
            esc(text)
        ));
    }
    format!(
        "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"Shape {id}\"/><p:cNvSpPr/><p:nvPr>{ph}</p:nvPr></p:nvSpPr>\
         <p:spPr/><p:txBody><a:bodyPr/>{body}</p:txBody></p:sp>"
    )
}

fn p_slide(shapes: &str) -> Vec<u8> {
    format!(
        "{XML}<p:sld {P_NS}><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
         <p:grpSpPr/>{shapes}</p:spTree></p:cSld></p:sld>"
    )
    .into_bytes()
}

pub(super) fn pptx() -> Result<Vec<u8>> {
    let mut table = String::from(
        "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"9\" name=\"Table\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>\
         <a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\"><a:tbl><a:tblGrid/>",
    );
    for row in TABLE {
        table.push_str("<a:tr h=\"1\">");
        for cell in row {
            table.push_str(&format!(
                "<a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>{}</a:t></a:r></a:p></a:txBody></a:tc>",
                esc(cell)
            ));
        }
        table.push_str("</a:tr>");
    }
    table.push_str("</a:tbl></a:graphicData></a:graphic></p:graphicFrame>");

    // The part named slide1.xml is the *second* slide: order comes from the presentation's
    // slide list, not from part names.
    let second = p_slide(
        &[
            p_shape(2, Some("title"), &[(0, false, SECTION_1)]),
            table,
            p_shape(4, None, &[(0, false, "Source: finance team")]),
            p_shape(5, Some("sldNum"), &[(0, false, "2")]),
        ]
        .concat(),
    );
    let first = p_slide(
        &[
            p_shape(2, Some("ctrTitle"), &[(0, false, TITLE)]),
            p_shape(
                3,
                Some("body"),
                &[
                    (0, false, BULLETS[0]),
                    (1, true, BULLETS[1]),
                    (0, false, NOTE),
                ],
            ),
            p_shape(5, Some("sldNum"), &[(0, false, "1")]),
        ]
        .concat(),
    );
    let notes = format!(
        "{XML}<p:notes {P_NS}><p:cSld><p:spTree>{}{}</p:spTree></p:cSld></p:notes>",
        p_shape(2, Some("sldImg"), &[]),
        p_shape(3, Some("body"), &[(0, false, "Mention the churn numbers.")]),
    );
    let presentation = format!(
        "{XML}<p:presentation {P_NS}><p:sldIdLst><p:sldId id=\"256\" r:id=\"rId2\"/><p:sldId id=\"257\" r:id=\"rId1\"/></p:sldIdLst></p:presentation>"
    );
    let presentation_rels = format!(
        "{XML}<Relationships xmlns=\"{REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{DOC_REL}/slide\" Target=\"slides/slide1.xml\"/>\
         <Relationship Id=\"rId2\" Type=\"{DOC_REL}/slide\" Target=\"slides/slide2.xml\"/>\
         </Relationships>"
    );
    let slide2_rels = format!(
        "{XML}<Relationships xmlns=\"{REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{DOC_REL}/notesSlide\" Target=\"../notesSlides/notesSlide1.xml\"/>\
         </Relationships>"
    );
    let slide_type = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
    zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/ppt/presentation.xml",
                    "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
                ),
                ("/ppt/slides/slide1.xml", slide_type),
                ("/ppt/slides/slide2.xml", slide_type),
                (
                    "/ppt/notesSlides/notesSlide1.xml",
                    "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml",
                ),
                (
                    "/docProps/core.xml",
                    "application/vnd.openxmlformats-package.core-properties+xml",
                ),
            ]),
        ),
        ("_rels/.rels", package_rels("ppt/presentation.xml")),
        ("ppt/presentation.xml", presentation.into_bytes()),
        (
            "ppt/_rels/presentation.xml.rels",
            presentation_rels.into_bytes(),
        ),
        ("ppt/slides/slide1.xml", second),
        ("ppt/slides/slide2.xml", first),
        ("ppt/slides/_rels/slide2.xml.rels", slide2_rels.into_bytes()),
        ("ppt/notesSlides/notesSlide1.xml", notes.into_bytes()),
        ("docProps/core.xml", core_props()),
    ])
}

// ---------------------------------------------------------------------------------------------
// XLSX
// ---------------------------------------------------------------------------------------------

pub(super) fn xlsx() -> Result<Vec<u8>> {
    let ns = "xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"";
    // Shared strings: the header row, the region names and the note.
    let shared: Vec<&str> = vec![
        TABLE[0][0],
        TABLE[0][1],
        TABLE[0][2],
        "Closed",
        "Final",
        TABLE[1][0],
        TABLE[2][0],
        NOTE,
    ];
    let mut sst = format!(
        "{XML}<sst {ns} count=\"{0}\" uniqueCount=\"{0}\">",
        shared.len()
    );
    for s in &shared {
        sst.push_str(&format!("<si><t>{}</t></si>", esc(s)));
    }
    sst.push_str("</sst>");

    // Sheet 1 mixes shared strings, integers, a fraction, a date (style 1), booleans, an
    // inline string and a formula with a cached value. Row 4 is empty.
    let sheet1 = format!(
        "{XML}<worksheet {ns}><dimension ref=\"A1:E5\"/><sheetData>\
         <row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"B1\" t=\"s\"><v>1</v></c><c r=\"C1\" t=\"s\"><v>2</v></c>\
         <c r=\"D1\" t=\"s\"><v>3</v></c><c r=\"E1\" t=\"s\"><v>4</v></c></row>\
         <row r=\"2\"><c r=\"A2\" t=\"s\"><v>5</v></c><c r=\"B2\"><v>1200</v></c><c r=\"C2\"><v>0.08</v></c>\
         <c r=\"D2\" s=\"1\"><v>45200</v></c><c r=\"E2\" t=\"b\"><v>1</v></c></row>\
         <row r=\"3\"><c r=\"A3\" t=\"s\"><v>6</v></c><c r=\"B3\"><v>950</v></c><c r=\"C3\"><v>0.15</v></c>\
         <c r=\"D3\" s=\"1\"><v>45201.5</v></c><c r=\"E3\" t=\"b\"><v>0</v></c></row>\
         <row r=\"5\"><c r=\"A5\" t=\"inlineStr\"><is><t>Total</t></is></c><c r=\"B5\"><f>SUM(B2:B3)</f><v>2150</v></c></row>\
         </sheetData></worksheet>"
    );
    let sheet2 = format!(
        "{XML}<worksheet {ns}><sheetData><row r=\"2\"><c r=\"B2\" t=\"s\"><v>7</v></c></row></sheetData></worksheet>"
    );
    let sheet3 = format!("{XML}<worksheet {ns}><sheetData/></worksheet>");
    let workbook = format!(
        "{XML}<workbook {ns} xmlns:r=\"{DOC_REL}\"><sheets>\
         <sheet name=\"Sales\" sheetId=\"1\" r:id=\"rId1\"/><sheet name=\"Notes\" sheetId=\"2\" r:id=\"rId2\"/>\
         <sheet name=\"Blank\" sheetId=\"3\" r:id=\"rId3\"/></sheets></workbook>"
    );
    let workbook_rels = format!(
        "{XML}<Relationships xmlns=\"{REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{DOC_REL}/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
         <Relationship Id=\"rId2\" Type=\"{DOC_REL}/worksheet\" Target=\"worksheets/sheet2.xml\"/>\
         <Relationship Id=\"rId3\" Type=\"{DOC_REL}/worksheet\" Target=\"worksheets/sheet3.xml\"/>\
         <Relationship Id=\"rId4\" Type=\"{DOC_REL}/sharedStrings\" Target=\"sharedStrings.xml\"/>\
         <Relationship Id=\"rId5\" Type=\"{DOC_REL}/styles\" Target=\"styles.xml\"/>\
         </Relationships>"
    );
    // Style 1 uses built-in number format 14 (a date).
    let styles = format!(
        "{XML}<styleSheet {ns}><fonts count=\"1\"><font/></fonts><fills count=\"1\"><fill/></fills>\
         <borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf/></cellStyleXfs>\
         <cellXfs count=\"2\"><xf numFmtId=\"0\"/><xf numFmtId=\"14\" applyNumberFormat=\"1\"/></cellXfs></styleSheet>"
    );
    let sheet_type = "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";
    zip(&[
        (
            "[Content_Types].xml",
            content_types(&[
                (
                    "/xl/workbook.xml",
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
                ),
                ("/xl/worksheets/sheet1.xml", sheet_type),
                ("/xl/worksheets/sheet2.xml", sheet_type),
                ("/xl/worksheets/sheet3.xml", sheet_type),
                (
                    "/xl/sharedStrings.xml",
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml",
                ),
                (
                    "/xl/styles.xml",
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml",
                ),
                (
                    "/docProps/core.xml",
                    "application/vnd.openxmlformats-package.core-properties+xml",
                ),
            ]),
        ),
        ("_rels/.rels", package_rels("xl/workbook.xml")),
        ("xl/workbook.xml", workbook.into_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.into_bytes()),
        ("xl/worksheets/sheet1.xml", sheet1.into_bytes()),
        ("xl/worksheets/sheet2.xml", sheet2.into_bytes()),
        ("xl/worksheets/sheet3.xml", sheet3.into_bytes()),
        ("xl/sharedStrings.xml", sst.into_bytes()),
        ("xl/styles.xml", styles.into_bytes()),
        ("docProps/core.xml", core_props()),
    ])
}
