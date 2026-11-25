// Compat check: @mendable/firecrawl-js parse through ferrocrawl (base URL changed only).
// Usage: node compat_parse.mjs <ferrocrawl-base-url> <fixtures/docs directory>; see compat_parse.py.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import Firecrawl from "@mendable/firecrawl-js";

const [base, docs] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });
const file = (name) => ({ data: readFileSync(join(docs, name)), filename: name });

const formats = Object.fromEntries((await client.getParseFormats()).map((f) => [f.format, f]));
assert.equal(formats.pdf.available, true);
assert.ok(formats.pdf.extensions.includes(".pdf") && formats.pdf.mimeTypes.includes("application/pdf"));
assert.deepEqual([formats.png.kind, formats.png.available], ["image", false]);

let doc = await client.parse(file("report.pdf"));
assert.ok(doc.markdown.includes("Quarterly Report"), doc.markdown);
assert.ok(doc.metadata.numPages >= 1);

doc = await client.parse(
  { data: readFileSync(join(docs, "report.pdf")), filename: "upload.bin" },
  { formats: ["markdown", "links"], parsers: [{ type: "pdf", maxPages: 1, pages: true, blocks: true }] },
);
assert.equal(doc.metadata.numPages, 1);
assert.equal(doc.pages.length, 1);
assert.equal(doc.blocks[0].status, "ok");

doc = await client.parse(file("report.docx"), { formats: ["markdown", "html"] });
assert.ok(doc.markdown.includes("Quarterly Report") && doc.html.includes("<h1"), JSON.stringify(doc));

await assert.rejects(() => client.parse(file("text.png")), /OCR/);
console.log("node sdk parse: ok");
