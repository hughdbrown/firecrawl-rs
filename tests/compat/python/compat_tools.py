"""Compat check: firecrawl-py provider calls and tool discovery through ferrocrawl.

Usage: uv run --locked python -I compat_tools.py <ferrocrawl-base-url> <target-url>
The test's npm provider answers for the package `express`; the target is a page to scrape.
"""

import sys

from firecrawl import Firecrawl


def main():
    base, target = sys.argv[1], sys.argv[2]
    client = Firecrawl(api_key="fc-compat", api_url=base)

    call = {"provider": "npm", "capability": "package", "options": {"name": "express"}}
    ran = client.scrape(alexandria=call, request_id="py-compat-1")
    assert ran.request_id == "py-compat-1" and ran.scrape_id, ran
    assert ran.credits_cost == 0 and len(ran.alexandria) == 1, ran
    first = ran.alexandria[0]
    assert first.ok and (first.provider, first.capability) == ("npm", "package"), first
    assert first.data["version"] == "5.1.0" and first.upstream_status == 200, first
    again = client.scrape(alexandria=call, request_id="py-compat-1")
    assert again.scrape_id == ran.scrape_id, (again, ran)

    many = client.scrape(alexandria=[call, {"provider": "nope", "capability": "x"}])
    assert many.alexandria[0].ok and not many.alexandria[1].ok, many
    assert many.alexandria[1].error.code == "unknown_provider", many.alexandria[1]

    browse = {"provider": "firecrawl", "capability": "find-tools", "options": {"providers": ["npm"]}}
    page = client.scrape(alexandria=browse).alexandria[0].data
    assert page["level"] == "tools" and page["total"] == 2, page

    found = client.search("npm packages", sources=["alexandria"])
    assert found.web is None, found
    assert (found.tools[0].provider, found.tools[0].capability) == ("npm", "search"), found.tools
    found = client.search("find and run a data tool", sources=["skills"])
    assert found.skills[0].id == "find-and-run-a-tool" and found.skills[0].source == "official", found

    doc = client.scrape(target, formats=["markdown"], domain_tools=True, tool_detail="full")
    assert "Ferrets enjoy tunnels" in doc.markdown and doc.tools == [], doc


if __name__ == "__main__":
    main()
