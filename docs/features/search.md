# Search (M10)

`POST /v2/search`, `POST /v2/search/{jobId}/feedback`, and search-engine results in `POST /v2/map`.
Contract: `spec/raw/v2-openapi.json` (`/search`, `/search/{jobId}/feedback`) and
`spec/raw/features-search.mdx`.

## Quick start

```text
just searxng-up            # SearXNG on 127.0.0.1:8888, pinned by digest, JSON enabled
just searxng-down          # stop and remove it
```

```toml
[search]
searxng_url = "http://127.0.0.1:8888"
```

`ferrocrawl doctor` reports every configured provider. The SearXNG probe asks for JSON without a
query, so no search engine is contacted. `searxng-up port=… name=…` change the defaults.

## Providers

| Provider | Client | Answers | Time ranges it applies itself |
|---|---|---|---|
| `searxng` (default) | `ServiceClient` | web, news, images | day, week, month, year |
| `duckduckgo` (optional fallback) | `TargetFetcher` (egress policy applies) | web | day, week, month, year, custom dates |

1. `search.provider` is asked first.
2. `search.fallback` (`none` by default; `duckduckgo` sends queries to a third party) is asked when
   the first provider fails, finds nothing usable after filtering, or doesn't answer that kind of
   query.
3. If a fallback answered after a failure, the response has a `warning` naming the failure.
4. If no provider answered, the search fails with 503 `SERVICE_UNAVAILABLE` naming each problem.
   One failing source among several is a `warning` and an empty group.
5. An `enterprise` search asks the first provider only.

The DuckDuckGo provider obeys the site's robots.txt, including `Crawl-delay`, and fails when
robots.txt is unavailable. A DuckDuckGo challenge (HTTP 202 or a challenge page) is reported as a failure. It is never solved,
and the request is never retried on another proxy tier. SearXNG's own query syntax (`!bang`,
`!!external`, `:language`, `<timeout`) is neutralized, and a SearXNG redirect to another site is
refused. Provider errors shown to callers never contain the query.

Results are de-duplicated (scheme, `www.`, trailing slash and fragment ignored) and, when several
queries are merged, ranked by reciprocal rank fusion.

## Request fields

| Field | Behavior |
|---|---|
| `query` | 1 to 500 characters |
| `limit` | Per source, 1 to 100, default 10. At most `search.max_pages` provider pages are read |
| `sources` | `web` (with its own `tbs`, `location`), `news`, `images`; names or objects. A repeated source is a 400. `alexandria` and `exchange`: `FEATURE_NOT_IMPLEMENTED` until M16 |
| `categories` | `research` and `pdf` filter web results and label them; `developer` and `gov` come from the specialized index. `github`: 400 `CATEGORY_REMOVED` |
| `includeDomains`, `excludeDomains` | Sent as `site:` / `-site:` and enforced on the results. Bare hostnames only, at most 100, so no entry can inject query operators |
| `tbs` | `qdr:h\|d\|w\|m\|y`, `cdr:1,cd_min:M/D/YYYY,cd_max:M/D/YYYY` (either bound may be missing), `sbd:1`, combined with commas. Anything else is a 400. Web only |
| `country` | ISO 3166-1 alpha-2; selects the provider's locale. An unmapped country gives a `warning` |
| `location` | Emulated by adding it to the query, with a `warning` |
| `safe` | SafeSearch strict (`true`) or off |
| `highlights` | Default true: see below |
| `ignoreInvalidURLs` | Drops URLs the other endpoints would reject (scheme, userinfo, port, egress policy), before `limit` |
| `timeout` | Whole operation, default 60 s. 408 if the search phase outlasts it. Pages not scraped in time are per-result errors |
| `scrapeOptions` | Every scrape option except `changeTracking` and `lockdown` (400, as documented) |
| `enterprise` | `zdr`, `anon` (and `default`, which changes nothing) |
| `domainTools: true`, `toolDetail`, `threatProtection` | `FEATURE_NOT_IMPLEMENTED` |

**Images.** `imagesize:WxH` and `larger:WxH` are taken out of the query and applied to the results.
An image of unknown size never matches.

**Dates.** A result whose known date is outside the range is dropped. When the provider could not
apply the range itself (hour and custom ranges on SearXNG), results without a date are dropped too,
with a `warning` giving the number. With `sbd:1`, undated results follow the dated ones, with a
`warning`.

**Scraping.** Requested by a `scrapeOptions` object that has content and does not say `formats: []`.
Web and news results are scraped, `search.scrape_concurrency` at a time, through the same pipeline
as `/v2/scrape` (egress policy, robots.txt, cache, redaction). A page that can't be scraped keeps
its title, description and URL, has `metadata.error` (`CODE: message`), and adds a `warning`. Each
scraped result has a `metadata.scrapeId` that `GET /v2/scrape/{jobId}` accepts.

**Highlights** replace `description` (web) or `snippet` (news) with the page's passages that match
the query. They come from the page scraped in the same request, or from the caller's own scrape
cache. Nothing is fetched for a highlight; otherwise the provider's text is returned. Hosted
Firecrawl has an index of page text to draw on, so it returns highlights more often.

