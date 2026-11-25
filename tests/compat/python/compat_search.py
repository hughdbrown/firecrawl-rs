"""Compat check: firecrawl-py search through ferrocrawl (base URL changed only).

Usage: uv run --locked python -I compat_search.py <ferrocrawl-base-url> <target-url>
The target is the first web and news result of the test's search provider; the second web
result is a page that can't be scraped.
"""

import sys

from firecrawl import Firecrawl
from firecrawl.v2.types import Document, ScrapeOptions
from firecrawl.v2.utils.error_handler import BadRequestError


def main():
    base, target = sys.argv[1], sys.argv[2]
    client = Firecrawl(api_key="fc-compat", api_url=base)

    found = client.search("ferrets", limit=2)
    assert [r.url for r in found.web][0] == target, found.web
    assert found.web[0].title == "First" and found.web[0].position == 1, found.web[0]
    assert found.web[0].description == "Provider snippet.", found.web[0]
    assert len(found.web) == 2 and found.news is None and found.images is None, found

    found = client.search("ferrets", sources=["news", "images"])
    assert found.web is None, found
    assert found.news[0].url == target and found.news[0].snippet == "Provider snippet.", found.news
    assert found.news[0].date == "2025-01-02T03:04:05Z", found.news[0]
    assert found.images[0].image_url == "https://img.example.com/1.png", found.images
    assert (found.images[0].image_width, found.images[0].image_height) == (640, 480), found.images

    found = client.search(
        "ferrets",
        sources=["web", "news"],
        scrape_options=ScrapeOptions(formats=["markdown", "links"]),
        tbs="qdr:y",
        location="Berlin,Germany",
        country="DE",
        ignore_invalid_urls=False,
        timeout=30000,
    )
    page = found.web[0]
    assert isinstance(page, Document), type(page)
    assert "Ferrets enjoy tunnels" in page.markdown, page.markdown
    assert page.metadata.status_code == 200 and page.metadata.source_url == target, page.metadata
    assert isinstance(found.news[0], Document), found.news[0]
    failed = found.web[1]
    assert not isinstance(failed, Document) and failed.title == "Second", failed
    assert "could not be scraped" in found.warning and "location" in found.warning, found.warning

    found = client.search("ferrets", categories=["pdf"])
    assert [(r.url, r.category) for r in found.web] == [("https://files.example.com/a.pdf", "pdf")]
    found = client.search("ferrets", include_domains=["files.example.com"])
    assert [r.url for r in found.web] == ["https://files.example.com/a.pdf"], found.web

    try:
        client.search("ferrets", categories=["github"])
    except BadRequestError as exc:
        assert exc.code == "CATEGORY_REMOVED" and "developer" in str(exc), exc
    else:
        raise AssertionError("a removed category must be refused")
    for arguments in ({"enterprise": ["zdr"]}, {"categories": ["developer"]}, {"tbs": "qdr:x"}):
        try:
            client.search("ferrets", **arguments)
        except Exception as exc:  # noqa: BLE001 - the SDK raises its own error types
            assert "ferrets" not in str(exc), exc
        else:
            raise AssertionError(f"{arguments} must fail explicitly")

    print("python sdk search: ok")


if __name__ == "__main__":
    main()
