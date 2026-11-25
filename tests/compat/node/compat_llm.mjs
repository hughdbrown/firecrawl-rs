// Compat check: the pinned JS SDK's LLM features through ferrocrawl (base URL changed only).
// Usage: node compat_llm.mjs <ferrocrawl-base-url> <target-url>
import assert from "node:assert/strict";
import { Firecrawl } from "@mendable/firecrawl-js";

const [base, target] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });
const schema = {
  type: "object",
  properties: { name: { type: "string" }, price: { type: "number" } },
  required: ["name", "price"],
};

const doc = await client.scrape(target, { formats: [{ type: "json", schema, prompt: "the widget" }, "summary"] });
assert.deepEqual(doc.json, { name: "Ferro Widget", price: 19.99 });
assert.equal(doc.summary, "A forged bottle opener.");

const result = await client.extract({ urls: [target], prompt: "the widget", schema, showSources: true, pollInterval: 1 });
assert.equal(result.status, "completed", JSON.stringify(result));
assert.equal(result.data.name, "Ferro Widget");
assert.deepEqual(result.sources["/name"], [target]);

const started = await client.startExtract({ urls: [target], prompt: "the widget" });
assert.ok(started.id);
const status = await client.getExtractStatus(started.id);
assert.ok(["processing", "completed"].includes(status.status));

const params = await client.crawlParamsPreview(target, "only the blog");
assert.equal(params.includePaths[0], "^/blog/.*");
assert.equal(params.limit, 3);
console.log("ok");
