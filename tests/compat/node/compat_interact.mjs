// Compat check: @mendable/firecrawl-js interact and browser sessions through ferrocrawl (base
// URL changed only). Usage: node compat_interact.mjs <ferrocrawl-base-url> <target-url>; see
// compat_interact.py.
import assert from "node:assert/strict";
import Firecrawl from "@mendable/firecrawl-js";

const [base, target] = process.argv.slice(2);
const client = new Firecrawl({ apiKey: "fc-compat", apiUrl: base });

const doc = await client.scrape(target, { formats: ["markdown"], waitFor: 10 });
const id = doc.metadata.scrapeId;
let out = await client.interact(id, { code: "await page.title()" });
assert.deepEqual([out.success, out.result, out.exitCode, out.killed], [true, "Shop", 0, false]);
assert.match(out.cdpUrl, /^ws:/);
assert.match(out.liveViewUrl, /^http:/);
out = await client.interact(id, { prompt: "Buy the ring" });
assert.equal(out.output, "Bought it.");
out = await client.interact(id, { code: "await page.title()", language: "python", timeout: 60 });
assert.equal(out.result, "Bought");
assert.equal((await client.stopInteraction(id)).success, true);
await assert.rejects(() => client.stopInteraction(id), /not found/);

const session = await client.browser({ ttl: 120, activityTtl: 60, streamWebView: true });
assert.ok(session.id && session.cdpUrl && session.interactiveLiveViewUrl, JSON.stringify(session));
assert.ok(Date.parse(session.expiresAt) > Date.now());
// The SDK's default language is bash.
out = await client.browserExecute(session.id, { code: `agent-browser open ${target} && agent-browser get title`, timeout: 60 });
assert.ok(out.stdout.includes("Shop"), JSON.stringify(out));
const listed = await client.listBrowsers({ status: "active" });
assert.deepEqual(listed.sessions.map((s) => s.id), [session.id]);
const deleted = await client.deleteBrowser(session.id);
assert.ok(deleted.success && deleted.sessionDurationMs > 0 && deleted.creditsBilled >= 2, JSON.stringify(deleted));
assert.deepEqual((await client.listBrowsers({ status: "active" })).sessions, []);
console.log("ok");
