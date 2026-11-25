# Specialized indexes and the tool registry (M15, M16)

Conflicts: C-011 and C-120 to C-129 in `docs/CONFLICTS.md`.

Crates: `fc-index` (research, proteins, developer, gov, local index), `fc-tools` (providers,
library, skills), `fc-net::PoliteClient` (the client of every upstream), routes in
`fc-server/src/index.rs` and `fc-server/src/tools.rs`, wire types in `fc-wire/src/index.rs` and
`fc-wire/src/tools.rs`.

Data comes from free public APIs and from the operator's own crawls. The response shapes are the
contract's; the coverage is not Firecrawl's (PROMPT.md §11).

## Indexes

| Endpoint | Sources |
|---|---|
| `GET /v2/search/research/papers` | OpenAlex, arXiv, Europe PMC; Semantic Scholar with a key |
| `GET /v2/search/research/papers/{id}` | metadata from the same; with `query`, passages from the full text (Europe PMC XML, the arXiv PDF or an open-access PDF, read by the parser process that scrapes use) |
| `GET /v2/search/research/papers/{id}/similar` | the OpenAlex citation graph; Europe PMC for PubMed seeds |
| `GET /v2/search/research/proteins` | UniProt (reviewed Swiss-Prot entries): found, ambiguous or not found |
| `GET`, `POST /v2/search/developer` | GitHub issues, merged pull requests, READMEs and skills; the local index |
| `GET`, `POST /v2/search/gov` | eCFR, Federal Register, CourtListener; GovInfo and Congress.gov with a key; the local index |

- `categories: ["developer"]` and `["gov"]` on `POST /v2/search` are answered by the same indexes.
- Sources are asked concurrently. One that fails is named in `warning`; the request fails (502,
  or 504 when all timed out) only when every source failed. `indexes.deadline_secs` bounds a
  request.
- Every upstream call goes through `PoliteClient`: a base URL from configuration only, a minimum
  interval per service, a response cache per principal, a size limit, no redirect to another
  origin, and a pause after the service reports its limit. Open-access PDFs are third-party URLs
  and go through `TargetFetcher` like any scrape.
- **Congress.gov** has no word search. It answers for the bills a query names (`H.R. 3684`,
  `S. 5`, `H.J.Res. 7`, at most three), in the Congress the query names (`117th Congress`) or
  the current one. GovInfo covers bill text.
- **Local index** (`indexes.local`): pages of the hosts listed in `indexes.local.sources` are
  indexed (tantivy, BM25) as crawl, batch-scrape and extract jobs read them, never under zero data
  retention or `storeInCache: false`. A page belongs to the principal that crawled it and is only returned to that principal; pages expire after `retention_hours`. The writer
  takes the index lock only while it has pages to write, so a `serve` and an `mcp` process share
  one directory.

## Tool registry

A provider is a set of GET endpoints of one JSON API, declared as data. The bundled providers
(`crates/fc-tools/src/providers.toml`) and the operator's (`[[tools.providers]]`) use one format:
options with types, `requires_one_of`, `pagination`, the response key that holds the records.

Bundled: `wikipedia`, `wikidata`, `openalex`, `crates-io`, `npm`, `pypi`, `github`, `sec-edgar`,
`open-meteo`, `open-meteo-geocoding`, `world-bank`, and `fred` (off until `tools.fred_key` is
set). A provider with an empty base URL, without the key it needs, or listed in
`tools.disabled_providers` is not in the catalogue.

| Surface | Behavior |
|---|---|
| `POST /v2/scrape` with `alexandria` | One call or 1 to 10. Only `timeout`, `origin`, `integration` beside it (400). `data.alexandria[]` holds `data` or `error` per call, in order; `creditsCost` is 0 |
| `x-request-id` | 1 to 128 of letters, digits, `.` `_` `:` `-` (400 otherwise), echoed. A finished request with the same body is replayed with its `scrape_id`; a different body is 409 `duplicate_request`; a running one is 409 `request_in_flight`. Scoped to the principal, kept for `storage.job_retention_hours` |
| `POST /v2/scrape` with `domainTools: true` | `data.tools`: tools whose provider covers the page's host; `toolDetail` defaults to `summary` |
| `POST /v2/search` with the `alexandria` source | `data.tools` by the query's words; alone, nothing is searched and `creditsUsed` is 0 |
| `POST /v2/search` with the `skills` source | `data.skills`: cards of the bundled skills (`source: "official"`) and the caller's own (`source: "provider"`, `provider: "team"`) that share a word with the query. The pinned SDKs send this source; the pinned OpenAPI document does not have it |
| `POST /v2/search` with `domainTools` | tools for the websites of the web results; on by default with the `alexandria` source. `toolDetail` defaults to `compact` |
| `firecrawl` / `find-tools` | `FindToolsOptions` and `FindToolsData`: levels `providers`, `groups` (`provider/first-part-of-the-capability`), `tools`; `next` calls for entries and pages |
| `firecrawl` / `library` | `{command}`: a pipeline of `ls cat grep find head tail wc sort uniq cut tr sed jq xargs` over an in-memory tree; answers `{stdout, stderr, exitCode, truncated}` |
| `firecrawl` / `create-skill`, `update-skill` | the principal's skills, with optimistic versions (`baseVersion`) and `tools.max_skills` |
| `firecrawl` / `search/auto`, `enrich/auto`, `jobs/auto` | the MCP composites, emulated on web search, scrape and JSON extraction; every answer has `emulated: true`. See below |

