"""Compat check: firecrawl-py parse through ferrocrawl (base URL changed only).

Usage: uv run --locked python -I compat_parse.py <ferrocrawl-base-url> <fixtures/docs directory>
The server under test has no OCR models, so an image is an explicit error.
"""

import sys
from pathlib import Path

from firecrawl import Firecrawl
from firecrawl.v2.types import PDFParser, ScrapeOptions


def main():
    base, docs = sys.argv[1], Path(sys.argv[2])
    client = Firecrawl(api_key="fc-compat", api_url=base)

    formats = {f.format: f for f in client.get_parse_formats()}
    assert formats["pdf"].available and ".pdf" in formats["pdf"].extensions, formats["pdf"]
    assert "application/pdf" in formats["pdf"].mime_types, formats["pdf"]
    assert formats["png"].kind == "image" and not formats["png"].available, formats["png"]

    doc = client.parse(docs / "report.pdf")
    assert "Quarterly Report" in doc.markdown, doc.markdown
    assert doc.metadata.num_pages >= 1, doc.metadata

    doc = client.parse(
        (docs / "report.pdf").read_bytes(),
        filename="upload.bin",
        options=ScrapeOptions(
            formats=["markdown", "links"],
            parsers=[PDFParser(max_pages=1, pages=True, blocks=True)],
        ),
    )
    assert doc.metadata.num_pages == 1 and len(doc.pages) == 1, doc.metadata
    assert doc.blocks[0].status == "ok" and doc.blocks[0].items, doc.blocks

    with open(docs / "report.docx", "rb") as file:
        doc = client.parse(file, options=ScrapeOptions(formats=["markdown", "html"]))
    assert "Quarterly Report" in doc.markdown and "<h1" in doc.html, doc

    try:
        client.parse(docs / "text.png")
    except Exception as exc:  # noqa: BLE001 - the SDK raises its own error types
        assert "OCR" in str(exc), exc
    else:
        raise AssertionError("an image must fail explicitly without OCR models")

    print("python sdk parse: ok")


if __name__ == "__main__":
    main()
