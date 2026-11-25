# Upstream fixtures

Response shapes were recorded with a few manual, unauthenticated requests on 2026-11-24 and then
trimmed. Tests never contact these services.

| Files | Content | Terms |
|---|---|---|
| `openalex_*.json` | Recorded, trimmed (abstracts cut to 40 words) | OpenAlex data is CC0 |
| `arxiv_*.xml` | Recorded | arXiv descriptive metadata is CC0 |
| `uniprot_*.json` | Recorded, trimmed | UniProt Consortium, https://www.uniprot.org, CC BY 4.0; fields removed |
| `ecfr.json`, `federal_register.json`, `govinfo.json` | Recorded, trimmed | US government works, public domain |
| `europepmc*`, `github_*`, `courtlistener_*`, `semantic_scholar.json` | **Synthetic**, in the recorded shape | Upstream text (abstracts, issue bodies, editorial data) is not ours to redistribute |
| `congress_bill.json` | Recorded 2026-11-25 with api.data.gov's `DEMO_KEY`, trimmed | US government works, public domain |
| `providers/*.json` | Recorded 2026-11-25, one request per bundled provider endpoint, trimmed (lists cut, maintainer contacts and long descriptions removed) | Wikipedia CC BY-SA 4.0; Wikidata, OpenAlex CC0; crates.io, npm, PyPI, GitHub public registry metadata; SEC, World Bank (CC BY 4.0) public data; Open-Meteo CC BY 4.0 |
