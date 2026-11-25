# API compatibility

ferrocrawl implements the Firecrawl v2 and v1 contracts pinned in `spec/pins.toml`
(firecrawl-docs `86942e1`). It is tested against the pinned official clients:

- `firecrawl-py` 4.57.0;
- `@mendable/firecrawl-js` 4.54.0;
- `firecrawl-mcp` 3.41.0;
- `firecrawl-cli` 1.30.0.

Per-item status is in `docs/PARITY.md`, and disagreements between sources are in
`docs/CONFLICTS.md`.

Compatibility covers endpoints and options, request and response wire shapes, error codes, job
polling, pagination and webhooks. It does **not** cover:

- hosted scraping success rates on sites that block bots;
- the data coverage of Firecrawl's proprietary indexes;
- the two intentional exclusions in §11.

## Policy deviations

| Area | Firecrawl | ferrocrawl | Why |
|---|---|---|---|
| CAPTCHA solving, fingerprint spoofing | Hosted anti-bot handling | Not implemented. Such pages fail with the documented blocked/failed scrape errors | §11: intentional gap |
| Credits | Billed and enforced | `creditsUsed` is always present and reports local compute units. Credits never run out. `maxCredits` is enforced as a budget | §1.4 |
| Proxies | Firecrawl-operated basic/enhanced pools | Operator-configured proxy tiers. A requested tier that isn't configured (`basic` / `enhanced`), or `auto` escalation without an enhanced tier, proceeds directly and adds a `warning` | §2.12 |
| `location.country` | Geo-located proxies | `Accept-Language`, timezone, locale and geolocation emulation, plus country-tagged proxies when configured; otherwise a `warning` | §2.12 |
| `ignoreRobotsTxt`, `skipTlsVerification`, interact code execution | Allowed per request | Allowed under the `local` security profile. Under `shared`, each needs its operator flag; otherwise `SECURITY_PROFILE_FORBIDDEN` | §1.6 |
| Browser and media egress | Hosted isolation | Always enforced through `fc-egress`. If no isolation mechanism exists, browser-backed and media requests return `BROWSER_EGRESS_UNAVAILABLE` | M0b |
| robots.txt on `/scrape` | Not checked | Checked by default (`ROBOTS_BLOCKED`); `fetch.respect_robots_default = false` restores Firecrawl behavior | §1.5, CONFLICTS C-015 |
| Unbuilt features | n/a | `FEATURE_NOT_IMPLEMENTED` (HTTP 501) naming the field. Never a silent no-op | §2.15.2 |

## Error codes

The error shape matches the pinned errors reference: `{ "success": false, "error": "<message>",
"code": "<CODE>", "details"?: ... }`.

