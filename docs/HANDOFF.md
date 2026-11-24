# Handoff (2026-11-24)

**Current:** M9 is implemented on `phase-4`; see the last checkpoint in `docs/STATUS.md` for
what R1 still needs. Next after R1: M10 search and M11 wiring (Phase 5; `fc-llm` is already
merged), then M7 wiring and M17 (Phase 6; `fc-docparse` is already merged). The notes below are
from 2026-11-22.

Phase 3 is verified and merged to `main`. Current implementation work is on `phase-4`
in `.claude/worktrees/phase-4`; see `docs/STATUS.md` for the latest checkpoint.

## State of `phase-3`

Phase 3 (M0b, M5, M6) is implemented, verified and merged to `main`.

- **M0b:** Chromium runs only in a container on an `--internal` network behind the
  `fc-egress` gateway. Proven with real Chromium (ADR 0004). Driver choice in ADR 0005.
- **M5 leftovers:** signed `GET /v2/files/{id}` artifact delivery; scoped
  `skipTlsVerification` test (`crates/fc-net/tests/tls.rs`).
- **M6:** `fc-browser` (actions, screenshots, PDF, emulation, profiles, ad blocking, branding
  dump), wired into `fc-scrape`, the CLI and `serve`; `ferrocrawl doctor` (first version).
- **Bug fixed:** `FERROCRAWL_LOG` / `FERROCRAWL_*_TESTS` were parsed as config keys and made
  `serve` exit.

## Verification and continuation (2026-11-22)

Phase 3 was reverified after the gateway startup fix: `just images` and `just ci` passed
(253 default tests, 40 contract tests); pinned SDK compatibility passed; three consecutive
parallel `just test-gated` runs passed all 6 tests. Use the native Node on this ARM Mac:
`PATH=/opt/homebrew/bin:$PATH`. The default PATH resolves an x86_64 Node which cannot run.
The earlier emulation flake was not reproduced; its cause is still unknown.

The phase completion record is now in `docs/STATUS.md`, including C-018 (auto fallback).
Continue with that file's Phase 4 plan: M8 (the source cache and change tracking) is complete on
`phase-4`; M9 (durable crawl/batch jobs) has its first slice landed — the leased, transactional,
restart-safe job lifecycle in `fc-store` — with its HTTP routes, pagination, encrypted ZDR results
and webhook outbox remaining. The `wt-crawl` library was reviewed and merged into `phase-4`, with
map security/cache fixes. `wt-llm` was also reviewed and integrated as a library (141 deterministic
tests plus a real local-model smoke test passed); its API wiring remains pending. `wt-docparse`
(the `fc-docparse` M7 library) was reviewed and its work committed on its own branch; see its M7
checkpoint in that branch's `docs/STATUS.md`.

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
