// Drive the pinned @mendable/firecrawl-js SDK against the recording stub (M0a wire-fixture capture).
// Usage: node capture.mjs <base-url>
import Firecrawl from "@mendable/firecrawl-js";

const URL = "https://example.com";
const JOB = "019a0000-0000-7000-8000-000000000001";
const c = new Firecrawl({ apiKey: "fc-test", apiUrl: process.argv[2] });

const calls = [
  ["scrape", () => c.scrape(URL)],
  ["scrape_formats", () => c.scrape(URL, {
    formats: ["markdown", "html", { type: "json", prompt: "title" }],
    onlyMainContent: false,
    waitFor: 500,
    actions: [{ type: "wait", milliseconds: 100 }, { type: "click", selector: "#a" }],
  })],
  ["startCrawl", () => c.startCrawl(URL, { limit: 5, includePaths: ["/docs/.*"] })],
  ["getCrawlStatus", () => c.getCrawlStatus(JOB)],
  ["crawl_wait", () => c.crawl(URL, { limit: 2, pollInterval: 1 })],
  ["getCrawlErrors", () => c.getCrawlErrors(JOB)],
  ["cancelCrawl", () => c.cancelCrawl(JOB)],
  ["getActiveCrawls", () => c.getActiveCrawls()],
  ["crawlParamsPreview", () => c.crawlParamsPreview(URL, "only the blog")],
  ["map", () => c.map(URL, { search: "docs", limit: 10 })],
  ["search", () => c.search("ferrocrawl", { limit: 3 })],
  ["search_scrape", () => c.search("ferrocrawl", { sources: ["web", "news"], scrapeOptions: { formats: ["markdown"] } })],
  ["startBatchScrape", () => c.startBatchScrape([URL, URL + "/a"], { options: { formats: ["markdown"] } })],
  ["getBatchScrapeStatus", () => c.getBatchScrapeStatus(JOB)],
  ["batchScrape_wait", () => c.batchScrape([URL], { pollInterval: 1 })],
  ["getBatchScrapeErrors", () => c.getBatchScrapeErrors(JOB)],
  ["cancelBatchScrape", () => c.cancelBatchScrape(JOB)],
  ["startExtract", () => c.startExtract({ urls: [URL], prompt: "title" })],
  ["getExtractStatus", () => c.getExtractStatus(JOB)],
  ["startAgent", () => c.startAgent({ prompt: "find the title", urls: [URL] })],
  ["getAgentStatus", () => c.getAgentStatus(JOB)],
  ["getCreditUsage", () => c.getCreditUsage()],
  ["getTokenUsage", () => c.getTokenUsage()],
  ["getQueueStatus", () => c.getQueueStatus()],
  ["getConcurrency", () => c.getConcurrency()],
  // --- remaining SDK methods (M0a: every pinned method) ---
  ["agent_wait", () => c.agent({ prompt: "find the title", pollInterval: 1 })],
  ["cancelAgent", () => c.cancelAgent(JOB)],
  ["listAgents", () => c.listAgents()],
  ["getAgentTrace", () => c.getAgentTrace(JOB)],
  ["getAgentSnapshot", () => c.getAgentSnapshot(JOB, "snap-1")],
  ["getAgentThread", () => c.getAgentThread("thread-1")],
  ["extract_wait", () => c.extract({ urls: [URL], prompt: "title", pollInterval: 1 })],
  ["interact", () => c.interact(JOB, { prompt: "click the first link" })],
  ["scrapeExecute", () => c.scrapeExecute(JOB, { code: "await page.title()" })],
  ["stopInteraction", () => c.stopInteraction(JOB)],
  ["stopInteractiveBrowser", () => c.stopInteractiveBrowser(JOB)],
  ["deleteScrapeBrowser", () => c.deleteScrapeBrowser(JOB)],
  ["browser", () => c.browser()],
  ["browserExecute", () => c.browserExecute("sess-1", { code: "await page.title()" })],
  ["listBrowsers", () => c.listBrowsers()],
  ["deleteBrowser", () => c.deleteBrowser("sess-1")],
  ["parse", () => c.parse({ data: Buffer.from("hello"), filename: "a.txt", contentType: "text/plain" })],
  ["getParseFormats", () => c.getParseFormats()],
  ["createMonitor", () => c.createMonitor({ name: "m", schedule: { text: "every 30 minutes" }, targets: [{ type: "scrape", urls: [URL] }] })],
  ["listMonitors", () => c.listMonitors()],
  ["getMonitor", () => c.getMonitor(JOB)],
  ["updateMonitor", () => c.updateMonitor(JOB, { name: "renamed" })],
  ["runMonitor", () => c.runMonitor(JOB)],
  ["listMonitorChecks", () => c.listMonitorChecks(JOB)],
  ["getMonitorCheck", () => c.getMonitorCheck(JOB, JOB)],
  ["deleteMonitor", () => c.deleteMonitor(JOB)],
  ["research.searchPapers", () => c.research.searchPapers("protein folding")],
  ["research.getPaper", () => c.research.getPaper("arxiv:2101.00001")],
  ["research.getPaper_read", () => c.research.getPaper("arxiv:2101.00001", { query: "methods" })],
  ["research.similarPapers", () => c.research.similarPapers("arxiv:2101.00001", { intent: "similar methods" })],
  ["research.searchGithub", () => c.research.searchGithub("http client")],
  ["developerSearch", () => c.developerSearch("tokio runtime")],
  ["govSearch", () => c.govSearch("clean air act")],
  ["findTools", () => c.findTools()],
  ["feedback", () => c.feedback({ jobId: JOB, endpoint: "scrape", rating: "good" })],
  ["searchFeedback", () => c.searchFeedback(JOB, { rating: "good" })],
  ["alexandriaFeedback", () => c.alexandriaFeedback({ rating: "good", rationale: "fixture", requestedWebsite: { url: URL, requestedFunctionality: "fixture" } })],
  ["getCreditUsageHistorical", () => c.getCreditUsageHistorical(true)],
  ["getTokenUsageHistorical", () => c.getTokenUsageHistorical(true)],
  ["scrapeUrl_v1", () => c.scrapeUrl(URL)],
  ["crawlUrl_v1", () => c.crawlUrl(URL, {}, 1)],
  ["asyncCrawlUrl_v1", () => c.asyncCrawlUrl(URL)],
  ["checkCrawlStatus_v1", () => c.checkCrawlStatus(JOB)],
  ["checkCrawlErrors_v1", () => c.checkCrawlErrors(JOB)],
  ["mapUrl_v1", () => c.mapUrl(URL)],
  ["batchScrapeUrls_v1", () => c.batchScrapeUrls([URL], {}, 1)],
  ["asyncBatchScrapeUrls_v1", () => c.asyncBatchScrapeUrls([URL])],
  ["checkBatchScrapeStatus_v1", () => c.checkBatchScrapeStatus(JOB)],
  ["checkBatchScrapeErrors_v1", () => c.checkBatchScrapeErrors(JOB)],
  // --- v1 sub-client (c.v1): the legacy /v1 wire paths the pinned SDK still exposes (M19) ---
  // crawlUrlAndWatch / batchScrapeUrlsAndWatch need a WebSocket and only repeat the
  // status GETs already captured below by checkCrawlStatus/checkBatchScrapeStatus.
  ["v1_scrapeUrl", () => c.v1.scrapeUrl(URL)],
  ["v1_search", () => c.v1.search("ferrocrawl", { limit: 3 })],
  ["v1_crawlUrl", () => c.v1.crawlUrl(URL, {}, 1)],
  ["v1_asyncCrawlUrl", () => c.v1.asyncCrawlUrl(URL)],
  ["v1_checkCrawlStatus", () => c.v1.checkCrawlStatus(JOB)],
  ["v1_checkCrawlErrors", () => c.v1.checkCrawlErrors(JOB)],
  ["v1_cancelCrawl", () => c.v1.cancelCrawl(JOB)],
  ["v1_mapUrl", () => c.v1.mapUrl(URL)],
  ["v1_batchScrapeUrls", () => c.v1.batchScrapeUrls([URL], {}, 1)],
  ["v1_asyncBatchScrapeUrls", () => c.v1.asyncBatchScrapeUrls([URL])],
  ["v1_checkBatchScrapeStatus", () => c.v1.checkBatchScrapeStatus(JOB)],
  ["v1_checkBatchScrapeErrors", () => c.v1.checkBatchScrapeErrors(JOB)],
  ["v1_extract", () => c.v1.extract([URL], { prompt: "title" })],
  ["v1_asyncExtract", () => c.v1.asyncExtract([URL], { prompt: "title" })],
  ["v1_getExtractStatus", () => c.v1.getExtractStatus(JOB)],
  ["v1_deepResearch", () => c.v1.deepResearch("ferrocrawl wire protocol")],
  ["v1_asyncDeepResearch", () => c.v1.asyncDeepResearch("ferrocrawl wire protocol")],
  ["v1_checkDeepResearchStatus", () => c.v1.checkDeepResearchStatus(JOB)],
  ["v1_generateLLMsText", () => c.v1.generateLLMsText(URL)],
  ["v1_asyncGenerateLLMsText", () => c.v1.asyncGenerateLLMsText(URL)],
  ["v1_checkGenerateLLMsTextStatus", () => c.v1.checkGenerateLLMsTextStatus(JOB)],
  ["v1_getQueueStatus", () => c.v1.getQueueStatus()],
  ["v1_getCreditUsage", () => c.v1.getCreditUsage()],
  ["v1_getTokenUsage", () => c.v1.getTokenUsage()],
  ["v1_getCreditUsageHistorical", () => c.v1.getCreditUsageHistorical(true)],
  ["v1_getTokenUsageHistorical", () => c.v1.getTokenUsageHistorical(true)],
];

