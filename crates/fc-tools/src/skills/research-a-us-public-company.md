---
id: research-a-us-public-company
name: Research a US public company
description: Use to gather a sourced profile of a company listed in the United States, from its SEC filings, reported financial facts and encyclopedia entry.
version: 1
---

# Research a US public company

1. Find the company's CIK (ten digits with leading zeros). Search the web for
   "<company> CIK", or read it from a filing URL on sec.gov.
2. Run @sec-edgar/company/submissions with the CIK for its name, tickers, SIC code and the
   list of recent filings (form, filing date, accession number).
3. Run @sec-edgar/company/facts for reported figures. Read `us-gaap` concepts such as
   `Revenues`, `NetIncomeLoss` and `Assets`; each value carries its period and the filing it
   came from.
4. Run @wikipedia/summary for a plain-language description, and @wikidata/search for
   identifiers.
5. Report each figure with its period and its source filing. Do not mix fiscal years.
