# ferrocrawl design

This is a condensed form of `PROMPT.md` §3, the source of truth for architecture.

## Layers

`fc-core` holds domain types, errors, config structs and the `Clock` seam. It does no I/O.
`fc-wire` translates Firecrawl wire DTOs into those domain types. The service crates depend
only on the layers below them, and the binary `ferrocrawl` composes everything (CLI, `serve`,
`mcp`, `doctor`, config loading).

## Dependency diagram

`cargo xtask deps` enforces this diagram (the source is `xtask/src/deps.rs`). Any edge not
listed fails CI. Every crate may also dev-depend on `fc-testkit` and (for tests only) `fc-wire`.

```text
fc-core          ← (nothing)
fc-wire          ← fc-core
fc-pii           ← fc-core
fc-policy        ← fc-core
fc-extract       ← fc-core
fc-adblock       ← fc-core
fc-store         ← fc-core
fc-testkit       ← fc-core
fc-docparse      ← fc-core, fc-extract
fc-net           ← fc-core, fc-policy
fc-egress        ← fc-core, fc-policy, fc-net
fc-media         ← fc-core, fc-net
fc-llm           ← fc-core, fc-net
fc-browser       ← fc-core, fc-policy, fc-adblock, fc-extract
fc-search        ← fc-core, fc-net, fc-extract
fc-crawl         ← fc-core, fc-policy, fc-net, fc-extract, fc-store
fc-index         ← fc-core, fc-net, fc-docparse
fc-tools         ← fc-core, fc-net
fc-jobs          ← fc-core, fc-net, fc-store
fc-scrape        ← fc-core, fc-policy, fc-net, fc-extract, fc-docparse, fc-pii, fc-browser,
                   fc-adblock, fc-media, fc-llm, fc-store
fc-interact      ← fc-core, fc-policy, fc-browser, fc-llm, fc-store
fc-agent         ← fc-core, fc-llm, fc-store, fc-jobs
fc-monitor       ← fc-core, fc-llm, fc-store, fc-jobs
fc-mcp           ← fc-core, fc-wire
fc-server        ← all service crates
ferrocrawl (bin) ← everything
```

**Orchestration across crates goes through traits defined in `fc-core`, never through crate
internals.** The orchestrators are `fc-scrape`, `fc-crawl`, `fc-agent` and `fc-monitor`.

- The traits are `Engine`, `SearchProvider`, `LlmClient`, `JobStore`, `Sandbox` and
  `Clock`, added as their milestones land.
- An orchestrator needing a peer capability depends on the trait. For example, `fc-agent`
  scrapes through a scrape-service trait, not by depending on `fc-scrape`.
- This keeps the graph acyclic.

## Contract tooling

- **Pins:** `spec/pins.toml` pins upstream files at an immutable firecrawl-docs commit.
  `cargo xtask fetch-spec` downloads them into `spec/raw/` and verifies their SHA-256
  (ADR 0002).
- **Validation:** `fc-testkit::assert_conforms` validates responses against the pinned
  OpenAPI schemas, through an OpenAPI 3.0 → JSON Schema shim that fails closed.
- **Parity:** `cargo xtask parity` derives `docs/PARITY.md`. A status counts only when its
  `parity.toml` entry names an existing test.
- **Captured clients:** `tests/compat/capture.sh` records the pinned SDKs' requests into
  `fixtures/wire/`, and those requests must parse.