| HTTP | Code | Source | Retryable |
|---|---|---|---|
| 400 | `BAD_REQUEST` | Validation failure (documented as `Bad Request`) | no |
| 400 | `INVALID_URL` | Missing, malformed or non-http(s) URL | no |
| 401 | `UNAUTHORIZED` | Missing or unknown API key | no |
| 403 | `FORBIDDEN` | Key lacks permission | no |
| 403 | `SCRAPE_PROMPT_INJECTION_DETECTED` | Documented | no |
| 403 | `UNSUPPORTED_SITE` | Documented | no |
| 403 | `URL_BLOCKED` | ferrocrawl: egress policy (SSRF guard) | no |
| 403 | `ROBOTS_BLOCKED` | ferrocrawl: robots.txt disallows | no |
| 403 | `SECURITY_PROFILE_FORBIDDEN` | ferrocrawl: §1.6 | no |
| 404 | `NOT_FOUND` | Documented (also returned for other principals' IDs) | no |
| 404 | `SCRAPE_LOCKDOWN_CACHE_MISS` | Documented (`lockdown`) | no |
| 404 | `SCRAPE_NO_CACHED_DATA` | Documented (`minAge`) | no |
| 408 | `SCRAPE_TIMEOUT` | Documented as `Request Timeout` | yes |
| 409 | `CONFLICT` | Documented | no |
| 410 | `GONE` | Interact session already destroyed (documented); expired ZDR result (documented `zdr_expired`); ferrocrawl: expired cursor | no |
| 413 | `PAYLOAD_TOO_LARGE` | Documented | no |
| 415 | `UNSUPPORTED_MEDIA_TYPE` | ferrocrawl: a body that is not `application/json` (or multipart, for parse) | no |
| 422 | `UNPROCESSABLE_ENTITY` | Documented (schema or extraction) | no |
| 429 | `RATE_LIMIT_EXCEEDED` / `CONCURRENCY_LIMIT_REACHED` | Documented | yes |
| 500 | `INTERNAL_SERVER_ERROR` | Documented | yes |
| 501 | `FEATURE_NOT_IMPLEMENTED` | ferrocrawl: §2.15.2 | no |
| 502 | `ACTION_OUTCOME_UNKNOWN` | ferrocrawl: browser actions may have run, so the page was not retried (§2.15.5) | no |
| 503 | `SANDBOX_UNAVAILABLE` | ferrocrawl: no sandbox for interact code (§1.6) | no |
| 502 / 503 / 504 | `BAD_GATEWAY` / `SERVICE_UNAVAILABLE` / `GATEWAY_TIMEOUT` | Documented | yes |

The `THIRD_PARTY_DATA_*` codes are never returned: no free provider serves the URLs they are about
(C-122).

## Webhooks (from the pinned webhooks docs and `webhooks-openapi.json`)

- **Signature:** the `X-Firecrawl-Signature: sha256=<hex>` header carries the HMAC-SHA256 of
  the raw request body, keyed by the configured webhook secret. Receivers compare it in
  constant time.
- **Events:**
  - `crawl.started`, `crawl.page`, `crawl.completed`;
  - `batch_scrape.started`, `batch_scrape.page`, `batch_scrape.completed`;
  - `extract.started`, `extract.completed`, `extract.failed`;
  - `agent.started`, `agent.action`, `agent.completed`, `agent.failed`, `agent.cancelled`;
  - `monitor.page`, `monitor.check.completed`.
- **A page that fails to scrape** is sent as `crawl.page` with `success: false`.
- **Delivery:** receivers must return 2xx within 10 s. Retries come 1, 5 and 15 minutes after a
  failure, after which the webhook is marked failed. ferrocrawl delivers at least once from a
  transactional outbox (§2.15.5).

## Map (Phase 4 subset)

`POST /v2/map` follows the pinned `MapResponse` and request schema in
`spec/raw/v2-openapi.json` (`paths./map.post`). It combines start-page links, bounded
sitemap discovery and principal-owned past URLs. `sitemap` include/skip/only,
`includeSubdomains`, `ignoreQueryParameters`, `search`, `limit`, `timeout`, `ignoreCache`
and `location` are handled by `fc-crawl`; response items contain `url` and available
`title`/`description`. Search filtering and ranking happen before the result limit.

The service shares the scraper's guarded resolver and robots cache. Metadata/private
targets fail before discovery or cache access. The default whole-operation timeout is 30
seconds. Sitemaps are cached in memory for seven days per principal, origin and location;
`ignoreCache` refreshes the entry. Previously scraped URLs survive restart in SQLite,
expire after `storage.past_url_retention_hours` (168 by default), and are capped per principal
by `budgets.max_frontier_urls`. ZDR, sensitive parameters and `storeInCache: false` never
populate this inventory. Its metadata is also deleted by the server's hourly sweep.

With `search.map_supplement = true`, results of a search for the host are added
(`docs/features/search.md`). `auditMetadata` and `threatProtection` remain
explicit `FEATURE_NOT_IMPLEMENTED` errors pending their policy milestone. The pinned map
response defines no warning field, so discovery warnings remain internal to the library.
The CLI `ferrocrawl map URL --sitemap skip --search docs --limit 10 --json` uses the same
engine. Tests: `fc-server::map_route_conforms_and_applies_discovery_options`, history and
policy route tests, `ferrocrawl::map_prints_discovered_urls_and_contract_json`, and the
pinned SDK scrape/map smoke test.

## Crawl and batch scrape (Phase 4)

All `POST /v2/crawl` fields work. `prompt` and `/v2/crawl/params-preview` need a configured model
(503 without one; see `docs/features/llm.md`). Options that can't be honored are rejected before a job is
created. `limit` is clamped to `budgets.max_crawl_limit`.

- **Accounting:** `total` is completed plus in flight; failed pages are not counted and appear
  only under `/errors`, as documented. `creditsUsed` equals `completed`.
- **Paging:** `?skip=` is a stable sequence number. `next` is present while the job is not
  `completed`, and whenever more data remains.
- **Durability:** the job, its first work items and its idempotency record commit together before
  the response. A restarted server resumes the job without losing or repeating results.
- **Replay safety:** pages with browser actions are never re-run once an action may have started.
  They fail with `ACTION_OUTCOME_UNKNOWN`.
- **Retries:** timeouts, network failures and rate limits, up to 3 attempts per page.
- **Cancellation:** no worker can write after the cancel is acknowledged, and in-flight fetches
  stop within 2 s.
- **Zero data retention:** requests and results are encrypted with a key held only in memory. A
  restart loses them, and they then return 410 `GONE` with `details.reason = "zdr_expired"`.
  Webhook headers, the webhook URL and page URLs are stored unencrypted as non-content metadata.
- **Webhooks:** as below in "Webhooks", plus a `timestamp` field. Deduplicate on `webhookId`, which
  is the same on every retry. Order is not guaranteed. A destination that the egress policy
  refuses is not retried.
- **Not yet:** the crawl watcher's WebSocket. The JS SDK falls back to polling.

Tests: `fc-server/tests/jobs.rs`, `fc-crawl/tests/runner.rs`, `fc-store/tests/work.rs`,
`fc-crawl/tests/crawl_fixture.rs` and the pinned SDK test in `ferrocrawl/tests/serve.rs`.

## Documents, parse and media (Phase 6)

`POST /v2/parse` and `GET /v2/parse/formats` work, and scrape, crawl, batch scrape, search and
extract parse document and image responses with the request's `parsers` (`docs/features/docs.md`).

- **Uploads:** the options the pinned SDKs refuse for an upload (`actions`, `waitFor`, `mobile`,
  `location`, `profile`, a `proxy` other than `basic` or `auto`, and the `screenshot`,
  `changeTracking`, `branding`, `audio` and `video` formats) are refused with 400 in the SDKs' own
  words. No upload content is stored; under `zeroDataRetention` it never touches the disk.
- **OCR:** an image or scanned PDF without a usable OCR engine is 503 `SERVICE_UNAVAILABLE`, never
  an empty document. `GET /v2/parse/formats` reports those formats as `available: false`.
- **`parsers` without `pdf`:** the PDF comes back as `rawBase64`, as documented.
- **Media:** `audio` and `video` are signed `/v2/files/{id}` URLs that expire in an hour and belong
  to the caller. They need a container runtime (`BROWSER_EGRESS_UNAVAILABLE` without one), are
  limited to `media.allowed_hosts`, and are refused with `zeroDataRetention`.
- **Parser isolation** is a killable, resource-limited process (C-110).

## Indexes and tools (Phase 8)

Response shapes are the contract's; the data comes from free public APIs, so coverage differs from
Firecrawl's indexes and providers (`docs/features/index.md`).

- **Indexes:** `/v2/search/research/*`, `/v2/search/developer` and `/v2/search/gov` ask their sources
  concurrently. A source that fails is named in `warning`; only when all fail is it 502 or 504.
- **Deprecated alias:** `GET /v2/search/research/github` (SDK only) is served (C-011).
- **Provider calls** (`alexandria`): per-call errors, `creditsCost` 0, `x-request-id` replay and 409s
  as documented. `request_unresolved` and the `THIRD_PARTY_DATA_*` codes are never returned
  (C-122, C-125).
- **Tool discovery** matches by words and by website, not by meaning (C-129). It is refused with 403
  when `tools.enabled` is false and with zero data retention.
- **`skills` search source** (SDK only): served (C-120).
- **Composite MCP tools** (`people_company_search`, `people_company_enrich`, `jobs_search`) are
  emulated on search, scrape and JSON extraction (C-121).

## Interact (Phase 7)

Browser sessions work as in the contract and the docs snapshot (`docs/features/interact.md`,
C-130 to C-139).

- **Paths:** `/v2/interact*` as in the spec and `/v2/browser*` as in the pinned SDKs.
- **Continuation:** the scrape's own page for `interact.resume_ttl_secs`, then its cookies, storage
  and URL in a new context, until the job expires. Never signalled in a response.
- **URLs:** `cdpUrl` is a default-deny CDP proxy, the live views a built-in page. A process without a
  listener (the CLI, MCP over stdio) returns null.
- **Refused:** `recordSession` (501; 400 under ZDR), `profile` on a scrape-bound call (400).
- **Off:** downloads, and file inputs from paths.
- **Replay safety:** code and prompts are marked before they start and never run again.
- **Credits:** `creditsBilled` is compute units at the documented rates. 402 is never returned.
