// Compat check: the pinned @mendable/firecrawl-js SDK works through ferrocrawl (base URL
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
  (err) => /llm/i.test(String(err?.message ?? err)),
  "a format that needs a model must fail explicitly without one",
);

const mapped = await client.map(target, { sitemap: "skip", search: "next", limit: 1 });
assert.equal(mapped.links.length, 1);
assert.ok(mapped.links[0].url.endsWith("/next"), JSON.stringify(mapped));

// The SDK's own polling and paging loops.
const job = await client.crawl(target, { limit: 5, sitemap: "skip", crawlEntireDomain: true, pollInterval: 1 });
assert.equal(job.status, "completed", JSON.stringify(job));
assert.deepEqual(job.data.map((d) => d.metadata.title).sort(), ["Compat Page", "Next Page"]);
const errors = await client.getCrawlErrors(job.id);
assert.deepEqual([errors.errors, errors.robotsBlocked], [[], []]);
assert.equal(await client.cancelCrawl(job.id), false, "a finished crawl cannot be cancelled");
assert.deepEqual((await client.getActiveCrawls()).crawls, []);

const batch = await client.batchScrape([target, target], { options: { formats: ["markdown"] }, pollInterval: 1 });
assert.equal(batch.status, "completed", JSON.stringify(batch));
assert.equal(batch.data.length, 2);
assert.ok(batch.data.every((d) => d.markdown.includes("Served through ferrocrawl")));
const first = await client.startBatchScrape([target], { idempotencyKey: "compat-js" });
const second = await client.startBatchScrape([target], { idempotencyKey: "compat-js" });
assert.equal(first.id, second.id);
console.log("node sdk scrape/map/crawl/batch: ok");
