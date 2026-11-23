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
| 422 | `UNPROCESSABLE_ENTITY` | Documented (schema or extraction) | no |
| 429 | `RATE_LIMIT_EXCEEDED` / `CONCURRENCY_LIMIT_REACHED` | Documented | yes |
| 500 | `INTERNAL_SERVER_ERROR` | Documented | yes |
| 501 | `FEATURE_NOT_IMPLEMENTED` | ferrocrawl: §2.15.2 | no |
| 502 / 503 / 504 | `BAD_GATEWAY` / `SERVICE_UNAVAILABLE` / `GATEWAY_TIMEOUT` | Documented | yes |

The `THIRD_PARTY_DATA_*` codes belong to Alexandria. They're added in M16.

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