Errors of one call are in its `error.code`: `unknown_provider`, `unknown_capability`,
`invalid_options`, `unsupported_option`, `timeout`, `rate_limited`, `upstream_unauthorized`,
`upstream_not_found`, `upstream_error`, `upstream_unreachable`, `upstream_invalid`,
`search_failed`, `conflict`, `skill_not_found`, `skill_limit_reached`, `internal_error`.

Tools are refused with 403 when `tools.enabled` is false and with zero data retention.

### Composites

`search/auto` and `jobs/auto` return web results as rows; `enrich/auto` the best three per person or
company. With a model (`[llm]`), the shared runtime also reads pages, and `extraction` is `model`
instead of `not_configured`:

| Call | Pages read | Added to the row |
|---|---|---|
| `search/auto`, `jobs/auto` by query or company | the first 5 results | `details` (null when the page is not about one person, company or posting) |
| `enrich/auto` | each subject's results in order, until one is about it | `profile` and `profile_url` |
| `jobs/auto` with `url` or `urls` | every posting | `details`, beside `description` |

Pages are fetched like any scrape (egress policy, robots.txt); nothing the model writes is fetched.
A page or model failure is its row's `details_error` or `profile_error`. Reading stops at nine
tenths of the call's `timeout` (default 60 s), so a slow model costs details, not the answer: give a
larger `timeout` with a slow one. The schema has no contact field, and no free text about a person or
company that could carry one; a model answer with anything else is refused as a whole.

### The library tree

- `/library/README.md`, `/library/<category>/README.md`, `/library/<category>/<provider>/README.md`
- `/library/<category>/<provider>/<capability>.md`: the contract (options, `requiresOneOf`,
  pagination, response, an example call)
- `/examples/<provider>/<capability>.json`: the example call
- `/library/skills/INDEX`, `/library/skills/firecrawl/<id>/SKILL.md` (bundled),
  `/library/skills/team/<slug>/SKILL.md` (the caller's)

The interpreter never starts a process and reads no real file. Any shell syntax other than
pipes and quotes (`;`, `&&`, `>`, `<`, `$`, backticks) is refused with exit code 2. Limits: 16
commands per pipeline, 256 commands from `xargs`, 64 KiB of output.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `indexes.github_token`, `api_data_gov_key`, `courtlistener_token`, `semantic_scholar_key`, `openalex_key` | empty | optional keys; `api_data_gov_key` turns on GovInfo and Congress.gov |
| `indexes.user_agent` | `fetch.user_agent` | user agent for upstream APIs |
| `indexes.timeout_secs` / `deadline_secs` | 15 / 30 | one upstream call / one index request |
| `indexes.min_interval_ms` | 100 | added to each service's own minimum |
| `indexes.cache_ttl_secs` / `cache_entries` | 3600 / 2048 | response cache |
| `indexes.base_urls.*` | the public services | `openalex`, `arxiv`, `europepmc`, `semantic_scholar`, `uniprot`, `github`, `ecfr`, `federal_register`, `courtlistener`, `govinfo`, `congress`; empty turns a source off |
| `indexes.local.dir` | empty (off) | directory of the local index |
| `indexes.local.retention_hours` / `max_page_bytes` | 720 / 524288 | |
| `indexes.local.sources[]` | none | `{id, kind = "developer" \| "gov", hosts, path_prefixes, jurisdiction}` |
| `tools.enabled` | true | off: 403 for every tool request |
| `tools.disabled_providers` | none | provider IDs |
| `tools.max_skills` | 200 | per principal |
| `tools.fred_key`, `tools.sec_user_agent` | empty | |
| `tools.base_urls.*` | the public services | `wikipedia`, `wikidata`, `crates_io`, `npm`, `pypi`, `sec_edgar`, `open_meteo`, `open_meteo_geocoding`, `fred`, `world_bank`; `github` and `openalex` use `indexes.base_urls` |
| `tools.providers[]` | none | the operator's providers, in the format of `providers.toml` (`key_header` or `key_param` carries `key`) |

## Deviations

- **Provider-routed URLs** (LinkedIn pages answered by enrichment providers, the
  `THIRD_PARTY_DATA_*` errors) and provider terms are not built: no free provider serves them, and
  PROMPT.md M16 does not list them. A LinkedIn URL is scraped like any other URL.
- **Composites** are public web pages, not database records: filters become search words,
  `headcount` and `founded_year` are reported in `unapplied_filters`, contact fields in
  `unavailable_fields`, and `count_only`, `cursor`, `provider`, `group_by`, `boards_only` and
  `include_description` answer `unsupported_option`.
- **Tool matching** by query is lexical (rarer words count more), not by embeddings.
- **`jq`** in the library supports paths, `[]`, pipes, `keys` and `length`.
- A call's `timeout` is at most 300000 ms.
- A call's `version` may only be `1` or `latest`.
- `domainTools` is an option of `POST /v2/scrape` and `POST /v2/search` only, as in the contract;
  inside `scrapeOptions` it is a 400.
- An `x-request-id` whose run died is taken over after its timeout plus five seconds, so the
  contract's 503 `request_unresolved` is never needed.
- Every bundled provider endpoint was called once against the live service on 2026-11-25
  (Congress.gov with `DEMO_KEY`), and the tests replay those trimmed responses
  (`fixtures/upstream/providers/`). FRED needs a key and was not called: its two paths follow
  the published API documentation and are tested against a synthetic response only.

## Tests

- `cargo nextest run -p fc-index` (upstream fixtures in wiremock), `-p fc-net --test polite`
- `cargo nextest run -p fc-server --test index --test tools` (routes against the contract;
  composites with a scripted model)
- `cargo nextest run -p fc-tools -p fc-store` (interpreter, contracts, skills, request IDs)
- `cargo nextest run -p ferrocrawl --test index` (CLI commands and MCP tools through the binary)
