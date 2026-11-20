"""Drive the pinned firecrawl-py SDK against the recording stub (M0a wire-fixture capture).

Usage: uv run python -I capture.py <base-url>

Each call is attempted independently; SDK-side parsing errors against the stub are reported but
do not stop the capture (only the recorded requests matter).
"""

import re
import sys
from pathlib import Path

from firecrawl import Firecrawl, V1FirecrawlApp
from firecrawl.v2 import FirecrawlClient as V2FirecrawlClient

URL = "https://example.com"
JOB = "019a0000-0000-7000-8000-000000000001"


def main():
    c = Firecrawl(api_key="fc-test", api_url=sys.argv[1])
    v1 = c.v1  # the unified client's legacy sub-client (V1Proxy over V1FirecrawlApp)
    v1app = V1FirecrawlApp(api_key="fc-test", api_url=sys.argv[1])  # top-level v1 export
    calls = [
        ("scrape", lambda: c.scrape(URL)),
        ("scrape_formats", lambda: c.scrape(
            URL,
            formats=["markdown", "html", {"type": "json", "prompt": "title"}],
            only_main_content=False,
            wait_for=500,
            actions=[{"type": "wait", "milliseconds": 100}, {"type": "click", "selector": "#a"}],
        )),
        ("start_crawl", lambda: c.start_crawl(URL, limit=5, include_paths=["/docs/.*"])),
        ("get_crawl_status", lambda: c.get_crawl_status(JOB)),
        ("crawl_wait", lambda: c.crawl(URL, limit=2, poll_interval=1)),
        ("get_crawl_errors", lambda: c.get_crawl_errors(JOB)),
        ("cancel_crawl", lambda: c.cancel_crawl(JOB)),
        ("active_crawls", lambda: c.active_crawls()),
        ("crawl_params_preview", lambda: c.crawl_params_preview(URL, "only the blog")),
        ("map", lambda: c.map(URL, search="docs", limit=10)),
        ("search", lambda: c.search("ferrocrawl", limit=3)),
        ("search_scrape", lambda: c.search("ferrocrawl", sources=["web", "news"], scrape_options={"formats": ["markdown"]})),
        ("start_batch_scrape", lambda: c.start_batch_scrape([URL, URL + "/a"], formats=["markdown"])),
        ("get_batch_scrape_status", lambda: c.get_batch_scrape_status(JOB)),
        ("batch_scrape_wait", lambda: c.batch_scrape([URL], poll_interval=1)),
        ("get_batch_scrape_errors", lambda: c.get_batch_scrape_errors(JOB)),
        ("cancel_batch_scrape", lambda: c.cancel_batch_scrape(JOB)),
        ("start_extract", lambda: c.start_extract(urls=[URL], prompt="title")),
        ("get_extract_status", lambda: c.get_extract_status(JOB)),
        ("start_agent", lambda: c.start_agent(prompt="find the title", urls=[URL])),
        ("get_agent_status", lambda: c.get_agent_status(JOB)),
        ("get_credit_usage", lambda: c.get_credit_usage()),
        ("get_token_usage", lambda: c.get_token_usage()),
        # Not re-bound on the unified client; reachable through the public .v2 proxy.
        ("get_credit_usage_historical", lambda: c.v2.get_credit_usage_historical(by_api_key=True)),
        ("get_token_usage_historical", lambda: c.v2.get_token_usage_historical(by_api_key=True)),
        ("get_queue_status", lambda: c.get_queue_status()),
        ("get_concurrency", lambda: c.get_concurrency()),
        # --- remaining SDK methods (M0a: every pinned method) ---
        ("agent_wait", lambda: c.agent(prompt="find the title", poll_interval=1)),
        ("cancel_agent", lambda: c.cancel_agent(JOB)),
        ("list_agents", lambda: c.list_agents()),
        ("get_agent_trace", lambda: c.get_agent_trace(JOB)),
        ("get_agent_snapshot", lambda: c.get_agent_snapshot(JOB, "snap-1")),
        ("get_agent_thread", lambda: c.get_agent_thread("thread-1")),
        ("extract_wait", lambda: c.extract(urls=[URL], prompt="title", poll_interval=1)),
        ("wait_crawl", lambda: c.wait_crawl(JOB, poll_interval=1)),
        ("get_crawl_status_page", lambda: c.get_crawl_status_page(sys.argv[1] + "/v2/crawl/" + JOB + "?skip=1")),
        ("get_batch_scrape_status_page", lambda: c.get_batch_scrape_status_page(sys.argv[1] + "/v2/batch/scrape/" + JOB + "?skip=1")),
        ("get_active_crawls", lambda: c.get_active_crawls()),
        ("interact", lambda: c.interact(JOB, prompt="click the first link")),
        ("scrape_execute", lambda: c.scrape_execute(JOB, code="await page.title()")),
        ("stop_interaction", lambda: c.stop_interaction(JOB)),
        ("stop_interactive_browser", lambda: c.stop_interactive_browser(JOB)),
        ("delete_scrape_browser", lambda: c.delete_scrape_browser(JOB)),
        ("browser", lambda: c.browser()),
        ("browser_execute", lambda: c.browser_execute("sess-1", code="await page.title()")),
        ("list_browsers", lambda: c.list_browsers()),
        ("delete_browser", lambda: c.delete_browser("sess-1")),
        ("parse", lambda: c.parse(b"hello", filename="a.txt", content_type="text/plain")),
        ("get_parse_formats", lambda: c.get_parse_formats()),
        ("create_monitor", lambda: c.create_monitor(
            name="m", schedule={"text": "every 30 minutes"}, targets=[{"type": "scrape", "urls": [URL]}])),
        ("list_monitors", lambda: c.list_monitors()),
        ("get_monitor", lambda: c.get_monitor(JOB)),
        ("update_monitor", lambda: c.update_monitor(JOB, name="renamed")),
        ("run_monitor", lambda: c.run_monitor(JOB)),
        ("list_monitor_checks", lambda: c.list_monitor_checks(JOB)),
        ("get_monitor_check", lambda: c.get_monitor_check(JOB, JOB)),
        ("delete_monitor", lambda: c.delete_monitor(JOB)),
        ("search_papers", lambda: c.search_papers("protein folding")),
        ("inspect_paper", lambda: c.inspect_paper("arxiv:2101.00001")),
        ("read_paper", lambda: c.read_paper("arxiv:2101.00001", "methods")),
        ("related_papers", lambda: c.related_papers("arxiv:2101.00001", "similar methods")),
        ("search_github", lambda: c.search_github("http client")),
        ("developer_search", lambda: c.developer_search("tokio runtime")),
        ("gov_search", lambda: c.gov_search("clean air act")),
        ("find_tools", lambda: c.find_tools()),
        ("scrape_alexandria", lambda: c.scrape_alexandria([{"provider": "fred", "capability": "series/observations"}])),
        ("alexandria_feedback", lambda: c.alexandria_feedback({"rating": "good", "rationale": "fixture", "requested_website": {"url": URL, "requested_functionality": "fixture"}})),
        ("scrape_url_v1", lambda: c.scrape_url(URL)),
        ("crawl_url_v1", lambda: c.crawl_url(URL, poll_interval=1)),
        ("async_crawl_url_v1", lambda: c.async_crawl_url(URL)),
        ("check_crawl_status_v1", lambda: c.check_crawl_status(JOB)),
        ("check_crawl_errors_v1", lambda: c.check_crawl_errors(JOB)),
        ("map_url_v1", lambda: c.map_url(URL)),
        ("batch_scrape_urls_v1", lambda: c.batch_scrape_urls([URL], poll_interval=1)),
        ("async_batch_scrape_urls_v1", lambda: c.async_batch_scrape_urls([URL])),
        ("check_batch_scrape_status_v1", lambda: c.check_batch_scrape_status(JOB)),
        ("check_batch_scrape_errors_v1", lambda: c.check_batch_scrape_errors(JOB)),
        # --- v1 sub-client: the legacy /v1 wire paths the pinned SDK still exposes (M19) ---
        # c.v1 proxies the V1FirecrawlApp methods the unified client re-exports.
        ("v1_scrape_url", lambda: v1.scrape_url(URL)),
        ("v1_crawl_url", lambda: v1.crawl_url(URL, poll_interval=1)),
        ("v1_async_crawl_url", lambda: v1.async_crawl_url(URL)),
        ("v1_check_crawl_status", lambda: v1.check_crawl_status(JOB)),
        ("v1_map_url", lambda: v1.map_url(URL)),
        ("v1_batch_scrape_urls", lambda: v1.batch_scrape_urls([URL], poll_interval=1)),
        ("v1_async_batch_scrape_urls", lambda: v1.async_batch_scrape_urls([URL])),
        ("v1_extract", lambda: v1.extract(urls=[URL], prompt="title")),
        ("v1_deep_research", lambda: v1.deep_research("ferrocrawl wire protocol")),
        ("v1_generate_llms_text", lambda: v1.generate_llms_text(URL)),
        # The proxy stops here; the rest of V1FirecrawlApp's public surface is captured
        # through the top-level export (identical wire: same class, same origin default).
        # crawl_url_and_watch / batch_scrape_urls_and_watch need a WebSocket and only
        # repeat the status GETs already captured by check_crawl_status.
        ("v1_search", lambda: v1app.search("ferrocrawl", limit=3)),
        ("v1_check_crawl_errors", lambda: v1app.check_crawl_errors(JOB)),
        ("v1_cancel_crawl", lambda: v1app.cancel_crawl(JOB)),
        ("v1_check_batch_scrape_status", lambda: v1app.check_batch_scrape_status(JOB)),
        ("v1_check_batch_scrape_errors", lambda: v1app.check_batch_scrape_errors(JOB)),
        ("v1_async_extract", lambda: v1app.async_extract(urls=[URL], prompt="title")),
        ("v1_get_extract_status", lambda: v1app.get_extract_status(JOB)),
        ("v1_async_deep_research", lambda: v1app.async_deep_research("ferrocrawl wire protocol")),
        ("v1_check_deep_research_status", lambda: v1app.check_deep_research_status(JOB)),
        ("v1_async_generate_llms_text", lambda: v1app.async_generate_llms_text(URL)),
        ("v1_check_generate_llms_text_status", lambda: v1app.check_generate_llms_text_status(JOB)),
        ("v1_get_credit_usage", lambda: v1app.get_credit_usage()),
        ("v1_get_token_usage", lambda: v1app.get_token_usage()),
        ("v1_get_credit_usage_historical", lambda: v1app.get_credit_usage_historical(by_api_key=True)),
        ("v1_get_token_usage_historical", lambda: v1app.get_token_usage_historical(by_api_key=True)),
    ]
    for name, call in calls:
        try:
            call()
            print(f"ok    {name}")
        except Exception as exc:  # noqa: BLE001 - capture continues past SDK parsing errors
            print(f"error {name}: {type(exc).__name__}: {str(exc)[:120]}")

    # Inventory assertion (M0a): every public method on the pinned client surface must appear in
    # a capture call above, so "wire fixtures exist for every SDK method" cannot drift silently
    # when the pinned version changes.
    src = Path(__file__).read_text()
    v2_exercised = set(re.findall(r"\bc(?:\.v2)?\.(\w+)\(", src))
    v1_exercised = set(re.findall(r"\b(?:c\.v1|v1app|v1)\.(\w+)\(", src))
    skip_v2 = {"watcher"}  # returns a polling helper; issues no request until awaited
    skip_v1 = {"crawl_url_and_watch", "batch_scrape_urls_and_watch"}  # WebSocket-only
    v2_inventory = (
        {n for n in dir(c) if not n.startswith("_") and callable(getattr(c, n, None))}
        | {n for n in dir(V2FirecrawlClient) if not n.startswith("_") and callable(getattr(V2FirecrawlClient, n, None))}
    ) - skip_v2
    v1_inventory = {n for n in dir(v1app) if not n.startswith("_") and callable(getattr(v1app, n, None))} - skip_v1
    missing = sorted(v2_inventory - v2_exercised) + sorted(v1_inventory - v1_exercised)
    if missing:
        raise SystemExit(f"capture gap: pinned client methods with no capture call: {', '.join(missing)}")


if __name__ == "__main__":
    main()
