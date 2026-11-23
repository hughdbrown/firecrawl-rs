// Compat check: the pinned @mendable/firecrawl-js SDK scrapes through ferrocrawl (base URL
// changed only). Usage: node compat_scrape.mjs <ferrocrawl-base-url> <target-url>
import assert from "node:assert/strict";
import Firecrawl from "@mendable/firecrawl-js";

const [base, target] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });

let doc = await client.scrape(target);
assert.ok(doc.markdown.includes("Served through ferrocrawl"), doc.markdown);
assert.ok(!doc.markdown.includes("Menu"), "main-content extraction should drop the nav");
assert.equal(doc.metadata.title, "Compat Page");
assert.equal(doc.metadata.statusCode, 200);
assert.equal(doc.metadata.sourceURL, target);

doc = await client.scrape(target, { formats: ["markdown", "links", "html", "rawHtml"], onlyMainContent: false });
assert.ok(doc.links.some((l) => l.endsWith("/next")), JSON.stringify(doc.links));
assert.ok(doc.rawHtml.includes("<nav>"), "rawHtml must be unmodified");
assert.ok(doc.markdown.includes("Menu"), "onlyMainContent=false keeps the nav");

await assert.rejects(
  () => client.scrape(target, { formats: ["summary"] }),
  (err) => /not implemented/i.test(String(err?.message ?? err)),
  "an unbuilt format must fail explicitly",
);

console.log("node sdk: ok");

const mapped = await client.map(target, { sitemap: "skip", search: "next", limit: 1 });
assert.equal(mapped.links.length, 1);
assert.ok(mapped.links[0].url.endsWith("/next"), JSON.stringify(mapped));