**Credits.** 2 per 10 results over all sources, rounded up (10 under `zdr`; none for `gov`), plus 1
per scraped page or PDF page. They are counted, never enforced.

## Retention

| Search | Stored |
|---|---|
| Ordinary | ID, principal, query and result counts for `storage.job_retention_hours` (for feedback); scraped results as by `/v2/scrape` |
| `enterprise: ["zdr"]` or `["anon"]` | Nothing about the search. Its scrapes run under zero data retention (content-free record only) |
| `scrapeOptions.zeroDataRetention` | As above, without the `enterprise` provider rules |

What the provider keeps is outside ferrocrawl's control, so `zdr` needs the operator's statement
`search.zdr_safe = true` and `anon` needs `search.anon_safe = true`. Otherwise the request is a 403.
No caller identity is ever sent to a provider. The provider (or the engines behind SearXNG) does see
the server's IP address unless the operator routes it elsewhere.

## Feedback

Validated against the contract, including the signal each rating needs (good: a valuable source or
result; partial: one of those or missing content; bad: missing content or a suggestion). The first
submission per search is kept; a later one returns the same `feedbackId` with
`alreadySubmitted: true`. Valuable positions beyond what a group returned are dropped. Unknown,
expired, foreign and zero-data-retention searches are the same 404. Kept for
`search.feedback_retention_days`. Refund fields are always zero. 403 and 409 are never returned.
`feedbackErrorCode` is `INVALID_BODY`, `SEARCH_NOT_FOUND` or `INTERNAL`.

## Map

`SearchMapSupplement` adds up to 50 results of `<search> site:<host>` to a map, as the last source,
unless `sitemap` is `only`. A failing or slow provider (`search.map_supplement_timeout_ms`) adds
nothing and never fails the map. The host is not sent to a search engine when it is an IP address,
a single label, a special-use or private suffix (`.local`, `.internal`, `.lan`, `.corp`, ...) or on
a non-default port. A private host under a public-looking name can't be recognized, so the feature
is off unless `search.map_supplement = true`.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `search.provider` | `searxng` | `searxng`, `duckduckgo` or `none` |
| `search.searxng_url` | `http://localhost:8888` | What `just searxng-up` serves |
| `search.fallback` | `none` | `duckduckgo` or `none` |
| `search.duckduckgo_url` | `https://html.duckduckgo.com/html/` | |
| `search.provider_timeout_ms` | 15000 | One provider request |
| `search.max_pages` | 5 | Provider pages per query (1 to 20) |
| `search.scrape_concurrency` | 4 | Scrapes at once per search (1 to 64) |
| `search.map_supplement` | false | Sends the mapped host to the search provider |
| `search.map_supplement_timeout_ms` | 5000 | |
| `search.zdr_safe`, `search.anon_safe` | false | See Retention |
| `search.feedback_retention_days` | 90 | |

## Hooks for other slices

- **Developer and gov categories:** implement `fc_core::search::SpecializedSearch` and call
  `AppState::with_specialized_search(Arc::new(index))` where the binary builds its state. Until then
  these categories return 503 `SERVICE_UNAVAILABLE`. `research` is a web filter in the contract, so
  it needs no index.
- **Tool discovery (M16):** `domainTools`, `toolDetail` and the `alexandria` source are rejected in
  `fc_wire::parse_search_request`. `data.tools` belongs next to the groups built at the end of
  `SearchService::run` (`crates/fc-server/src/search.rs`), which is where the result URLs for domain
  matching are known. It must be refused under `enterprise` retention.
- **Other surfaces** (v1, MCP, agents, monitors): `state.search.run(&principal, &request, &cancel)`
  for the full operation, `state.search.engine()` for bare results. `AppState::new` has no provider
  until `with_search`, so a test never reaches the network by accident.
- **`POST /v2/feedback` (M18):** `Store::put_feedback` is keyed by endpoint and job.

## Deviations

See C-030 to C-038 in `docs/CONFLICTS.md`. Also: results, ranking and dates are whatever the
configured engines provide; web `position` is always present (the SDKs type it); a news `date` is
RFC 3339 when known exactly, otherwise the engine's wording.

## Tests

- `crates/fc-search/tests/providers.rs` and unit tests: providers against recorded SearXNG responses
  (`fixtures/upstream/searxng`, recorded 2026-11-24, trimmed) and hand-written DuckDuckGo pages
  (`fixtures/upstream/duckduckgo`; **not** recordings), engine policy, filters, ranking, `tbs`.
- `crates/fc-server/tests/search.rs`: routes, shapes, fan-out, budgets, highlights, retention,
  ownership, feedback, map.
- `crates/ferrocrawl/tests/search.rs`: the binary, doctor, and (gated, `just test-compat`) the pinned
  SDKs with `tests/compat/*/compat_search.*`.
- Live check on 2026-11-24 through `just searxng-up` with "rust programming language": web, news and
  images, domain filter plus scraping, `pdf` with `qdr:y`, `research`, and a supplemented map.
