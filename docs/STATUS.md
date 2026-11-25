# Status

**Scope was cut on 2026-11-25.** ferrocrawl is a local scraping, crawling, search, parsing and browser
tool for AI agent sessions. It is **not** a complete Firecrawl replacement: monitors, the team API,
the research agent, `/v1` and container packaging are not built and not planned. `docs/PARITY.md`
lists what is missing.

## Release phases

| Phase | Milestones | State |
|---|---|---|
| 1. Foundation | M0, M0a, M1 | **complete** (2026-11-20) |
| 2. Safe fetch + extraction + CLI scrape | M2, M3, M4 | **complete** (2026-11-20) |
| 3. REST server + browser | M0b, M5, M6 | **complete** (2026-11-22) |
| 4. Cache, crawl, map, batch, jobs → **R1 `v0.1.0`** | M8, M9 | in progress |
| 5. Search + LLM features | M10, M11 | M10 search merged (2026-11-24); M11 LLM features merged (2026-11-25), `/v1/extract` left to M19 |
| 6. Documents, parse, media | M7, M17 | merged (2026-11-25) |
| 7. Interact, agent, monitors | M12–M14 | M12 interact merged (2026-11-25); M13 and M14 cut (unfinished M14 work: branch `int-monitor`) |
| 8. Indexes, tools, team, v1, MCP, CLI | M15, M16, M18–M20 | M20 merged (2026-11-24); M15, M16 merged (2026-11-25); M18 and M19 cut (unfinished M18 work: branch `int-monitor`) |
| 9. Packaging, compat proof, hardening → v1.0 | M21, M22 | cut; a focused security check was done instead (2026-11-25) |

## Phase 1: what was delivered

- **M0: bootstrap and build hygiene**
  - **Crates and toolchain:** 25 crates plus the `ferrocrawl` binary and `xtask`, on a pinned
    toolchain (1.100.0).
  - **Lint policy:** `unsafe_code` is forbidden; `unwrap`, `expect`, `panic`, `todo`,
    `unimplemented` and `dbg` are denied. Test code is exempt through `clippy.toml`.
  - **Dependencies:** selected once in `[workspace.dependencies]`, with `Cargo.lock` committed
    and permissive licenses only in `deny.toml`.
  - **Linker:** an opt-in fast-linker file, `.cargo/fast-linker.toml`.
  - **Tooling:** `cargo xtask deps` and `doctor-build`, and a `justfile`.
- **M0a: contract freeze**
  - **Pins:** `spec/pins.toml` pins 21 files from `firecrawl/firecrawl-docs@86942e1` with their
    SHA-256s. They're fetched from the immutable `raw.githubusercontent.com` URL at that SHA,
    and no raw bytes are committed (ADR 0002).
  - **Parity report:** `cargo xtask parity` produces `docs/PARITY.md` (1,825 items, 80
    operations). `parity.toml` annotates each item with its target milestone.
  - **Pinned clients:** `firecrawl-py` 4.57.0 (`uv.lock`), and `@mendable/firecrawl-js`
    4.54.0, `firecrawl-mcp` 3.41.0 and `firecrawl-cli` 1.30.0 (`package-lock.json`).
  - **Wire fixtures:** captured for every pinned SDK method (81 Python and 80 JS requests),
    using `tests/compat/capture.sh`.
  - **Docs:** `docs/CONFLICTS.md` (C-001 to C-012), `docs/API_COMPAT.md`, `docs/DESIGN.md`,
    ADR 0001 and ADR 0002.
  - **CI:** the parity job.
- **M1: wire DTOs, domain types and errors**
  - **`fc-core`:** the error taxonomy, IDs, `Clock`, config with validation (per the revised
    §5), and the scrape and job domain models.
  - **`fc-wire`:** scrape, crawl, map, batch, search and extract request DTOs, with validation
    and `FEATURE_NOT_IMPLEMENTED` for unbuilt options; exact-shape document and error
    serialization.
  - **`fc-testkit`:** a contract validator with an OpenAPI 3.0 → JSON Schema shim that fails
    closed.
  - **CI:** the contract-example job, which covers:
    - upstream request examples;
    - upstream response examples;
    - captured SDK requests;
    - a negative test where a missing required field must fail.

## Verification evidence (2026-11-20)

| Command | Result |
|---|---|
| `just ci` (fmt-check, check, clippy (all and no-default features), deps, deny, test, test-contract, test-doc, parity-check) | exit 0 |
| `cargo nextest run --workspace --locked --no-tests=fail` | 41 passed, 0 skipped |
| Contract-example selection (`binary(contract) \| test(/contract\|conform\|rejects/)`) | 16 passed (25 not selected) |
| `captured_sdk_requests_parse` | 37 captured requests parsed; 3 explicitly `FEATURE_NOT_IMPLEMENTED` (Alexandria) |
| `spec_request_examples_parse` | 2 examples parsed; 1 placeholder template counted separately |
| `cargo deny check` | advisories, bans, licenses and sources all ok |
| `cargo xtask deps` | dependency diagram OK |
| Fresh clone: `xtask fetch-spec` + `xtask parity` + `git diff --exit-code docs/PARITY.md` | green |
| Fresh clone: full nextest and contract selection | 41 passed and 16 passed |
| `tests/compat/capture.sh` | all requests recorded for both SDKs |

