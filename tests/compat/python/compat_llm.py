"""Compat check: the pinned firecrawl-py SDK's LLM features through ferrocrawl (base URL only).

Usage: uv run --locked python -I compat_llm.py <ferrocrawl-base-url> <target-url>
"""

import sys
import warnings

from firecrawl import Firecrawl
from pydantic import BaseModel


class Widget(BaseModel):
    name: str
    price: float


def main():
    base, target = sys.argv[1], sys.argv[2]
    client = Firecrawl(api_key="fc-compat", api_url=base)
    warnings.simplefilter("ignore", DeprecationWarning)
    schema = Widget.model_json_schema()

    doc = client.scrape(target, formats=[{"type": "json", "schema": schema, "prompt": "the widget"}, "summary"])
    assert doc.json["name"] == "Ferro Widget" and doc.json["price"] == 19.99, doc.json
    assert doc.summary == "A forged bottle opener.", doc.summary
    # The SDK also accepts a pydantic model class as the schema.
    doc = client.scrape(target, formats=[{"type": "json", "schema": Widget}])
    assert doc.json["price"] == 19.99, doc.json

    result = client.extract(urls=[target, "ftp://bad"], prompt="the widget", schema=schema,
                            show_sources=True, poll_interval=1)
    assert result.status == "completed" and result.success, result
    assert result.data["name"] == "Ferro Widget", result
    assert result.sources["/name"] == [target], result.sources
    assert result.tokens_used > 0 and result.expires_at is not None, result

    started = client.start_extract(urls=[target], prompt="the widget")
    assert started.id, started
    assert client.get_extract_status(started.id).status in ("processing", "completed")

    failed = client.extract(urls=[target + "-missing"], prompt="p", poll_interval=1)
    assert failed.status == "failed" and "no page could be read" in failed.error, failed

    params = client.crawl_params_preview(target, "only the blog")
    assert params.include_paths[0] == "^/blog/.*" and params.limit == 3, params

    try:
        client.extract(urls=[target], prompt="p", enable_web_search=True)
    except Exception as exc:  # noqa: BLE001 - the SDK raises its own error types
        assert "web search" in str(exc).lower(), exc
    else:
        raise AssertionError("web search without a provider must fail explicitly")
    print("ok")


if __name__ == "__main__":
    main()
