"""Compat check: the pinned firecrawl-py SDK works through ferrocrawl (base URL changed only).

Usage: uv run --locked python -I compat_scrape.py <ferrocrawl-base-url> <target-url>
"""

import sys

from firecrawl import Firecrawl


def main():
    base, target = sys.argv[1], sys.argv[2]
    client = Firecrawl(api_key="fc-compat", api_url=base)

    doc = client.scrape(target)
    assert "Served through ferrocrawl" in (doc.markdown or ""), doc.markdown
    assert "Menu" not in doc.markdown, "main-content extraction should drop the nav"
    assert doc.metadata.title == "Compat Page", doc.metadata
    assert doc.metadata.status_code == 200, doc.metadata
    assert doc.metadata.source_url == target, doc.metadata

    doc = client.scrape(target, formats=["markdown", "links", "html", "rawHtml"], only_main_content=False)
    assert any(link.endswith("/next") for link in (doc.links or [])), doc.links
    assert "<nav>" in (doc.raw_html or ""), "rawHtml must be unmodified"
    assert "Menu" in doc.markdown, "onlyMainContent=false keeps the nav"

    try:
        client.scrape(target, formats=["summary"])
    except Exception as exc:  # noqa: BLE001 - the SDK raises its own error types
        assert "not implemented" in str(exc).lower(), exc
    else:
        raise AssertionError("an unbuilt format must fail explicitly, not succeed")

    mapped = client.map(target, sitemap="skip", search="next", limit=1)
    assert len(mapped.links) == 1, mapped
    assert mapped.links[0].url.endswith("/next"), mapped

    # The SDK's own polling and paging loops.
    job = client.crawl(target, limit=5, sitemap="skip", crawl_entire_domain=True, poll_interval=1)
    assert job.status == "completed", job
    assert sorted(d.metadata.title for d in job.data) == ["Compat Page", "Next Page"], job.data
    errors = client.get_crawl_errors(job.id)
    assert errors.errors == [] and errors.robots_blocked == [], errors
    assert client.cancel_crawl(job.id) is False, "a finished crawl cannot be cancelled"
    assert client.get_active_crawls().crawls == []

    batch = client.batch_scrape([target, target], formats=["markdown"], poll_interval=1)
    assert batch.status == "completed" and len(batch.data) == 2, batch
    assert all("Served through ferrocrawl" in d.markdown for d in batch.data), batch.data
    started = client.start_batch_scrape(["http://", target], idempotency_key="compat-py")
    again = client.start_batch_scrape(["http://", target], idempotency_key="compat-py")
    assert started.id == again.id and started.invalid_urls == ["http://"], (started, again)

    print("python sdk scrape/map/crawl/batch: ok")


if __name__ == "__main__":
    main()
