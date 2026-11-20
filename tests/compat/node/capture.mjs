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
];

for (const [name, call] of calls) {
  try {
    await call();
    console.log(`ok    ${name}`);
  } catch (err) {
    console.log(`error ${name}: ${err?.name}: ${String(err?.message).slice(0, 120)}`);
  }
}
