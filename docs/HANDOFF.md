# Handoff (2026-11-22)

Work happens in the worktree `.claude/worktrees/phase-3` (branch `phase-3`), not on `main`.

## State of `phase-3`

Phase 3 (M0b, M5, M6) is implemented and not yet merged to `main`.

- **M0b:** Chromium runs only in a container on an `--internal` network behind the
  `fc-egress` gateway. Proven with real Chromium (ADR 0004). Driver choice in ADR 0005.
- **M5 leftovers:** signed `GET /v2/files/{id}` artifact delivery; scoped
  `skipTlsVerification` test (`crates/fc-net/tests/tls.rs`).
- **M6:** `fc-browser` (actions, screenshots, PDF, emulation, profiles, ad blocking, branding
  dump), wired into `fc-scrape`, the CLI and `serve`; `ferrocrawl doctor` (first version).
- **Bug fixed:** `FERROCRAWL_LOG` / `FERROCRAWL_*_TESTS` were parsed as config keys and made
  `serve` exit.

## Verification at the last run

- `just ci`: every step green (252 tests) except `parity-check`, which only fails because the
  regenerated `docs/PARITY.md` was uncommitted (68 implemented, 5 emulated, 1752 missing).
- `just test-compat`: 1 passed.
- Real-Chromium suites (`FERROCRAWL_BROWSER_TESTS=1 cargo nextest run -p fc-browser
  --run-ignored only`): 5 passed when run on their own.
- **Not confirmed:** `just test-gated` (all gated suites in parallel) failed twice because the
  gateway's published port was read too early. A retry loop was added in
  `crates/fc-browser/src/isolation.rs`; the three confirming runs were still in progress when
  this was written. Rerun `just test-gated` first.

## Next steps, in order

1. Rerun `just images`, `just ci`, `just test-gated`, `just test-compat`; fix anything red.
2. Write the Phase 3 section of `docs/STATUS.md` (it still says "Next: Phase 3") and add a
   `docs/CONFLICTS.md` entry: in `auto` mode a client-rendered page with no browser available
   returns the HTTP result plus a `BROWSER_EGRESS_UNAVAILABLE` warning, not an error.
3. Merge `phase-3` into `main`; close kata issue `4pcf`.
4. Review and merge the three side branches (each built by a background agent in its own
   worktree under `.claude/worktrees/`; their final reports were never read, so treat the
   branches as unreviewed): `wt-docparse` (M7 library), `wt-llm` (M11 library), `wt-crawl`
   (M9 crawl/map logic). Expect `Cargo.toml`/`Cargo.lock` conflicts (`url` was bumped to
   2.5.9 on `phase-3` for RUSTSEC-2026-0592).
5. Continue with Phase 4 (M8 cache/change tracking/ZDR, M9 durable jobs, webhooks, batch,
   routes) toward the R1 gate, then Phases 5–9 per `PROMPT.md` §6.

## Known gaps in what was built

- Chromium runs with `--no-sandbox`; the container is the boundary (ADR 0004).
- Only Docker Desktop on macOS was exercised; Podman and native Linux are untested.
- Operator proxy tiers are not applied to browser traffic.
- No browser-engine `skipTlsVerification` test (the HTTP engine has one).
- Stale containers from a killed process are not swept (label `ferrocrawl.instance`).
- The route-coverage test is still ignored (M21).

## Environment notes

- Starting Docker Desktop also brought up an unrelated `plane-app` compose stack.
- Local Ollama (127.0.0.1:11434) was down; the Mac Studio endpoint was up.
- `ferrocrawl.toml` in the main checkout is untracked (listed in `.git/info/exclude`).
