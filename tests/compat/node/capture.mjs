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
];

for (const [name, call] of calls) {
  try {
    await call();
    console.log(`ok    ${name}`);
  } catch (err) {
    console.log(`error ${name}: ${err?.name}: ${String(err?.message).slice(0, 120)}`);
  }
}
