// Compat check: @mendable/firecrawl-js search through ferrocrawl (base URL changed only).
// Usage: node compat_search.mjs <ferrocrawl-base-url> <target-url>; see compat_search.py.
import assert from "node:assert/strict";
import Firecrawl from "@mendable/firecrawl-js";

const [base, target] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });

let found = await client.search("ferrets", { limit: 2 });
assert.equal(found.web.length, 2);
assert.equal(found.web[0].url, target);
assert.equal(found.web[0].title, "First");
assert.equal(found.web[0].description, "Provider snippet.");
assert.equal(found.news, undefined);

found = await client.search("ferrets", { sources: ["news", { type: "images" }] });
assert.equal(found.news[0].snippet, "Provider snippet.");
assert.equal(found.news[0].date, "2025-01-02T03:04:05Z");
assert.equal(found.images[0].imageUrl, "https://img.example.com/1.png");
assert.deepEqual([found.images[0].imageWidth, found.images[0].imageHeight], [640, 480]);

found = await client.search("ferrets", {
  scrapeOptions: { formats: ["markdown", "links"] },
  safe: true,
  timeout: 30000,
});
assert.ok(found.web[0].markdown.includes("Ferrets enjoy tunnels"), JSON.stringify(found.web[0]));
assert.equal(found.web[0].metadata.statusCode, 200);
assert.equal(found.web[1].markdown, undefined);
assert.match(found.web[1].metadata.error, /^[A-Z_]+: /);
assert.match(found.warning, /could not be scraped/);

found = await client.search("ferrets", { categories: ["pdf"] });
assert.deepEqual(found.web.map((r) => [r.url, r.category]), [["https://files.example.com/a.pdf", "pdf"]]);

await assert.rejects(() => client.search("ferrets", { categories: ["github"] }), /removed/);
await assert.rejects(() => client.search("ferrets", { enterprise: ["zdr"] }), /not enabled/);

// The SDK drops the job ID from its result, so take one from the API.
const response = await fetch(`${base}/v2/search`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ query: "ferrets" }),
});
const { id } = await response.json();
const request = { rating: "good", valuableSources: [{ url: target, reason: "on point" }] };
const first = await client.searchFeedback(id, request);
assert.equal(first.success, true);
assert.equal(first.alreadySubmitted, false);
const second = await client.searchFeedback(id, request);
assert.equal(second.feedbackId, first.feedbackId);
assert.equal(second.alreadySubmitted, true);
await assert.rejects(() => client.searchFeedback(id, { rating: "good" }), /needs/);
await assert.rejects(
  () => client.searchFeedback("019a0000-0000-7000-8000-000000000001", request),
  /not found/i,
);
console.log("node sdk search: ok");
