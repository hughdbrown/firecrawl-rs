# Interact (M12)

Browser sessions: continue a scrape, or open one of your own, and drive it with code, with a prompt,
or over raw CDP. Contract: `spec/raw/v2-openapi.json` (`/scrape/{jobId}/interact`, `/interact*`) and
`spec/raw/features-interact.mdx`. The pinned SDKs call `/v2/browser*`, which is the same API.

## Quick start

```text
just images images-sandbox        # the isolated browser, and the sandbox for code
ferrocrawl scrape https://example.com --wait-for 100
ferrocrawl interact -c "await page.title()"
ferrocrawl interact "Click the first link and tell me the heading"     # needs [llm]
ferrocrawl interact stop
```

Agents use `firecrawl_interact` and `firecrawl_interact_stop` (`ferrocrawl mcp`). `ferrocrawl doctor`
reports the browser and the code sandbox.

| Needs | `code` | `prompt` | CDP and live view |
|---|---|---|---|
| A container runtime and the browser images (else `BROWSER_EGRESS_UNAVAILABLE`) | yes | yes | yes |
| `ferrocrawl-sandbox` image (else `SANDBOX_UNAVAILABLE`) | yes | | |
| A security profile that allows code (else `SECURITY_PROFILE_FORBIDDEN`) | yes | | |
| `[llm]` (else 503); approved with `zdr_safe` in a ZDR session (else 400) | | yes | |
| A listener: `serve`, or `mcp --transport http` (else the URLs are null) | | | yes |

## What a session continues from

| Scrape | Kept | The first call |
|---|---|---|
| Browser scrape | The open page for `interact.resume_ttl_secs`; then cookies, storage and URL until the job expires | The very page; later a new context with that state, navigated to the recorded URL |
| HTTP scrape | Final URL, response cookies, request headers, location, profile | A new context seeded with them |
| Cache hit | The entry's URL and the request's options | As HTTP |
| ZDR scrape | Nothing but the job's ID, owner and ZDR flag | 409; with `url`, a fresh ZDR session there |
| Unknown, foreign or expired | Nothing | 404 |

- Scrapes whose result has an ID of its own are kept: `POST /v2/scrape` and scraped search results.
  Crawled and batch pages are not scrape jobs.
- Warm pages count against `budgets.max_browser_pages` and are the first to go when a page is needed
  (oldest first), when a limit is reached, or when their profile is needed.
- The page is handed over before any model is asked, so a slow model never holds a browser page.
- The stored state is sealed (AES-256-GCM, bound to the scrape and its principal). The key comes from
  `storage.signing_secret`, or from `interact.key` beside the blob directory, created for its owner
  only. Without either (an unwritable directory) a scrape can be continued by its process only.
- A session that ended by itself (expired, or its process stopped) leaves where it got to with the
  scrape; that is how one CLI command continues the last. One stopped with `DELETE` does not.
- The mode is logged, never in a response (§2.7).

## Code

Each session gets one sandbox container on first use. `node` and `python` have Playwright's `page`,
`context` and `browser`, top-level `await`, and return the value of the last expression in `result`.
`bash` has `agent-browser`, connected to the session's page; element refs last from call to call.

The container has no network, no mounts, a read-only root, no capabilities, its own user, and CPU,
memory, process and file limits. Two loopback ports lead out, over its stdin and stdout:

- `127.0.0.1:9222`: this session's filtered CDP endpoint.
- `127.0.0.1:3128`: an egress proxy in the ferrocrawl process that enforces the same policy as every
  other fetch (`HTTP_PROXY` and `HTTPS_PROXY` point there).

A run that exceeds its timeout is killed with everything it started (`killed: true`); a sandbox that
does not obey is destroyed. Before code or the first action of a prompt runs, a marker is written
to the database. Past it nothing is ever run again: if the sandbox or the process dies, the call fails
(`ACTION_OUTCOME_UNKNOWN` while the process lives).

## Prompt

