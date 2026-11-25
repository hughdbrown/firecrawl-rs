"""Compat check: firecrawl-py interact and browser sessions through ferrocrawl (base URL changed
only).

Usage: uv run --locked python -I compat_interact.py <ferrocrawl-base-url> <target-url>
The target is a page titled "Shop" that containers can reach; the test's model buys from it.
"""

import sys

from firecrawl import Firecrawl


def main():
    base, target = sys.argv[1], sys.argv[2]
    client = Firecrawl(api_key="fc-compat", api_url=base)

    doc = client.scrape(target, formats=["markdown"], wait_for=10)
    scrape_id = doc.metadata.scrape_id
    out = client.interact(scrape_id, code="await page.title()")
    assert out.success and out.result == "Shop" and out.exit_code == 0 and not out.killed, out
    assert out.live_view_url.startswith("http://"), out
    out = client.interact(scrape_id, prompt="Buy the ring")
    assert out.output == "Bought it.", out
    out = client.interact(scrape_id, code="await page.title()", language="python", timeout=60)
    assert out.result == "Bought", out
    assert client.stop_interaction(scrape_id).success

    session = client.browser(ttl=120, activity_ttl=60, stream_web_view=True)
    assert session.id and session.cdp_url and session.live_view_url, session
    out = client.browser_execute(
        session.id, f"agent-browser open {target} && agent-browser get title", timeout=60
    )
    assert "Shop" in out.stdout, out
    listed = client.list_browsers(status="active")
    assert [s.id for s in listed.sessions] == [session.id], listed
    deleted = client.delete_browser(session.id)
    assert deleted.success and deleted.session_duration_ms > 0, deleted
    assert client.list_browsers(status="active").sessions == []
    print("ok")


main()
