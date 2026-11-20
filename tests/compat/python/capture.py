"""Drive the pinned firecrawl-py SDK against the recording stub (M0a wire-fixture capture).

Usage: uv run python -I capture.py <base-url>

Each call is attempted independently; SDK-side parsing errors against the stub are reported but
do not stop the capture (only the recorded requests matter).
"""

import sys

from firecrawl import Firecrawl

URL = "https://example.com"
JOB = "019a0000-0000-7000-8000-000000000001"


def main():
    c = Firecrawl(api_key="fc-test", api_url=sys.argv[1])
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
        ("get_queue_status", lambda: c.get_queue_status()),
        ("get_concurrency", lambda: c.get_concurrency()),
    ]
    for name, call in calls:
        try:
            call()
            print(f"ok    {name}")
        except Exception as exc:  # noqa: BLE001 - capture continues past SDK parsing errors
            print(f"error {name}: {type(exc).__name__}: {str(exc)[:120]}")


if __name__ == "__main__":
    main()
