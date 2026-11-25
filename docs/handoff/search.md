# Handoff: search slice (M10), branch `wt-search`

**Goal.** PROMPT.md §2.5, §2.4 (map supplementation), §6 M10. User-facing description, config keys
and tests: `docs/features/search.md`. Conflicts C-030 to C-037.

## State
Complete as scoped. Nothing is half-written. No known failing or uncompiled code. Merged to `main`
from a rebuilt copy of the branch; the original commits `34e426e` to `0653975` are on `wt-search`.

## Where things are
- `crates/fc-core/src/search.rs`: traits `SearchProvider`, `SpecializedSearch`; hit and query types.
- `crates/fc-search/src/`: `searxng.rs`, `duckduckgo.rs`, `engine.rs` (selection, filters, ranking),
  `tbs.rs`, `query.rs`, `locale.rs`. Tests in `tests/providers.rs`.
- `crates/fc-server/src/search.rs`: routes, `SearchService::run`, feedback, `SearchMapSupplement`,
  `AppState::with_search` / `with_specialized_search`. Tests in `tests/search.rs`.
- `crates/fc-store/src/search.rs`: tables `search_jobs`, `search_feedback`.
- `crates/fc-wire/src/{jobs,feedback}.rs`: parsing. `CATEGORY_REMOVED` is in `fc-core/src/error.rs`.
- `crates/ferrocrawl/src/{main,doctor}.rs`, `crates/ferrocrawl/tests/search.rs`,
  `tests/compat/{python,node}/compat_search.*`, `deploy/searxng/settings.yml`, `justfile`.

## Integration work, in order (not started)
1. **Feedback clash:** the table here is `search_feedback`, so it no longer collides with wt-monitor's
   `feedback`. Both still define `Store::put_feedback`; rename one when merging wt-monitor.
2. **main.rs:** the lead wants wiring out of `serve()`. This branch leaves two lines there
   (`search_engine(..)` + `state.with_search(engine)`) and one purge call in the hourly sweep; move
   them to `Engine::build` / `spawn_background`. `map` also builds a supplement. Keep
   `AppState::new` provider-free: that is what keeps tests off the network.
3. **developer/gov:** write an adapter from wt-index's `DeveloperIndex` / `GovIndex`
   (`fc-core/src/index.rs`) to `SpecializedSearch`; pass it to `with_specialized_search`. Then flip
   the four category items in `parity.toml`.
4. **Tools:** wt-index's `ToolDiscovery::discover` (`fc-core/src/tools.rs`) returns wire objects.
   Remove the rejects in `fc_wire::parse_search_request`, carry the fields in `SearchRequest`, add
   `data.tools` at the end of `SearchService::run`. Under `enterprise` retention, or when disabled,
   the pinned MCP expects a 403 with "Provider discovery requires access and does not support zero
   data retention." The Python SDK's `skills` source is still a 400.
5. **threatProtection:** wt-monitor offers `AppState.threat.resolve(principal, override)` returning a
   guard with `check(&Url)`. The search field is still a 501; apply it to result URLs.
6. **Monitors:** implement wt-monitor's `MonitorSearch` over `state.search.engine()`.

## Decisions
- No provider is configured by `AppState::new`; `fc_testkit::test_config` sets both to `none`.
- `research` is a web filter, as the spec says (C-030). Highlights never fetch (C-037).
- ZDR/anon need operator attestation and never use the fallback (C-032).
- DuckDuckGo obeys robots.txt (C-031) and is off by default (C-038). Its fixtures are hand-written
  and it was never checked live.
- Map supplementation is off by default (C-038): it sends the mapped hostname to the search provider
  (`search.map_supplement = true` turns it on).

## Verified on the original branch at `5bb924b`
fmt; clippy `--all-features` and `--no-default-features` with `-D warnings`; `cargo nextest run
--workspace --locked`: 674 passed, 9 skipped (gated); doc tests; `cargo xtask deps`; `cargo deny
check`; `just test-compat`: 2 passed. 22 deliberate defects injected, all caught, all restored.
Live SearXNG check done. Not run: real-Chromium, LLM and route-coverage gated suites. Parity went
from 262/13/1550 to 348/26/1451 (implemented/emulated/missing); `docs/PARITY.md` not committed.

## Environment
No new third-party packages. Image pulled and left in Docker:
`searxng/searxng@sha256:a7fc607aa6723f5a8982105bcc5ffba4d1b9fc7c6922a31a88d6e4cba49ef12a`.
Containers and processes started by this slice were removed.
