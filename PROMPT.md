# Build Prompt: `ferrocrawl`, a self-hosted, credit-free Firecrawl alternative in Rust

> Paste everything below the line into a coding agent (Claude Code, etc.) started in an empty
> directory. `ferrocrawl` is a placeholder name. Pick your own, but don't use "Firecrawl" in
> the product name (it's a trademark).

---

## 0. Role and mission

You are a senior Rust engineer building **ferrocrawl**, an open-source web scraping, crawling and
search service for LLMs and AI agents. It does the job of Firecrawl's hosted API, but it runs on
the user's own machine or server and **never requires paid credits, accounts or a hosted backend**.

ferrocrawl turns any URL into clean, LLM-ready output (Markdown, cleaned HTML, links, metadata,
screenshots, structured JSON). It crawls whole sites, maps a site's URLs, searches the web, and
exposes all of this over:

1. a **REST API wire-compatible with the Firecrawl v2 API**, so the official Firecrawl SDKs and
   existing integrations work by changing only the base URL,
2. an **MCP server**, so agents can call it as tools, and
3. a **CLI**, for scripts and one-off use.

Work in small, verified, committed steps. You're done only when the Definition of Done in §12 is met.

---

## 1. Non-negotiable constraints

1. **Zero paid dependencies by default.** Every feature must work with free, self-hostable
   components:
   - Rendering: a local headless Chromium.
   - Search: a self-hosted **SearXNG** instance (default), with a **DuckDuckGo HTML** fallback.
     Paid or keyed providers (Brave, Google CSE, etc.) are optional plugins that are off by default.
   - LLM features: any **OpenAI-compatible endpoint** (Ollama, llama.cpp server, vLLM,
     LM Studio). A paid API key is allowed but never required. With no LLM configured, the
     LLM-dependent features return a clear `501`-style error; nothing else is affected.
2. **Clean-room implementation.** Firecrawl's own server is AGPL-3.0. Do **not** copy, translate
   or closely paraphrase its source code. Matching the *public API contract* (endpoint paths,
   JSON field names, documented behavior) is fine. License ferrocrawl as **MIT OR Apache-2.0**.
3. **A responsible crawler by default:**
   - Obey `robots.txt` (including `Crawl-delay`) by default. Ignoring it is allowed only when
     the server config enables `allow_ignore_robots`.
   - Send an honest, configurable `User-Agent` that includes a contact/info URL.
   - Enforce per-host concurrency limits and politeness delays.
   - **Out of scope:** CAPTCHA solving, bot-detection or fingerprint evasion, "stealth" modes,
     and rotating residential proxies. A user may configure a single outbound proxy of their own.
4. **Safe to expose on a network:**
   - SSRF protection is ON by default. Resolve DNS yourself and refuse loopback, private,
     link-local, CGNAT, multicast and cloud-metadata addresses (`169.254.169.254`, `fd00:ec2::254`)
     unless they are allowlisted. Re-check on every redirect hop, and in the browser engine via
     request interception.
   - Hard limits on response size, redirect count, per-request timeout, total crawl pages and
     job lifetime.
   - The `executeJavascript` action is **disabled by default** in server mode.
   - Optional static API keys (`Authorization: Bearer ...`) from config. There is no billing,
     but per-key rate limits are supported.
5. **Rust quality bar:**
   - Stable Rust, edition 2024.
   - No `unwrap()` / `expect()` outside tests and provably infallible cases (comment why).
   - Library crates use `thiserror`; binaries use `anyhow` with `.context(...)` on every fallible
     I/O boundary.
   - `#![forbid(unsafe_code)]` in every crate unless a dependency boundary truly requires
     otherwise.
   - `cargo clippy --all-targets --all-features -- -D warnings` must be clean.

---

## 2. Feature scope

### 2.1 Firecrawl-compatible REST surface (target: Firecrawl **v2** API)

Before freezing any request/response type, **read the current Firecrawl v2 API reference at
`https://docs.firecrawl.dev`** and record the exact field names in `docs/API_COMPAT.md`. Where
this prompt and the live docs disagree on field names, the docs win. Where they disagree on
policy (credits, stealth, etc.), this prompt wins.

| Endpoint | Method | Sync/Async | Purpose |
|---|---|---|---|
| `/v2/scrape` | POST | sync | One URL to a `Document` |
| `/v2/batch/scrape` | POST | async job | Many URLs to Documents |
| `/v2/batch/scrape/{id}` | GET / DELETE | | Status + paginated results / cancel |
| `/v2/crawl` | POST | async job | Crawl a site |
| `/v2/crawl/{id}` | GET / DELETE | | Status + paginated results (`next` cursor) / cancel |
| `/v2/crawl/{id}/errors` | GET | | Failed URLs + robots-blocked URLs |
| `/v2/map` | POST | sync | Fast URL discovery without scraping content |
| `/v2/search` | POST | sync | Web search, optionally scraping each result |
| `/v2/extract` | POST | async job | LLM structured extraction across URLs |
| `/v2/extract/{id}` | GET | | Extract job status/result |
| `/health`, `/metrics` | GET | | Liveness, Prometheus metrics |

Response envelope: `{"success": true, "data": ...}` or
`{"success": false, "error": "<human message>", "code": "<MACHINE_CODE>"}`, with a matching HTTP
status. Credit-related fields Firecrawl returns (for example `creditsUsed`) are present for SDK
compatibility and always `0`.

### 2.2 Scrape options (on `/scrape`, and reused as `scrapeOptions` elsewhere)

- `formats`: `markdown` (default), `html` (cleaned), `rawHtml`, `links`, `images`,
  `screenshot` (viewport or `fullPage`), `summary` (LLM), `json` (LLM, with `schema` and/or
  `prompt`), and `changeTracking` (diff vs. the previous scrape).
- `onlyMainContent` (default `true`), `includeTags`, `excludeTags` (CSS selectors),
  `removeBase64Images`.
- `headers`, `waitFor` (ms), `timeout`, `mobile` (viewport + UA), `location`
  (`country`/`languages`, which maps to `Accept-Language` only; no geo-proxying),
  `skipTlsVerification`.
- `maxAge` (ms): serve from cache if a cached copy is newer than this. `storeInCache`.
- `actions` (browser only): `wait`, `click`, `write`, `press`, `scroll`, `screenshot`,
  `scrape`, `executeJavascript` (gated), `generatePDF`.
- `parsers`: `["pdf"]`. PDFs and DOCX are converted to Markdown.
- ferrocrawl extension (prefixed so it never collides with Firecrawl's names):
  `x-engine: "auto" | "http" | "browser"`.

### 2.3 The `Document` output

```jsonc
{
  "markdown": "...", "html": "...", "rawHtml": "...",
  "links": ["https://..."], "images": ["https://..."],
  "screenshot": "data:image/png;base64,... | file URL",
  "summary": "...", "json": { /* schema-conforming */ },
  "changeTracking": { "previousScrapeAt": "...", "changeStatus": "new|same|changed|removed", "diff": "..." },
  "actions": { "screenshots": [], "scrapes": [], "javascriptReturns": [] },
  "metadata": {
    "title": "...", "description": "...", "language": "...", "keywords": "...",
    "ogTitle": "...", "ogDescription": "...", "ogImage": "...", "favicon": "...",
    "sourceURL": "<requested>", "url": "<final after redirects>",
    "statusCode": 200, "contentType": "text/html", "error": null,
    "cacheState": "hit|miss", "cachedAt": "...", "engine": "http|browser",
    "elapsedMs": 123
  },
  "warning": "optional human-readable warning"
}
```

### 2.4 Crawl and map options

- **Crawl:** `url`, `limit`, `maxDiscoveryDepth`, `includePaths` / `excludePaths` (regex on
  the path), `allowExternalLinks`, `allowSubdomains`, `crawlEntireDomain`,
  `sitemap: "include" | "skip" | "only"`, `ignoreQueryParameters`, `delay`, `maxConcurrency`,
  `scrapeOptions`, `webhook` (`url`, `headers`, `metadata`,
  `events: started|page|completed|failed`), and `prompt` (natural-language crawl instructions
  that an LLM turns into options; optional, needs an LLM).
- **Map:** `url`, `search` (rank results by relevance to this term), `sitemap`,
  `includeSubdomains`, `limit`, `ignoreQueryParameters`. Returns
  `links: [{url, title?, description?}]`. Sources: robots.txt sitemaps, `/sitemap.xml`, sitemap
  indexes (recursive, gzip-aware), homepage and shallow link extraction, and optionally the search
  provider with `site:`.

### 2.5 Search options

`query`, `limit`, `sources: ["web","news","images"]`, `tbs` (time filter), `location`,
`categories`, `scrapeOptions` (when present, scrape each result concurrently and attach the
Document). Returns `data: { web: [...], news: [...], images: [...] }`.

### 2.6 Extract

`urls` (globs such as `https://example.com/blog/*` expand via map), `prompt`, `schema`,
`enableWebSearch`, `showSources`. The pipeline is:

1. Expand the URLs.
2. Scrape them to Markdown.
3. Chunk by token budget.
4. Run per-chunk LLM extraction with JSON-schema-constrained output.
5. Validate each result against the schema.
6. Repair once on validation failure.
7. Merge and deduplicate across chunks.
8. Return the merged result with sources.

### 2.7 MCP tools

`scrape`, `batch_scrape`, `crawl`, `crawl_status`, `map`, `search`, `extract`, `extract_status`.
Tool names and argument names mirror the REST fields. Support both **stdio** and **streamable
HTTP** transports.

### 2.8 CLI

```text
ferrocrawl scrape <url> [--format markdown|html|json|...] [--engine auto|http|browser] [-o file]
ferrocrawl crawl  <url> [--limit N] [--depth N] [--include REGEX] [--exclude REGEX] [--out-dir DIR]
ferrocrawl map    <url> [--search TERM] [--limit N]
ferrocrawl search <query> [--limit N] [--scrape]
ferrocrawl extract <url>... --prompt "..." [--schema schema.json]
ferrocrawl serve  [--config ferrocrawl.toml] [--bind 0.0.0.0:3002]
ferrocrawl mcp    [--transport stdio|http]
ferrocrawl doctor     # checks Chromium, SearXNG, LLM endpoint, DB, writable dirs
```

The CLI runs the engine **in-process**, with no server needed. Default output goes to stdout,
and `--json` emits the full Document.

---

## 3. Architecture: a Cargo workspace of focused crates

Split the code into crates so incremental builds stay fast and boundaries stay honest. Lower
crates never depend on higher ones.

```text
ferrocrawl/
├── Cargo.toml                 # [workspace] + [workspace.dependencies] (single source of versions)
├── .cargo/config.toml         # linker + build tuning (see §8)
├── crates/
│   ├── fc-core/       # Domain types (ScrapeOptions, Document, Format, CrawlOptions...), serde,
│   │                  # error taxonomy, config structs. No I/O. Depends on nothing internal.
│   ├── fc-net/        # Outbound HTTP: reqwest client builder, SSRF guard (custom DNS resolver),
│   │                  # redirect policy, size limits, robots.txt fetch+cache, per-host limiter.
│   ├── fc-browser/    # Headless Chromium pool (CDP), page lifecycle, actions, screenshots,
│   │                  # request interception (SSRF + resource blocking).
│   ├── fc-extract/    # Pure transforms: HTML clean, main-content, HTML→Markdown, links,
│   │                  # images, metadata, PDF/DOCX→Markdown. No network. Heavily tested.
│   ├── fc-scrape/     # Orchestrates one scrape: cache → engine selection → fetch →
│   │                  # extract → formats. Defines `Engine` trait implemented by http/browser.
│   ├── fc-crawl/      # Frontier, URL normalization, dedup, scope rules, sitemap parsing, map.
│   ├── fc-search/     # `SearchProvider` trait; SearXNG, DuckDuckGo-HTML, optional keyed ones.
│   ├── fc-llm/        # OpenAI-compatible client, JSON-schema structured output, chunking,
│   │                  # summary, extract pipeline, crawl-prompt→options.
│   ├── fc-store/      # SQLite (sqlx) persistence: jobs, job results, cache, change tracking.
│   ├── fc-jobs/       # Job runner: worker pool, cancellation, progress, webhooks, retention.
│   ├── fc-server/     # axum REST API (v2-compatible), auth, rate limits, OpenAPI, metrics.
│   ├── fc-mcp/        # MCP server (stdio + streamable HTTP) built on the `rmcp` crate.
│   ├── fc-testkit/    # Dev-only: local fixture web server, fixture sites, mock LLM/search.
│   └── ferrocrawl/    # The binary: clap CLI wiring everything together.
├── fixtures/          # HTML/PDF corpora + expected snapshots
├── docs/              # DESIGN.md, API_COMPAT.md, STATUS.md, adr/
├── deploy/            # Dockerfile, docker-compose.yml, searxng settings
└── benches/
```

### Key traits (define these early in `fc-core` / `fc-scrape`)

```rust
#[async_trait::async_trait] // or native async fn in traits where object safety isn't needed
pub trait Engine: Send + Sync {
    fn kind(&self) -> EngineKind;
    async fn fetch(&self, req: &FetchRequest, cancel: &CancellationToken) -> Result<FetchedPage, FetchError>;
}

pub trait SearchProvider: Send + Sync { async fn search(&self, q: &SearchQuery) -> Result<SearchResults, SearchError>; }
pub trait LlmClient: Send + Sync { async fn complete_json(&self, req: JsonCompletion) -> Result<serde_json::Value, LlmError>; }
pub trait JobStore: Send + Sync { /* create, update_progress, append_results, page_results(cursor), cancel, gc */ }
pub trait Clock: Send + Sync { fn now(&self) -> OffsetDateTime; } // for deterministic tests
```

Depend on these traits, not concrete types, at every boundary that touches the network, the
filesystem, a browser or the clock. **This is what makes the code testable without the real
internet** (see §7).

### Engine selection (`x-engine: auto`)

1. If the request needs a browser (`actions`, `screenshot`, `waitFor > 0`, or `mobile` with
   JS), use the **browser** engine.
2. Otherwise fetch with **http**. Escalate to **browser** if the response looks client-rendered.
   Use a scoring heuristic in `fc-extract::heuristics`, unit-tested on fixtures. Signals
   include: visible text under N chars while the `<script>` byte share is high; an empty
   `#root` / `#app` / `#__next` container; and "enable JavaScript" noscript text.
3. Non-HTML content types (PDF, DOCX, JSON, plain text) bypass the browser and go straight to
   the right parser.
4. Record the engine that was used in `metadata.engine`.

---

## 4. Technology choices

Verify each crate's **current** version and maintenance status with `cargo search` / crates.io
before adding it. Don't hard-code versions from memory. Put all versions in
`[workspace.dependencies]`.

| Concern | Primary choice | Notes / fallback |
|---|---|---|
| Async runtime | `tokio` | `tokio-util::sync::CancellationToken` for cancellation |
| HTTP server | `axum` + `tower` + `tower-http` (trace, cors, compression, timeout, limit) | |
| HTTP client | `reqwest` (rustls, gzip/brotli/zstd, stream) | custom `dns::Resolve` impl for the SSRF guard |
| Headless browser | `chromiumoxide` (CDP, tokio) | evaluate `fantoccini` (WebDriver) if chromiumoxide is unmaintained |
| HTML parsing | `scraper` (html5ever) | `lol_html` for streaming removal of script/style if profiling shows a need |
| Main-content extraction | `dom_smoothie` (Readability port) | compare against `readability` crates in a spike, keep the winner |
| HTML→Markdown | `htmd` | must handle tables, code blocks with language, nested lists, relative→absolute links |
| URL handling | `url` + your own normalizer | `publicsuffix`/`psl` for registrable-domain scope checks |
| robots.txt | `texting_robots` | cache per host with TTL |
| Sitemaps | `quick-xml` + `flate2` | streaming; cap entries |
| Rate limiting | `governor` | keyed per host and per API key |
| PDF | `pdf-extract` / `lopdf` | optional feature `pdfium` via `pdfium-render` for better layout |
| DOCX | `docx-rs` or zip + quick-xml | |
| DB | `sqlx` (SQLite, WAL mode, migrations) | keep `JobStore` trait so Postgres can be added later |
| In-memory cache | `moka` | front of the SQLite cache |
| JSON Schema | `jsonschema` (validate), `schemars` (generate for our own types) | |
| Diffing | `similar` | changeTracking |
| LLM tokens | `tiktoken-rs` (approximate counts) | chunking budget |
| MCP | `rmcp` (official Rust MCP SDK) | |
| CLI | `clap` v4 derive | `clap_complete` for shell completions |
| Config | `figment` or `config` (TOML + env `FERROCRAWL_*`) | |
| Observability | `tracing`, `tracing-subscriber` (JSON option), `metrics` + `metrics-exporter-prometheus` | |
| OpenAPI | `utoipa` + `utoipa-swagger-ui` (feature-gated) | |
| Testing | `tokio::test`, `wiremock`, `insta`, `proptest`, `tempfile`, `assert_cmd`, `cargo-nextest` | |

---

## 5. Configuration (`ferrocrawl.toml`, every key overridable by env)

```toml
[server]
bind = "127.0.0.1:3002"
api_keys = []                 # empty = no auth (only allowed when bound to loopback)
max_body_bytes = 10_485_760

[fetch]
user_agent = "ferrocrawl/0.1 (+https://github.com/<you>/ferrocrawl)"
timeout_ms = 30000
max_redirects = 10
max_response_bytes = 20_971_520
respect_robots = true
allow_ignore_robots = false
per_host_concurrency = 2
default_delay_ms = 250
proxy = ""                    # optional, user-owned

[security]
block_private_networks = true
allowlist_cidrs = []
allow_execute_javascript = false

[browser]
enabled = true
executable = ""               # auto-detect; `ferrocrawl doctor` reports
pool_size = 4
block_resources = ["image", "media", "font"]   # unless screenshot requested

[search]
provider = "searxng"          # searxng | duckduckgo | brave | ...
searxng_url = "http://localhost:8080"

[llm]
base_url = "http://localhost:11434/v1"   # Ollama default
model = "qwen2.5:7b-instruct"
api_key = ""
max_context_tokens = 16000

[storage]
database_url = "sqlite://./data/ferrocrawl.db"
cache_ttl_default_ms = 172800000
job_retention_hours = 24
screenshot_dir = "./data/screenshots"
```

---

## 6. Construction steps (milestones)

**Process for every milestone:**

1. Write or update `docs/STATUS.md` with the plan.
2. Write failing tests first where practical.
3. Implement.
4. Run `cargo check --workspace`, fix **all** reported errors in one batch, and repeat until clean.
5. Run `cargo clippy --all-targets --all-features -- -D warnings`.
6. Run `cargo fmt --check`.
7. Run `cargo nextest run --workspace` (or `cargo test --workspace`).
8. Commit each logical unit separately with a descriptive message. **Never commit with failing
   tests.**
9. Update `docs/STATUS.md` with what's done, what's next, and any deviations.

### M0: Bootstrap

- `git init`; add `.gitignore`, `LICENSE-MIT`, `LICENSE-APACHE`, `rust-toolchain.toml` (stable),
  `rustfmt.toml`, `clippy.toml`, `deny.toml` (`cargo-deny`: licenses + advisories).
- Create the workspace skeleton with every crate from §3 as an empty lib (or bin), wired with
  `[workspace.dependencies]` and `[workspace.lints]`.
- Add `.cargo/config.toml` build tuning (§8).
- Add CI (`.github/workflows/ci.yml`): fmt, clippy, nextest, cargo-deny, with
  `Swatinem/rust-cache`.
- Write `docs/DESIGN.md` (this architecture, condensed) and `docs/adr/0001-workspace-layout.md`.
- **Accept when:** `cargo check --workspace` and CI pass on an empty skeleton.

### M1: Core types and config (`fc-core`)

- Define all request/response types from §2 with `serde(rename_all = "camelCase")`, defaults
  matching Firecrawl's documented defaults, and `#[serde(deny_unknown_fields)]` **off** (be
  lenient on input).
- Error taxonomy: `ErrorCode` enum mapped to HTTP status and a stable string code.
- Config loading (TOML + env) with validation errors that name the offending key.
- **Tests:**
  - serde round-trips;
  - deserialize real example payloads copied from the Firecrawl docs into
    `fixtures/api/*.json`;
  - config precedence (file < env < CLI).

### M2: Safe networking (`fc-net`)

- `SafeResolver` wraps DNS resolution and rejects disallowed IP ranges, IPv4 and IPv6,
  including IPv4-mapped IPv6.
- Client builder: rustls, decompression, custom redirect policy that re-validates each hop and
  caps the count, streamed body with a byte cap, and timeouts.
- robots.txt: fetch, parse, cache per origin; `is_allowed(url, ua)`, `crawl_delay()`, and
  `sitemaps()`. A robots fetch that fails with 5xx means "disallow all, retry later"; a 4xx
  means "allow all" (the RFC 9309 behavior).
- Per-host limiter (`governor`), plus a semaphore per host for concurrency.
- **Tests:**
  - an SSRF table test (`127.0.0.1`, `10.x`, `::1`, `[::ffff:127.0.0.1]`, `169.254.169.254`,
    decimal/octal IP encodings, and a DNS name that resolves to a private IP via a mock
    resolver);
  - redirect-to-private is blocked;
  - a body over the cap is truncated with an error;
  - robots parsing cases.

### M3: The extraction pipeline (`fc-extract`): spend real effort here

This is the product's core quality. Build it as **pure functions** over `&str` / bytes plus a
base URL:

1. `clean_html(raw, opts) -> CleanHtml`:
   - Remove script, style, noscript, iframe and svg (configurable).
   - Apply `includeTags` / `excludeTags`.
   - Remove nav, footer, aside, cookie banners and ads when `onlyMainContent` is set (a
     selector list plus a readability score).
   - Strip base64 images on request.
2. `main_content(clean) -> Html` via the readability engine, with a fallback to `<main>`,
   `<article>`, `[role=main]`, then `body`.
3. `to_markdown(html, base_url) -> String`:
   - ATX headings, fenced code with a language detected from the `class="language-x"` attribute.
   - GFM tables.
   - Absolute links and images.
   - Collapsed whitespace, and no more than 2 consecutive blank lines.
4. `extract_links(raw, base_url) -> Vec<Url>`: dedup, resolve relative links, honor
   `<base href>`, drop `javascript:` and `mailto:` (keep mailto in a separate list if useful).
5. `extract_images`, `extract_metadata`:
   - title, meta description, OG and Twitter cards, `lang`, canonical, favicon.
   - Also all other `<meta>` name/property pairs, passed through.
6. `pdf_to_markdown`, `docx_to_markdown`.
7. `looks_client_rendered(raw) -> f32` (used by engine selection).

**Tests:**

- An `insta` snapshot test for every fixture in `fixtures/html/` (≥ 25 pages covering: a blog
  article, docs site with code blocks, a wiki page with tables, a news page full of ads/nav, an
  e-commerce product page, an SPA shell, non-UTF-8 charset, malformed HTML, huge page, RTL
  language).
- Use self-authored pages, or pages under a permissive or CC license, and record each fixture's
  source and license in `fixtures/html/SOURCES.md`.
- `proptest`: `to_markdown` never panics on arbitrary input and is idempotent on
  whitespace-normalized output.
- Add a `cargo fuzz` target (`fuzz/`) for `clean_html` + `to_markdown`.

### M4: First vertical slice: `ferrocrawl scrape` (HTTP engine only)

- `fc-scrape`:
  - `HttpEngine` implements `Engine`.
  - `Scraper::scrape(opts) -> Document` handles content-type dispatch, charset decoding
    (`encoding_rs`) and building the formats.
- `ferrocrawl` binary: `scrape` subcommand with output to stdout or a file.
- **Tests:** against `fc-testkit`'s local fixture server (see §7). Use `assert_cmd` to run the
  real binary against the local server.
- **Accept when:** `ferrocrawl scrape http://127.0.0.1:<port>/article.html` prints clean
  Markdown that matches its snapshot.

### M5: REST server: `/v2/scrape`, `/health`, auth (`fc-server`)

- Build the axum router with shared `AppState` holding `Arc`s of the engines, stores and config.
- Middleware:
  - request ID, tracing, a body size limit, timeout, CORS (configurable), compression;
  - bearer auth, which may be disabled only on a loopback bind;
  - per-key rate limiting.
- Map errors to the envelope from §2.1, and never leak internal error chains to clients. Log
  them instead.
- Generate the OpenAPI document with `utoipa` and serve it at `/openapi.json`.
- **Tests:** `tower::ServiceExt::oneshot` tests per route, covering:
  - auth on/off;
  - a malformed body producing a 400 in the envelope;
  - SSRF-blocked URL producing a 403 with code `URL_BLOCKED`.

### M6: Browser engine (`fc-browser`)

- A browser pool with a configurable number of contexts. Use an incognito-style context per
  request so cookies don't leak between jobs. Crash detection and restart, and a hard
  per-page timeout.
- Request interception:
  - apply SSRF checks to **every** subresource and navigation;
  - block resource types per config;
  - pass through extra headers.
- Wait strategy: `load`, then network-idle (no requests for 500 ms, with a cap), then `waitFor`.
- Actions executor that maps each Firecrawl action to CDP calls, collecting screenshots,
  intermediate scrapes and JS return values into `Document.actions`.
- Screenshots: viewport or full page (PNG), returned as a data URL or saved to `screenshot_dir`
  and served at `/v2/files/{id}`.
- `mobile`: device metrics plus a mobile UA.
- Auto engine selection (§3), with an `escalated_to_browser` counter metric.
- **Tests:**
  - Unit-test the action translation layer against a fake CDP trait.
  - Real-browser integration tests are `#[ignore]` and gated on
    `FERROCRAWL_BROWSER_TESTS=1`. They use the testkit's SPA fixture, which only renders text
    after JS runs, and assert that `http` misses the text while `browser` and `auto` find it.

### M7: Crawl, map, batch and jobs (`fc-crawl`, `fc-store`, `fc-jobs`)

- **URL normalization:**
  - lowercase the scheme and host;
  - strip the default port, the fragment and tracking params (`utm_*`, `fbclid`, `gclid`);
  - sort query params;
  - optionally drop the query entirely (`ignoreQueryParameters`);
  - normalize trailing slashes and `index.html`.
  - Test it with `proptest`: normalization is idempotent.
- **Frontier:** BFS by depth with priority, a seen-set keyed on the normalized URL, scope rules
  (same host / subdomains / external / `crawlEntireDomain`), include/exclude regex compiled
  once, `limit`, `maxDiscoveryDepth`, and robots plus crawl-delay per host.
- **Sitemap discovery:** robots → `/sitemap.xml` → recursive indexes, gzip, capped at 50k
  URLs per file and a global cap.
- **Map:**
  - Union sitemap URLs, homepage links and an optional search-provider `site:` query, then
    normalize and dedup.
  - Rank by the `search` term using a simple BM25 or token-overlap score over URL path plus
    title. Titles come from sitemap data or a cheap head fetch.
- **Job store (SQLite):**
  - `jobs(id, kind, status, created_at, updated_at, expires_at, options_json, total, completed,
    error)`.
  - `job_results(job_id, seq, url, document_json)` with cursor pagination
    (`next = /v2/crawl/{id}?skip=N`).
  - `job_errors`.
  - WAL mode; migrations via `sqlx::migrate!`.
- **Job runner:**
  - bounded worker pool;
  - `CancellationToken` per job;
  - progress updates;
  - restart recovery, so jobs left `running` after a crash resume or are marked failed;
  - a retention GC task.
- **Webhooks:** POST with HMAC-SHA256 signature header (secret from config), retries with
  exponential backoff, and events per §2.4.
- **Endpoints:** `/v2/crawl*`, `/v2/batch/scrape*` and `/v2/map`. The CLI `crawl` writes one
  `.md` per page plus `index.jsonl` into `--out-dir`.
- **Tests:**
  - The testkit generates a fixture *site* in a temp dir. It has 50 pages, a cycle, a
    robots-disallowed section, a sitemap, an external link, a redirect chain, a 500 page and a
    slow page.
  - Assert the exact set of crawled URLs for different options.
  - Assert that cancellation stops work within 1 s.
  - Assert that pagination returns every result exactly once.

### M8: Search (`fc-search`)

- `SearxngProvider`: JSON API (`/search?format=json`) with categories mapped to
  `sources` / `tbs`.
- `DuckDuckGoHtmlProvider`: a fallback that parses `html.duckduckgo.com` results politely, with
  low rate limits and a clear doc warning that it's best-effort.
- Keyed providers are behind cargo features plus config (`brave`, ...). They're never the
  default.
- `/v2/search`, plus optional concurrent scraping of results through `fc-scrape`.
- **Tests:** `wiremock` serving recorded SearXNG/DDG responses from `fixtures/search/`.

### M9: LLM features (`fc-llm`)

- An OpenAI-compatible `/v1/chat/completions` client. Use `response_format: {type:
  "json_schema"}` when the server supports it. Otherwise fall back to a JSON-mode prompt, then
  extract and validate.
- Markdown chunking by headings, within the token budget plus overlap.
- `formats: ["json"]` (single page), `summary`, and the `/v2/extract` pipeline from §2.6.
- Crawl `prompt` → `CrawlOptions` (an LLM proposes the options, which are validated and clamped
  to server limits).
- Strict guardrails:
  - Treat page content as untrusted data.
  - Put it in a delimited user-message block and never in the system prompt.
  - Never let model output pick fetch targets outside the user's requested scope.
- **Tests:**
  - A `wiremock` LLM returns canned JSON, including invalid JSON, to exercise the repair path.
  - Run one optional real-model smoke test against local Ollama, `#[ignore]`.

### M10: MCP server (`fc-mcp`)

- Use `rmcp` to expose the tools from §2.7, with JSON Schemas derived via `schemars` from the
  same `fc-core` types.
- Transports: stdio (`ferrocrawl mcp`) and streamable HTTP (mounted on the same axum server at
  `/mcp`, behind the same auth).
- Long jobs return a job ID immediately; the `*_status` tools poll it.
- Keep large outputs bounded: tool results truncate Markdown past a configurable size and say
  so, offering pagination.
- **Tests:**
  - in-process client/server via `rmcp` test transport;
  - a snapshot of `tools/list`.

### M11: Caching and change tracking

- Cache key = normalized URL + hash of the output-affecting options. Storage is `moka` in front
  of SQLite, honoring `maxAge` / `storeInCache`, and `metadata.cacheState` reports hit or miss.
- changeTracking compares against the last stored Markdown for that URL. It returns
  `changeStatus` plus a unified diff (via `similar`), and a JSON diff when `json` is also
  requested.
- **Tests:**
  - Use an injected fake `Clock` for TTL behavior.
  - Use fixture pages that change between requests.

### M12: Packaging and compatibility proof

- `deploy/Dockerfile`: a multi-stage build using `cargo-chef` for layer caching. The runtime
  image is Debian slim with Chromium and fonts, running as a non-root user.
- `deploy/docker-compose.yml`: `ferrocrawl` + `searxng` (with a settings file enabling the JSON
  format) + optional `ollama` profile.
- **SDK compatibility suite** (`tests/sdk_compat/`): scripts that use the **official Firecrawl
  Python and JS SDKs** pointed at `http://localhost:3002` (via their self-host `api_url` /
  `apiUrl` option) and run scrape, crawl (with polling), map, search and extract. Run this suite
  in CI against the compose stack. **This suite is the real proof of compatibility.**
- Docs:
  - `README.md` (quick start in 3 commands, feature matrix vs. Firecrawl, what's intentionally
    excluded and why);
  - `docs/API_COMPAT.md` (field-by-field status: supported / partial / ignored / ferrocrawl
    extension);
  - `docs/OPERATIONS.md` (security model, limits, tuning).

### M13: Hardening and performance

- `criterion` benches for extraction on large fixtures, and a crawl throughput bench against the
  local fixture site.
- A load test with `oha` or `k6` against `/v2/scrape` on fixtures. Record p50/p95 and RSS in
  `docs/PERF.md`.
- Profile with `cargo flamegraph`, then fix the top hotspots (usual suspects: repeated DOM
  parses, string re-allocation in Markdown output, per-request client construction).
- Graceful shutdown: stop accepting work, drain in-flight scrapes, persist job state, close
  browsers.
- Run `cargo deny check` and `cargo audit`, then do a final pass for `unwrap`s and for missing
  `.context()`.

---

## 7. Testing strategy: how to test code that touches the web and the filesystem

Most of this system acts on remote web pages, the local filesystem and a browser. Never test
against the live internet in the default suite. Use these techniques:

1. **Pure-function core.** `fc-extract`, URL normalization, scope rules, sitemap parsing,
   robots parsing, heuristics and chunking take bytes or strings in and return values out.
   They're tested directly with fixtures and snapshots, with no mocks needed.
2. **Real local servers instead of mocks for HTTP.** `fc-testkit::FixtureServer::start()` binds
   an axum server on `127.0.0.1:0` (random port) and serves either a static fixture directory
   or a **generated site written into a `tempfile::TempDir` at test start** (pages, robots.txt,
   sitemap.xml, PDFs). It also has programmable routes: redirects, slow responses, status
   codes, content that changes per hit, and JS-only rendering.
   - Tests exercise the real reqwest stack and the real browser against it.
   - The SSRF guard needs a test-only allowlist for `127.0.0.1`, via config. Never weaken the
     default.
3. **`wiremock`** for third-party HTTP APIs (SearXNG, DDG, LLM endpoints, webhook receivers),
   with recorded responses kept in `fixtures/`.
4. **Trait seams + fakes** for things that are hard to stage: DNS (`Resolver` trait, so you can
   test "example.com resolves to 10.0.0.1"), `Clock`, the CDP layer (`BrowserDriver` trait),
   and `JobStore` (in-memory impl for fast unit tests). The SQLite impl is still tested against
   a temp-file DB.
5. **Transient filesystem state.** Every test that writes (DB, screenshots, crawl `--out-dir`)
   uses a `TempDir` that's cleaned up on drop. Tests never share paths, so they can run in
   parallel under nextest.
6. **Gated expensive tests.** Real Chromium, real Ollama and the SDK compat suite are
   `#[ignore]` + env-gated, and run in a separate CI job.
7. **Snapshot discipline.** `insta` snapshots are reviewed (`cargo insta review`), never blindly
   accepted, and each snapshot change is called out in the commit message.

Coverage target: ≥ 80% line coverage on `fc-extract`, `fc-crawl`, `fc-net` and `fc-core`,
measured with `cargo llvm-cov`. Don't chase coverage on thin wiring code.

---

## 8. Fast builds

- **Workspace split** per §3. Keep `fc-extract` and `fc-core` free of heavy deps, so the most
  frequently edited code recompiles quickly. Put `chromiumoxide`, `sqlx` and `utoipa` behind
  crates or features that the inner loop doesn't rebuild.
- **`.cargo/config.toml`:**

  ```toml
  [target.x86_64-unknown-linux-gnu]
  linker = "clang"
  rustflags = ["-C", "link-arg=-fuse-ld=lld"]     # or mold

  [target.aarch64-apple-darwin]
  # Recent Apple ld (ld-prime) is already fast; use lld only if measured faster:
  # rustflags = ["-C", "link-arg=-fuse-ld=/opt/homebrew/opt/llvm/bin/ld64.lld"]

  [build]
  # rustc-wrapper = "sccache"   # or set RUSTC_WRAPPER=sccache in the environment / CI

  [profile.dev]
  debug = "line-tables-only"

  [profile.dev.package."*"]
  opt-level = 1            # faster tests without slowing incremental builds of our crates

  [profile.release]
  lto = "thin"
  codegen-units = 1
  strip = "symbols"
  ```

- Use **`sccache`** locally and in CI (`RUSTC_WRAPPER=sccache`, plus `mozilla-actions/sccache-action`).
- Use `cargo nextest` for parallel tests and `cargo hakari` (workspace-hack) if feature
  unification causes rebuild churn.
- **Batch compiler-error fixing:** run `cargo check --workspace --all-targets --message-format
  short`, fix every reported error in one pass, and only then re-run. Don't do one error per
  cycle.

---

## 9. Security and robustness checklist (verify before M12 ships)

- [ ] SSRF guard covers: initial URL, every redirect, browser navigations and subresources,
      webhook targets, sitemap URLs, and the LLM/search base URLs. The last two are exempted
      only via explicit config.
- [ ] Response, decompression (zip-bomb) and sitemap entry caps.
- [ ] Regexes from users are compiled with size limits (`regex::RegexBuilder::size_limit`) and
      a cap on count.
- [ ] Job and page limits are enforced server-side regardless of the request (`limit` is
      clamped).
- [ ] API keys are compared in constant time and never logged. Request logging redacts
      `Authorization` and user-supplied headers.
- [ ] The browser runs with a sandbox and no persistent profile. Downloads are disabled.
- [ ] LLM prompt-injection posture: page content is data, and model output can't widen scope.
- [ ] Graceful behavior when Chromium, SearXNG or the LLM is absent: a clear error code and a
      `doctor` hint. No panics.

---

## 10. Working rules for the agent

- Confirm you're in the project root before every file-changing step.
- Keep `docs/STATUS.md` current. If the session may end, write the progress and next steps
  there first.
- Prefer boring, well-maintained crates. Write an ADR (`docs/adr/NNNN-*.md`) for each
  significant choice (browser driver, readability engine, DB) explaining the alternatives and
  why one won.
- Run a quick spike before committing to a crate when quality matters (readability engine,
  HTML→Markdown): compare 2 candidates on the fixture corpus and record the results in the ADR.
- Don't invent Firecrawl API fields. Verify them in the docs and note the source in
  `API_COMPAT.md`.
- Ask the human before:
  - adding any dependency with a non-permissive license (GPL/AGPL/SSPL);
  - adding any feature that would need a paid service to work;
  - weakening a security default.
- Commit after each logical unit with a descriptive message. Run the full test suite first;
  never commit red.

---

## 11. Explicitly out of scope (state in README)

- Hosted billing, credit accounting, teams or dashboards.
- Anti-bot evasion: stealth fingerprints, CAPTCHA solving, proxy rotation networks.
- Logging in to sites on a user's behalf. (A user-supplied cookie/header passthrough is fine.)
- Firecrawl's proprietary or hosted-only features (e.g. its hosted "agent" research product,
  hosted monitors). These can be added later as composites of scrape, search and LLM, but not
  in v1.

---

## 12. Definition of Done (v1.0)

1. `docker compose up` brings up ferrocrawl + SearXNG; `ferrocrawl doctor` reports all green.
2. The official Firecrawl Python and JS SDKs, pointed at the local base URL, pass the compat
   suite for scrape, batch scrape, crawl, map and search. Extract also passes with the Ollama
   profile.
3. MCP stdio server works from Claude Code / Claude Desktop config, and `tools/list` matches its
   snapshot.
4. The CLI `scrape`, `crawl`, `map` and `search` commands work offline against fixtures and
   online against real sites.
5. `cargo fmt --check`, `cargo clippy -D warnings`, `cargo nextest run --workspace`,
   `cargo deny check` and the gated browser tests are all green in CI.
6. README, API_COMPAT, OPERATIONS and PERF docs are written. Every milestone has its own commits,
   and `docs/STATUS.md` says "v1.0 complete".