A loop over the page: the model sees numbered elements and text as untrusted data, and answers with
one action (`click`, `type`, `press`, `scroll`, `navigate`, `wait`, `done`) that is checked against a
schema. `navigate` only goes to the current site, a site the prompt names, or a link on the page.
Password values are never shown. The model is the shared LLM runtime's (`[llm]`), with its concurrency
limit, retries and ZDR approvals. `output` is the answer, `result` the last page snapshot.

## Session URLs

`cdpUrl`, `liveViewUrl` and `interactiveLiveViewUrl` each carry a random 256-bit token for one scope,
valid as long as the session. Anyone with the URL has that access: treat them as secrets. A caller who
also sends an API key must be the owner. The live view can be framed, as documented; a `sandbox` attribute
needs `allow-same-origin`. A page that opens a WebSocket to one of these URLs itself needs its origin in
`server.allowed_origins`.

The CDP proxy is default-deny. A client sees one browser with one context: its own pages. Other
principals' targets, the browser's own interface (`chrome:` targets), file and `chrome:` URLs, local
files, downloads and browser-wide domains are out of reach. The egress gateway stays the network
boundary whatever a client sends.

## Sessions

- Scrape-bound: 10 minutes in total, 5 idle (`session_ttl_secs`, `activity_ttl_secs`). Standalone:
  `ttl` (30 to 3600, default 300) and `activityTtl`. Running work, CDP traffic and live-view input
  count as activity.
- Limits answer 429. One page of the browser pool is always left for scrapes.
- `profile` (standalone; scrape-bound sessions inherit the scrape's): each browser works on a copy,
  which replaces the profile when the session ends. One session at a time may save (409). Between
  processes the last save wins; a profile is never a mixture.
- ZDR sessions reject `profile` and `recordSession` (400) and keep nothing. A live session can't be
  switched (409). `recordSession` is 501 otherwise.
- `creditsBilled` is compute units at the documented rates. Nothing is billed.

Processes that share a database keep their own sessions: another one's is listed as active, and
driving or ending it is a 409. A process tells the others it is alive every 10 seconds; sessions of
one that has been silent for a minute are settled as destroyed. Containers and networks carry the
path of a file their process holds a lock on; they are removed only when that lock is free, which
the kernel sees to however the process ended.

## Configuration

```toml
[interact]
resume_ttl_secs = 600
max_warm_contexts = 4          # 0: no warm pages
max_warm_per_principal = 2
max_sessions = 6
max_sessions_per_principal = 4
session_ttl_secs = 600
activity_ttl_secs = 300
max_pages_per_session = 10
sandbox_image = "ferrocrawl-sandbox:latest"
sandbox_memory = "512m"
sandbox_cpus = 1.0
sandbox_pids = 256
max_output_bytes = 1048576     # of stdout, stderr and result, each
prompt_max_steps = 20
prompt_max_tokens = 200000
```

## Deviations

`docs/CONFLICTS.md` C-130 to C-139. In short: no session recordings, no downloads, no geo-located
egress for `location` unless the operator has a proxy pool, and URLs only from a process that listens.

## Tests

| What | Where |
|---|---|
| One test per continuation row, ZDR mode, limits, expiry, ownership, processes, markers | `fc-interact/tests/service.rs` |
| CDP filter and proxy, live view, prompt loop, frame protocol | unit tests in `fc-interact` |
| Routes against the pinned contract | `fc-server/tests/interact.rs` |
| What each kind of scrape hands over | `fc-scrape/tests/retention.rs` |
| Sealing, records, heartbeats | unit tests in `fc-store/src/interact.rs` |
| The real sandbox container | `fc-interact/tests/sandbox.rs` (gated) |
| The real browser: state, profiles, sweeping | `fc-browser/tests/continuation.rs` (gated) |
| The binary: `serve`, CLI, MCP, session URLs, kill and restart, pinned SDKs | `ferrocrawl/tests/interact.rs` (mostly gated) |