for (const [name, call] of calls) {
  try {
    await call();
    console.log(`ok    ${name}`);
  } catch (err) {
    console.log(`error ${name}: ${err?.name}: ${String(err?.message).slice(0, 120)}`);
  }
}

// Inventory assertion (M0a): every public method on the pinned client surface must appear in a
// capture call above, so "wire fixtures exist for every SDK method" cannot drift silently when
// the pinned version changes.
const SKIP = new Set([
  "isCloudService", "getVersion", "init", "resolveOrigin", // client bookkeeping; no request
  "prepareHeaders", "postRequest", "getRequest", "deleteRequest", // transport helpers
  "monitorJobStatus", "isRetryableError", "handleError",
  "watcher", // returns a polling helper; issues no request until awaited
  "crawlUrlAndWatch", "batchScrapeUrlsAndWatch", // WebSocket-only; repeat captured status GETs
]);
const surface = (obj, prefix) =>
  Object.getOwnPropertyNames(Object.getPrototypeOf(obj))
    .filter((n) => n !== "constructor" && !n.startsWith("_") && !SKIP.has(n) && typeof obj[n] === "function")
    .map((n) => prefix + n);

const inventory = [
  ...surface(c, "c."),
  ...surface(c.v1, "c.v1."),
  ...surface(c.research, "c.research."),
];
const exercised = new Set();
for (const [, call] of calls) {
  for (const m of call.toString().matchAll(/\bc(?:\.v1|\.research)?\.[A-Za-z_$][\w$]*(?=\()/g)) {
    exercised.add(m[0]);
  }
}
const missing = inventory.filter((m) => !exercised.has(m));
if (missing.length) {
  console.error(`capture gap: pinned client methods with no capture call: ${missing.join(", ")}`);
  process.exitCode = 1;
}