**Skipped or not run:**

- **GitHub Actions:** never executed, because there's no remote. Every job was run locally
  instead, as listed above — but local runs are not equivalent evidence: they reuse this
  machine's environment (sccache is on `PATH` here) and so cannot surface CI-environment
  failures. The workflow-level `RUSTC_WRAPPER: sccache` added in `bbd4588` is the case in
  point: it passed locally yet would have failed the deps, parity and contract-example
  jobs on `ubuntu-latest`, which does not preinstall sccache. `c2010d5` scopes the wrapper
  to the clippy and test jobs that install it; the GHA jobs remain unverified on a real
  runner.
- **Gated suites:** none exist yet.
- **Per-commit builds:** each commit was not built individually. One intermediate commit,
  `b2ec81e` (fc-testkit), fails `cargo fmt --all --check`, not `clippy -D warnings`: the
  arguments of its single-line `#![expect(clippy::panic, reason = "...")]` attribute
  exceed rustfmt's function-like-attribute width budget (`attr_fn_like_width`, 70 by
  default), so rustfmt requires the attribute split across lines. `6501448` makes exactly
  that rewrap and fixes it. (Both `clippy -D warnings` variants pass at `b2ec81e`; this
  corrects an earlier draft of this record, which misattributed the failure to clippy.)
  Beyond the `b2ec81e` worktree re-check, this record holds no per-commit build evidence:
  from `6501448` on, per-commit cleanliness rests on each commit message's own recorded
  verification — a full `just ci` run in some, partial fmt/clippy/nextest checks in
  others, and no recorded run in the rest — and this record does not re-verify those
  claims.

## Deviations from the plan (recorded for review)

1. **The route-coverage test (M0a) is deferred to M5.** There's no `axum` router to compare
   against yet. It will be added as `#[ignore]` with the first router and un-ignored at M21.
2. **M1 covers only part of the wire surface.** It has DTOs for scrape, crawl, map, batch
   scrape, search and extract, plus the document and error responses. DTOs for the other
   operations (agent, monitor, interact, parse, indexes, team, v1, and the SDK-only endpoints
   C-001, C-009, C-010 and C-011) land with their milestones. `docs/PARITY.md` tracks every
   item, and none is marked implemented early.
3. **The MCP server and CLI are pinned but not exercised.** Their `tools/list` snapshot and
   CLI parity are M20.

## Post-review fixes (2026-11-20)

Remediation of the phase-1 review (findings were raised against `a222585`; applied and
re-verified at `147cba3`+):

