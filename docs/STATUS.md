# Status

## Release phases

| Phase | Milestones | State |
|---|---|---|
| 1. Foundation | M0, M0a, M1 | **complete** (2026-11-20) |
| 2. Safe fetch + extraction + CLI scrape | M2, M3, M4 | next |
| 3. REST server + browser | M0b, M5, M6 | not started |
| 4. Cache, crawl, map, batch, jobs → **R1 `v0.1.0`** | M8, M9 | not started |
| 5. Search + LLM features | M10, M11 | not started |
| 6. Documents, parse, media | M7, M17 | not started |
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
  that rewrap and fixes it, and with it applied the history runs `just ci` clean. (Both
  `clippy -D warnings` variants pass at `b2ec81e`; this corrects an earlier draft of this
  record, which misattributed the failure to clippy.)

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

## Next: Phase 2 (M2, M3, M4)

1. **M2 (`fc-policy`, `fc-net`, `fc-adblock`):**
   - a connection-bound resolver and connector;
   - SSRF tables, the URL, port and header rules, and a scoped TLS-bypass client;
   - the three outbound clients, robots handling and per-host limits.
2. **M3 (`fc-extract`, `fc-pii`):**
   - the fixed pipeline order, a fixture corpus with semantic assertions and golden tests;
   - `proptest`, highlights, branding-from-styles and PII detectors.
3. **M4 (`fc-scrape` + CLI `scrape`):**
   - the HTTP engine;
   - a `fc-testkit` fixture server and test config that allowlist loopback and the fixture's
     port.
