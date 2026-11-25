// Compat check: @mendable/firecrawl-js provider calls and tool discovery through ferrocrawl.
// Usage: node compat_tools.mjs <ferrocrawl-base-url> <target-url>; see compat_tools.py.
import assert from "node:assert/strict";
import Firecrawl from "@mendable/firecrawl-js";

const [base, target] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });

const call = { provider: "npm", capability: "package", options: { name: "express" } };
const ran = await client.scrape({ alexandria: call, requestId: "js-compat-1" });
assert.equal(ran.requestId, "js-compat-1");
assert.equal(ran.creditsCost, 0);
assert.equal(ran.alexandria[0].data.version, "5.1.0");
assert.equal(ran.alexandria[0].upstreamStatus, 200);
const again = await client.scrape({ alexandria: call, requestId: "js-compat-1" });
assert.equal(again.scrapeId, ran.scrapeId);

const many = await client.scrape({ alexandria: [call, { provider: "nope", capability: "x" }] });
assert.equal(many.alexandria[1].error.code, "unknown_provider");

const browse = { provider: "firecrawl", capability: "find-tools", options: { providers: ["npm"] } };
const page = (await client.scrape({ alexandria: browse })).alexandria[0].data;
assert.deepEqual([page.level, page.total], ["tools", 2]);

let found = await client.search("npm packages", { sources: ["alexandria"] });
assert.equal(found.web, undefined);
assert.deepEqual([found.tools[0].provider, found.tools[0].capability], ["npm", "search"]);
found = await client.search("find and run a data tool", { sources: [{ type: "skills" }] });
assert.equal(found.skills[0].id, "find-and-run-a-tool");

const doc = await client.scrape(target, { formats: ["markdown"], domainTools: true });
assert.ok(doc.markdown.includes("Ferrets enjoy tunnels"));
assert.deepEqual(doc.tools, []);