- **Fixed:** `xtask fetch-spec --update` now reports *why* the GitHub commits-API call
  failed (curl's exit status and captured stderr) instead of a bare "could not query the
  latest revision" line. Unauthenticated API calls are rate-limited, so a CI failure needs
  the HTTP status vs timeout vs DNS cause in the log.
- **Already resolved by later commits, re-verified here:** the `Cargo.lock` matches the
  25-crate manifests (`fc-core`/`fc-wire`/`fc-testkit` landed in 72ce949/b2ec81e/2c792b2, so
  `--locked` builds pass); the root test run covers `xtask` (CI and the justfile invoke
  `nextest run --workspace --locked`, which lists xtask's 4 tests); and `docs/DESIGN.md`
  (e9f124b) holds the dependency diagram that `cargo xtask deps` enforces.

Verification, in a clean worktree at `147cba3` plus this fix: `cargo fmt --all --check`,
`cargo check --workspace --all-targets --locked`, clippy `-D warnings` (all-features and
no-default-features), `cargo deny check`, `cargo xtask deps`, `cargo xtask fetch-spec`,
`cargo nextest run --workspace --locked --no-tests=fail` (41 passed, xtask's 4 included),
`cargo test --workspace --doc --locked`, and `cargo xtask parity` with
`git diff --exit-code -- docs/PARITY.md` — all green.

## Phase 2: what was delivered (2026-11-20)

- **M2: policy and networking**
  - **`fc-policy`:** egress rules (blocked IPv4/IPv6 ranges including embedded-IPv4 forms,
    schemes, userinfo, ports, forbidden headers, cross-origin header stripping), RFC 9309
    robots handling, security-profile checks and the threat-protection engine.
  - **`fc-net`:** `TargetFetcher` with a guarded DNS resolver (every connection address is
    validated), manual per-hop redirects, split timeouts, a streamed byte cap, proxy tiers
    with `auto` escalation, a per-host limiter and a block-signal classifier; `RobotsCache`;
    `ServiceClient`; `WebhookClient` with the documented HMAC signature.
  - **`fc-adblock`:** network and cosmetic filtering on Brave's `adblock` engine.
- **M3: extraction**
  - **`fc-extract`:** the fixed pipeline (decode, analyze raw DOM, select main content, clean,
    convert), highlights, branding-from-styles, and a 36-page self-authored fixture corpus
    with semantic assertions (ADR 0003).
  - **`fc-pii`:** pattern-based redaction for the EMAIL, PHONE, FINANCIAL and SECRET buckets.
- **M4: first vertical slice**
  - **`fc-scrape`:** the HTTP scrape orchestrator; unbuilt options fail with
    `FEATURE_NOT_IMPLEMENTED` before any fetch.
  - **`ferrocrawl` CLI:** `scrape` and `adblock-update`, with config loading (file, env
    overrides, validation).
  - **`fc-testkit`:** `FixtureServer` and the loopback test config.

### Phase 2 verification evidence

| Command | Result |
|---|---|
| `just ci` on `phase-2` after merging `main` | exit 0 |
| `cargo nextest run --workspace --locked --no-tests=fail` | 186 passed, 0 skipped |
| Contract-example selection | 29 passed |
| `cargo deny check`, `cargo xtask deps`, parity check | all ok |

These numbers measure the phase-2 tip (`7fc2bf6`, after the first `main` merge,
`5a1135f`), not the current tree: the review-fix commits merged since then add tests, so
re-running the same commands today selects more. The current count is in the latest
post-review verification paragraph below.

**Skipped or not run:** the `fc-extract` cargo-fuzz target (needs nightly); GitHub/GitLab CI
(no remote); the fetcher against real proxies (none configured). Happy-Eyeballs fallback has
no dedicated test: every address reqwest can try comes from the guarded resolver.

### Phase 2 deviations and decisions for review

1. **The egress proxy (`fc-egress`) and the scoped-TLS test moved to Phase 3.** `fc-egress`
   only matters once the browser exists (M0b/M6). `skipTlsVerification` uses a dedicated
   client keyed by the flag; an HTTPS fixture test for it lands with M5.
2. **Robots on `/scrape` (CONFLICTS C-015):** checked by default; needs review.
3. **`redactPII` (CONFLICTS C-016):** only `{"mode":"fast"}` until the LLM lands in M11.
4. **Threat protection** is implemented as an engine in `fc-policy` but not yet wired to the
   `threatProtection` request field (still `FEATURE_NOT_IMPLEMENTED`); wiring lands with the
   team policy API in M18.
5. **Ad-block lists** are downloaded by `ferrocrawl adblock-update` with a plain client, not
   refreshed automatically; scheduled refresh lands with the server (M5).
6. **Main-content quality** is measured only on a self-authored corpus (ADR 0003).
7. **Subagent isolation slipped:** the `fc-extract` subagent wrote into the lead's `phase-2`
   worktree instead of its own, then created an unused `phase-2-extract` worktree.

## Phase 2 post-review fixes (2026-11-20)

Remediation of the M2 review raised against `60f1e28` (fc-net), applied on `main`:

- **Fixed (high): `socks5://` proxies bypassed the guarded resolver.** Proxied clients got
  no custom `dns_resolver`, so a `socks5://` (or `socks4://`) proxy made reqwest resolve the
  fetch target locally with the *system* resolver and hand that unchecked address to the
  proxy — breaking §1.6's "no second unchecked lookup". Clients for the local-resolve socks
  schemes now attach `GuardedResolver`, so the tunnel address always passed policy. Tradeoff:
  the dial to a *named* proxy host is guarded too, so private named socks proxies need a
  `target_allowlist_cidrs` entry; IP-literal proxies are dialed directly and unaffected.
  Pinned by two fake-socks tests: the CONNECT target is the guarded resolver's answer, and a
  rebound private answer is refused before the proxy is contacted. Both fail without the fix.
- **Fixed (medium): `auto` escalation could retry on the same country proxy.** Escalation
  used `pool("enhanced", country)`, which prefers a country-tagged pool — the pool that just
  served the blocked attempt. Escalation now uses the enhanced tier unambiguously and warns
  instead of retrying when no enhanced tier is configured (`pool` prefers a country pool for
  the first attempt too, so any country-pool "fallback" would be a same-proxy retry).
  `proxy_used` now reports `country:XX` when a country pool served a fetch; the wire's
  `proxyUsed` stays a tier name (`basic`/`enhanced`). Pinned by a fake-socks test asserting
  the retry goes to the enhanced proxy, which fails without the fix.
- **Fixed (medium): an oversized robots.txt lifted a site's restrictions.** A robots.txt over
  the 512 KiB cap failed the fetch and mapped to `AllowAll`, discarding the site's rules.
  The robots fetch now truncates at the cap (`FetchRequest::truncate_at_cap`) and parses the
  prefix, as RFC 9309 §2.5 requires. Pinned by a 600 KiB fixture whose `Disallow` rules are
  applied; fails without the fix.
- **Fixed (low):** webhook callers can no longer duplicate `Content-Type` or
  `X-Firecrawl-Signature` (rejected with `BadRequest` before delivery); a requested proxy
  tier that isn't configured fetches directly with a warning (previously only `enhanced`
  warned); the robots cache is bounded (expired entries first, then least-recently-fetched,
  `DEFAULT_MAX_CACHED_RULES` = 4096, overridable via `RobotsCache::with_max_entries`); and
  fc-net's unused `serde_json` dependency is removed.
- **Already fixed on `main`, re-verified here:** the two findings reported as persisting —
  the workflow-level `RUSTC_WRAPPER: sccache` (scoped to the clippy/test jobs by `c2010d5`)
  and the `b2ec81e` fmt-vs-clippy mis-statement (corrected by `215270e`).
- **Recorder-stub record corrected (low): the `ca2a69a` commit message over-attributes the
  params-preview symptom to the JS SDK.** Re-verified here by driving both pinned SDKs
  against the literal pre-fix recorder (`c3c2b90`) and the current one: firecrawl-js
  4.54.0's `crawlParamsPreview` printed `ok` in *both* runs — `res.data.data || {}` accepts
  an array, and the pre-fix stub answered HTTP 200 with `success: true` — so the message's
  "error instead of ok" symptom does not exist for JS. firecrawl-py 4.57.0's
  `crawl_params_preview` did print `error` before the reorder (`AttributeError: 'list'
  object has no attribute 'items'`: py iterates `data.items()`, and `status_body` serves
  `"data": [DOC]`, a list) and `ok` after, so the claim holds for py. The recorded requests
  for these calls are byte-identical across the reorder, so "no fixture regeneration
  needed" holds. The reorder is kept: it restores the intended `{success, data: {url,
  limit}}` stub shape for `POST /crawl/params-preview`, matching the `/crawl/active`
  ordering, and un-breaks the py capture line. Stub responses stay non-normative (only
  recorded *requests* are fixtures); and amending `ca2a69a` would rewrite every later hash
  this record cites (`c2010d5`, `215270e`), so this note is the correction of record.

Verification on this tree: `cargo fmt --all --check`, `cargo check --workspace --all-targets
--locked`, clippy `-D warnings` (all-features and no-default-features), `cargo deny check`,
`cargo xtask deps`, `cargo nextest run --workspace --locked --no-tests=fail` (197 passed,
including 8 new fc-net regression tests), the contract-example selection (24 passed),
`cargo test --workspace --doc --locked`, and the parity check — all green. The fake-socks
regression tests were also each confirmed to fail with its fix reverted.

## Phase 2 re-review fixes (2026-11-20)

A re-review of the M2 remediation (`8c06bf4`) passed: its goals are delivered as its
message and the section above record. The same pass re-verified nine findings carried
from earlier reviews and remediated them in `ce79f5d`, `06f887a`, `9d10384`, `22290a8`,
`b6ab73b`, `6928b65` and this commit:

- **`ce79f5d`:** contract `violations()` no longer lists a leaf once per failing union
  branch (order-preserving dedup), so its "one violation per failed leaf" doc holds.
- **`06f887a`:** the CI contract-example job's filter matches the justfile's
  (`test(/contract|conform|reject/)`), so the reject-spelled fail-closed tests run in
  the job whose purpose they serve.
- **`9d10384`:** search `toolDetail` is rejected `FEATURE_NOT_IMPLEMENTED` naming the
  field (unit-tested), and the `/crawl` delay cap above `Duration::MAX` is registered
  as C-017.
- **`22290a8`, `b6ab73b`:** C-003's and C-013's `origin`/`lang`/`country` evidence now
  states the verified pinned facts instead of greppable-false claims.
- **`6928b65`:** the clippy job installs clang/lld again, and its comments state the
  real mechanism (check-mode builds link build scripts and proc macros).
- **Here:** the phase-2 verification table above is scoped to the tree it measured
  (`7fc2bf6`), and the per-commit builds bullet attributes per-commit cleanliness to
  commit messages instead of presenting it as record-verified.

Verification on this tree (`b6ab73b` plus this docs-only change): `just ci` exit 0 —
fmt-check, check, clippy in both feature configurations, deps, deny,
`cargo nextest run --workspace --locked --no-tests=fail` (202 passed, 0 skipped), the
contract-example selection `binary(contract) | test(/contract|conform|reject/)` (34
passed; the pre-`06f887a` `rejects` spelling selects 25), doc tests, and the parity
check with no `docs/PARITY.md` diff.

## Phase 3: delivered and verified (2026-11-22)

- **M0b:** enforcing egress gateway and isolated Chromium containers; real-browser tests
  cover private IPs, metadata names, redirects, subresources, Workers, WebSocket, WebRTC
  and DNS over HTTPS. See ADR 0004 and ADR 0005.
- **M5:** authenticated scrape and status routes, principal ownership, health/readiness,
  admin metrics, rate limits, signed artifact URLs with safe delivery headers, scoped HTTP
  TLS verification, and official SDK scrape compatibility.
- **M6:** browser rendering, actions, screenshots/PDF, emulation, profiles, ad blocking,
  branding, CLI/server integration and initial `doctor` checks. Auto-mode fallback is
  recorded in C-018. Config loading excludes logging and test-gate environment variables.

Verification on `0767fba` (documentation corrections follow):

| Command | Result |
|---|---|
| `just images` | both isolation images rebuilt successfully |
| `just ci` | exit 0; 253 default tests passed, 7 ignored; 40 contract tests passed; fmt, check, both clippy configurations, dependency graph, deny, doc tests and parity check passed |
| `PATH=/opt/homebrew/bin:$PATH just test-compat` | pinned Python and JS SDK scrape test passed |
| `PATH=/opt/homebrew/bin:$PATH just test-gated` (three consecutive parallel runs) | 6 passed each run, including all 5 real-browser tests and the SDK test |

The first gated attempt failed because `/usr/local/bin/node` is x86_64 on this ARM Mac;
using the existing native Node from `/opt/homebrew/bin` fixed test setup without changing
system configuration. The earlier emulation flake did not reproduce in these runs; this
is repeatability evidence, not a claim that its unknown cause was fixed.

The all-routes coverage gate remains ignored until M21. Podman/native Linux, browser TLS
scope, browser proxy tiers and stale-container sweeping remain unverified or pending as
listed in the handoff. No remote CI ran.

## Phase 4 plan (M8, M9)

1. Review and integrate the existing crawl library, retaining the patched URL dependency.
2. Add persistent cache/history and their privacy/TTL behavior (M8).
3. Wire map and its principal-scoped past URLs, then transactional jobs, leased work,
   crawl/batch routes, cancellation, pagination, encrypted ZDR results and webhook outbox.
4. Verify restart/replay safety and the pinned SDK polling workflows before the R1 gate.

The LLM and document-parser side work remains unreviewed; its presence does not complete
M7 or M11, and Phases 5–9 are still pending.

### Phase 4 checkpoint: crawl library integration (2026-11-22)

Reviewed and integrated `wt-crawl`: URL identity, scope truth table, in-memory frontier,
step planning, bounded sitemap discovery and the map engine. These are library components;
no crawl or map endpoint is claimed by this checkpoint. The URL dependency remains 2.5.9.

Review fixes: map now prechecks egress before discovery or cache reads, has a 30-second
whole-operation default deadline and cancellation boundary, and partitions sitemap caches
by location/language as well as principal and origin. New tests reproduced the blocked
metadata-target success and location-cache collision before the fixes.

`just ci` passed: 345 default tests (7 ignored), 43 contract-selection tests, formatting,
workspace checks, both clippy configurations, dependency graph, advisory/license checks,
doc tests and unchanged parity report. All 92 crawl-library tests passed. Browser/SDK gated
runs were not repeated for this library-only integration; Phase 3 evidence remains above.

### Phase 4 checkpoint: map REST/CLI and durable URL inventory (2026-11-22)

- Added `POST /v2/map` behind the existing authentication, rate-limit and body-limit layers,
  plus `ferrocrawl map` with text/JSON/file output. Pinned SDKs now exercise map as well as scrape.
- Map combines page links, sitemaps and prior successful scrapes owned by the caller. SQLite
  URL history survives restart, expires on an injected clock, is bounded per principal and
  omits ZDR, sensitive requests and explicit cache opt-outs. Added
  `storage.past_url_retention_hours` (default 168), independent of job retention.
- Search filters history before applying the result limit; a regression test failed before
  this fix. Cached sitemaps are isolated by principal and source location.
- Contract-conforming route and CLI tests cover discovery modes, query handling, search,
  limits, policy/auth failure, cancellation and history privacy. See `docs/API_COMPAT.md`.

Verification: all `just ci` stages passed (352 default tests, 7 ignored; 45 contract-selection
checks; fmt, workspace check, both clippy configurations, deps, deny and doc tests). Its
initial parity check detected the intentional report change; after staging the regenerated
report, `just parity-check` passed. Parity is now 82 implemented, 5 emulated, 1738 missing.
`PATH=/opt/homebrew/bin:$PATH just test-gated` passed all 6 tests, including real Chromium
and the pinned Python/JS scrape-and-map calls. `just test-compat` also passed before the final
history-limit fix; the final gated run exercised that fix with both SDKs again.

M8 (the source cache and change tracking) is now complete. M9 (durable crawl/batch jobs)
has its first slice landed — the leased, transactional, restart-safe job lifecycle in `fc-store`
— but remains in progress on its HTTP routes, pagination, encrypted ZDR results and the webhook
outbox. Map lacks search-engine supplementation (M10) and explicitly rejects its unbuilt
threat/audit fields. No R1 release or tag is claimed.

### M11 library checkpoint (2026-11-22; Phase 5 remains incomplete)

Reviewed `wt-llm` against current dependencies and integrated its library: configured
OpenAI-compatible chat/embedding clients, bounded structured-output repair, chunked
extraction/merging, provenance, summaries/questions/product/menu, cleaning, PII and injection
checks, crawl-parameter derivation, concurrency/token accounting and endpoint-specific ZDR
approval tracking. Schema references resolve only from local/operator-supplied data; the
wiremock tests verify no remote-schema fetch. Merge policy now lives in `docs/DESIGN.md`.

`just ci` passed: 493 default tests (8 ignored), 50 contract-selection tests, both clippy
configurations and all other gates. This includes all 141 deterministic LLM tests.
`FERROCRAWL_LLM_BASE_URL=http://10.0.0.222:11434/v1
FERROCRAWL_LLM_MODEL=qwen3.8:27b-mlx just test-llm` passed the real-model smoke test
(summary, question, schema extraction, benign/injected-content checks) in 15 seconds.
Only the committed artificial fixture text was sent to this local model.

Added a separate `just test-llm` gate, requiring explicit model configuration. The existing
browser/SDK gate excludes this test so it does not silently require or invoke a model.
API scrape/extract/search wiring and persisted approval-ledger/operator controls remain
pending; no LLM endpoint or request field is marked implemented by this library integration.

### Phase 4 checkpoint: source cache and change tracking (M8, 2026-11-22)

- `fc-store` gained a persistent `source_cache` table (storage class 1) and `change_history`
  table (class 3), each partitioned by principal, each bounded per principal, cache rows
  expiring on the injected clock. `StoredSourceCache` in `fc-scrape` exposes `SourceCache`
  and `ChangeHistory` traits over it.
- The scraper serves and stores the *pre-transformation* source (body, final URL, status,
  content type, warnings) keyed by `sha256(normalized URL + source-affecting-options hash)`;
  privacy transformations and flow-control options are excluded from the key, so a hit is
  rebuilt through the same pipeline and re-applies the requested redaction. Entries are never
  written for sensitive, ZDR or `storeInCache: false` requests; `lockdown` is cache-only (a
  miss never fetches and never logs the URL); `minAge` is a cache-only lookup; `maxAge: 0`
  bypasses the read but still populates.
- Change tracking records per-principal, per-tag Markdown snapshots (not expired, but bounded)
  and reports `new`/`changed`/`same`/`removed` with an optional git-diff. `removed` is reported
  only on positive evidence (404/410). The `json` mode and `schema`/`prompt` remain `M11`.
- Added `storage.cache_max_entries` (default 1024) and `storage.change_history_max_entries`
  (default 256), validated as strictly positive; a `shared_cache` partition shares
  credential-free entries across principals. The server wires the cache and history into
  `AppState` and the retention loop now sweeps expired cache rows.

Verification: all `just ci` stages passed — 513 default tests (8 skipped), 50 contract-selection
tests, fmt, workspace check, both clippy configurations, dependency graph, `cargo deny check`,
doc tests and a regenerated parity report. Parity is now 89 implemented, 5 emulated, 1731
missing (the seven new items are `maxAge`, `minAge`, `lockdown`, `storeInCache`, the
`changeTracking` format and its two response fields, git-diff mode only). The eleven new
`fc-scrape::cache` integration tests cover TTL expiry on the injected clock, `maxAge: 0`
bypass, `minAge` cache-only lookup, `lockdown`, sensitive/ZDR/opt-out exclusion, per-principal
isolation and the `shared_cache` partition, redaction re-application on a hit, source-affecting
option divergence, per-principal bounds and `new`/`changed`/`same`/`removed` tracking that
survives a restart. Gated browser/SDK runs were not repeated for this HTTP-only integration;
Phase 3 evidence remains above. No R1 release or tag is claimed.

### Phase 4 checkpoint: durable job lifecycle (M9, in progress, 2026-11-23)

- `fc-core` gained the async-job domain: `JobKind` (crawl / batch_scrape / extract / agent), a
  `JobState` machine (`queued` → `running` → `succeeded` / `failed` / `cancelled` / `timed_out`)
  with the terminal set, the coarser `JobStatus` the contract exposes (`scraping` / `completed` /
  `failed` / `cancelled`), and the lease/attempt model (`Lease`, `ClaimedJob`). Domain-only, no
  I/O. Map and scrape stay synchronous and are not represented.
- `fc-store` gained a principal-owned `jobs` table (storage class 2, expiry-swept). A claim is an
  atomic `UPDATE ... RETURNING`: a lease carries a clock expiry, so a crashed worker's job lapses
  and is reclaimable; attempts are bounded and a lapsed lease at the limit is swept to `timed_out`.
  `finish` and `cancel` are idempotent and owner-scoped, so a terminal job is never leased or
  re-cancelled and a foreign principal reads nothing. A heartbeat extends only the current
  holder's lease; a duplicate create rolls back and leaves no partial row; jobs round-trip across
  a restart (`open_path`).
- Added `storage.job_lease_secs` (default 300) and `storage.job_max_attempts` (default 3),
  validated strictly positive / at-least-one; the hourly retention sweep now purges expired job
  rows alongside scrape results, URLs and the source cache.
- No HTTP routes, pagination, encrypted ZDR results or the webhook outbox are added in this
  slice; they remain the next M9 steps. No parity item is marked implemented (the job endpoints
  are not yet served).

Verification: all `just ci` stages passed — 572 default tests (8 skipped), 53 contract-selection
tests, `cargo fmt --check`, workspace `check`, both clippy configurations, `cargo xtask deps`,
`cargo deny check` and doc tests. The new `fc-store::jobs` tests cover a single lease with no
double-claim, a lapsed-lease reclaim, a heartbeat that only extends the holder, a cancelled or
timed-out job that is never leased, idempotent and owner-scoped finish/cancel, a non-terminal
finish rejected, a duplicate create with no partial row, and a job that survives a restart. Gated
browser/SDK runs were not repeated for this storage-layer integration; Phase 3 evidence remains
above. No R1 release or tag is claimed.

### M7 library checkpoint (2026-11-23; Phase 6 wiring pending)

Reviewed and integrated `wt-docparse`'s `fc-docparse` library: detection and parsing of
PDF (glyph positions → reading-order layout heuristics, with OCR fallback for image-only
pages), DOCX/DOCM and PPTX/PPTM (ZIP + XML), XLSX/XLSM/XLSB/XLS (`calamine`, behind used-area
and expansion checks), ODT/ODP/ODS (ZIP + XML), legacy DOC/PPT (compound file + the published
binary record structures), RTF, EPUB/HTML (through `fc-extract`), CSV/TXT/Markdown, and raster
images (PNG, JPEG, JPEG 2000, TIFF, GIF, BMP, WebP, AVIF) to Markdown plus per-page Markdown and
typed `blocks` for PDFs. Every parse is synchronous, network-free and bounded by `ParseLimits`
(input size, PDF pages, inflated archive bytes and entry count, image pixels, spreadsheet cells,
nesting depth); ZIP entries inflate through counting readers; a `CancelFlag` stops between pages,
sheets and archive entries; the only child process is the optional `tesseract` engine, run without
a shell. A `xtask gen-doc-fixtures` target regenerates the licensed-clean document corpus under
`fixtures/docs/`, consumed by the `corpus` and `dump` integration tests.

The library is integrated but **not yet wired** into `fc-scrape` (the `parsers` option and
document content-type routing) or the `/v2/parse` and `/v2/parse/formats` endpoints; that wiring
is the remaining M7 work. No `/v2/parse` or `parsers` item is marked implemented by this
integration.

Verification: `cargo check --workspace --all-targets --locked` passes after reconciling the
lock; `cargo nextest run -p fc-docparse --locked --no-tests=fail` passes all 45 docparse tests,
including the generated-corpus test. The full workspace suite was re-run after the merge.

### Phase 4 checkpoint: crawl and batch jobs (M9, 2026-11-24)

- **Storage (`fc-store`):** work items, aliases, results, errors, idempotency records and the
  webhook outbox. Every worker write is an immediate transaction fenced on the job lease. ZDR
  requests and results are sealed with a per-job memory-only AES-256-GCM key.
- **Engine (`fc-crawl::runner`):** drives the existing plan/step logic over the durable frontier;
  no transaction is held across network work. Retries use backoff with jitter, and the durable
  side-effect marker stops any replay of browser actions.
- **Runner (`fc-jobs`):** claims, heartbeats, per-principal limits, deadline, cancellation,
  graceful shutdown, and webhook delivery on the documented schedule.
- **Routes (`fc-server`):** crawl and batch start, status, errors and cancel, plus active crawls.
  New codes: `ACTION_OUTCOME_UNKNOWN`. New key: `storage.webhook_secret`. See CONFLICTS C-019 to
  C-024.
- **R1 documents:** `README.md`, `docs/OPERATIONS.md` (draft) and an agent skill in
  `skills/ferrocrawl`.

Verification: `just ci` exit 0 (606 default tests, 8 skipped; 55 contract-selection tests). The
job suites passed five further consecutive runs. `just test-compat` passed with both pinned SDKs
running their own crawl and batch loops. The pinned `firecrawl-mcp` 3.41.0 scrape, map, crawl and
crawl-status tools were exercised by hand against `ferrocrawl serve`. Nine deliberate defects
were injected (no cancellation, no recovery, no fence, no release, ZDR content in webhooks, wrong
`next`, robots ignored, retry after effects, replay after a crash); each made a test fail or hang.
The cancellation test initially missed its defect and was rewritten. Parity is now 262
implemented, 13 emulated, 1550 missing.

**Not verified:** `just test-gated` (real Chromium) was not run because Docker was not running,
so the side-effect marker is proven with a scripted scraper, not a real browser. Batch and crawl
items that inherit a scrape option's status rest on the shared parser and pipeline plus one
batch options test; they have no per-option job test. Real GitHub Actions still never ran.

**Remaining for R1:** the gated browser run, a real-browser submission-counting test, the
security checklist review for HTTP fetching, ownership and storage, then merge to `main` and tag.

### Phase 5 checkpoint: search (M10, 2026-11-24)

`POST /v2/search`, its feedback endpoint, map supplementation and a local SearXNG recipe are merged;
see `docs/features/search.md`. The DuckDuckGo fallback and map supplementation are off by default
(C-038). Parity is now 348 implemented, 26 emulated, 1451 missing. wt-monitor is **not** merged.

The history from `5c6a88e` was rewritten so that each review fix sits in the commit that introduced
the defect. The counts in earlier checkpoints are those measured at the time.

### Phase 8 checkpoint: MCP server and CLI (M20, 2026-11-24)

`ferrocrawl mcp` (stdio and streamable HTTP) and the CLI are merged; see `docs/features/mcp.md`. Service
assembly moved from `serve()` to `Engine`. Client commands no longer read `./ferrocrawl.toml` and keep
their data in the per-user directory.

### Background service and menu bar app (2026-11-25)

`ferrocrawl service`, the native `just deploy` and the macOS menu bar app are merged; see
`docs/features/menubar.md`. The service uses the per-user configuration and data directory, so it
shares a database with the CLI and `ferrocrawl mcp`. The Compose recipes are now `compose-*` (C-100).
No contract items changed: parity is still 348 implemented, 26 emulated, 1451 missing. `just test-mac`
(GUI self-test and real launchd) passed on macOS 27; notarization and Linux service units are not built.

### Phase 5 checkpoint: LLM features (M11, 2026-11-25)

LLM scrape formats (`json`, `summary`, `question`, `query`, `product`, `menu`), field-level change
tracking, `onlyCleanContent`, `checkPromptInjection`, model-based `redactPII`, crawl `prompt`,
`/v2/crawl/params-preview` and `/v2/extract` are merged; see `docs/features/llm.md` (C-040..049).
Extract's `enableWebSearch` uses the configured search providers. Without `[llm]` each returns 503.
Parity is now 410 implemented, 129 emulated, 1286 missing. The pinned-SDK tests and the real-model
smoke test (`just test-llm`, `qwen3.8:27b-mlx`) passed. Not built here: `/v1/extract` (M19) and the
agent (M13).

### Phase 6 checkpoint: documents and media (M7, M17, 2026-11-25)

`/v2/parse`, `/v2/parse/formats`, document and image URLs in scrape, crawl, batch scrape, search
and extract, and the `audio` and `video` formats are merged; see `docs/features/docs.md` (C-110,
C-111). Each document is parsed in a killable `ferrocrawl parse-worker` process; yt-dlp runs in a
container behind a per-extraction `fc-egress` gateway and ffmpeg with no network. Model formats and
model redaction work on documents and uploads. Parity is now 508 implemented, 143 emulated, 1174
missing. Passed: `just test-ocr` (ocrs and tesseract), the real-container media suite with the
browser suite (`just test-gated`), and the pinned-SDK tests including parse.
Not built here: v1 `parsePDF` (M19), feedback on parses (M18).

### Phase 8 checkpoint: indexes and tool registry (M15, M16, 2026-11-25)

The research, protein, developer and gov indexes, the local index fed by opted-in crawls, the
`developer` and `gov` search categories, provider calls on `/v2/scrape` (`alexandria`), tool discovery
on scrape and search, the library, skills and the composite MCP tools are merged; see
`docs/features/index.md` (C-011, C-120 to C-129). Their CLI commands and MCP tools answer. Papers'
PDFs are read in the parser process, and the composites read result pages through the shared LLM
runtime. Parity is now 509 implemented, 292 emulated, 1024 missing. Every bundled provider endpoint
except FRED (needs a key) was called once against the live service when its fixture was recorded.

### Phase 7 checkpoint: interact (M12, 2026-11-25)

Scrape-bound and standalone browser sessions, continuation of every scrape kind, ZDR sessions, code
in the sandbox container (Node, Python, bash), prompt mode on the shared LLM runtime, the CDP proxy,
the live views and persistent profiles are merged; see `docs/features/interact.md` (C-130 to C-139).
The CLI command and the MCP tools answer. Parity is now 561 implemented, 300 emulated, 964 missing.
The gated tests drive the real binary with real Chromium and the real sandbox, including the
submit-once test across a killed server, and both pinned SDKs. Prompt mode also answered correctly
once with `qwen3.8:27b-mlx`. Podman and Linux are untested. Session recordings are out of scope.
