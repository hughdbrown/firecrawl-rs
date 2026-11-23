# Status

## Release phases

| Phase | Milestones | State |
|---|---|---|
| 1. Foundation | M0, M0a, M1 | **complete** (2026-11-20) |
| 2. Safe fetch + extraction + CLI scrape | M2, M3, M4 | **complete** (2026-11-20) |
| 3. REST server + browser | M0b, M5, M6 | next |
| 4. Cache, crawl, map, batch, jobs → **R1 `v0.1.0`** | M8, M9 | not started |
| 5. Search + LLM features | M10, M11 | not started |
| 6. Documents, parse, media | M7, M17 | M7 library done (2026-11-22); API/CLI wiring next |
| 7. Interact, agent, monitors | M12–M14 | not started |
| 8. Indexes, tools, team, v1, MCP, CLI | M15, M16, M18–M20 | not started |
| 9. Packaging, compat proof, hardening → v1.0 | M21, M22 | not started |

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

## Next: Phase 3 (M0b, M5, M6)

1. **M0b:** prove sandboxed Chromium behind `fc-egress` blocks private destinations.
2. **M5:** the axum REST server (`/v2/scrape`, auth and ownership, health, metrics, files),
   route-coverage test, first SDK compat tests.
3. **M6:** the browser engine (actions, screenshots, emulation, profiles).

## M7 library checkpoint (2026-11-22, branch `wt-docparse`)

The uncommitted M7 work in the `wt-docparse` worktree was reviewed, brought to green, and
committed as `81215da` (the `fc-docparse` library), `545bf97` (`xtask gen-doc-fixtures` and
the generated 28-file corpus under `fixtures/docs/`), `e4eb7f9` (a corpus test over those
fixtures), and `8a2f118` (a regression test pinning the archive expansion budget). This is
**library work only**: `DocParser::parse_bytes`/`parse_path`, format detection and the OCR
seam exist, but no `/v2/parse` route, wire DTO, CLI command or scrape-orchestrator wiring is
claimed.

**Reviewed (security, untrusted input):** ZIP entries inflate through counting readers that
never trust declared sizes (budget shared across one parse); archive paths resolve inside
the container, so `..` cannot climb out and nothing is extracted to disk; XML DTDs are
skipped and only the predefined entities resolve (no entity expansion); image dimensions are
checked against the pixel budget before decoding; spreadsheets are bounded by used-area and
cell budgets with a `preflight` inflation check before calamine sees a workbook; the optional
tesseract engine runs without a shell; and `parse_as` catches a parser panic and reports it
as a malformed-file error for that one document. No `unsafe`, `unwrap`, `expect` or `panic`
outside test code.

**Fixed during review:**

- rustfmt drift across the new files (`cargo fmt --all`).
- Clippy `-D warnings` failures: `manual_is_multiple_of` (ppt.rs, rtf.rs, xtask),
  `chunks_exact` → `as_chunks` (format.rs, ole.rs, pdf/mod.rs, xtask), a `type_complexity`
  and `unused_mut` in `parse_tsv`, and a `field_reassign_with_default` in the new test.
- The `dump` integration test failed the whole suite whenever `DUMP_DIR` was unset; it is a
  dev-only dumper and is now a no-op without the variable.
- The generated corpus had no asserting consumer; `tests/corpus.rs` now parses every fixture
  and asserts format, title, warnings and content needles (the missing-spine EPUB warning,
  the empty-sheet marker, the literal NOTE cell, table rows), with the OCR-dependent
  fixtures asserted to fail `OcrUnavailable` without an engine.
- The archive expansion budget was sound but unpinned; a test now proves an over-budget
  entry fails `LimitExceeded` on both the per-entry read path and `preflight`. (This
  crate's `zip` build has no compressor, so the test's entries are stored; the check guards
  inflated size, which is what a compressed bomb hits.)

**Verification on this tree (`8a2f118`):** `cargo fmt --all --check`, `cargo check
--workspace --all-targets --locked`, clippy `-D warnings` (all-features and
no-default-features), `cargo deny check` (advisories/bans/licenses/sources ok, with
RUSTSEC-2024-0436 ignored-with-reason for `rav1d`'s `paste` proc-macro), `cargo xtask deps`,
`cargo nextest run --workspace --locked --no-tests=fail` (**271 passed, 2 skipped**; 45 of
them in fc-docparse: 44 unit + the corpus test), the contract-example selection (40 passed),
`cargo test --workspace --doc --locked`, and `cargo xtask gen-doc-fixtures` regenerating the
committed fixtures byte-identically — all green.

**Remaining (recorded for the M7 review):**

1. **No end-to-end OCR evidence.** The ocrs engine needs operator-supplied model files, so
   the tests exercise the seam (errors, TSV parsing, line grouping) but never recognize a
   real glyph; the image and scanned-PDF fixtures only assert the no-engine failure. An
   OCR-path test with bundled or generated models is still to be written, as is a gated
   tesseract suite.
2. **No adversarial corpus** like fc-extract's `adversarial.rs` (deep nesting, oversized
   declarations, truncated containers) beyond the unit tests for the individual bounds.
3. **A pathological PDF content stream cannot be interrupted mid-page** (documented in the
   crate); a killable parse belongs behind a process boundary, which is the caller's choice.
4. **`avif` builds need `nasm` on x86/x86_64** (rav1d); the feature is on by default.
5. **The per-commit claim is batch evidence:** the four commits were verified as a tree, not
   each built individually; the reviewed snapshot predates them and was only compiled at the
   worktree tip.
