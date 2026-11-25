# Handoff (2026-11-24)

Work stopped because the session quota ran out. Everything below is for a new model or agents with
no prior context.

## The goal, in the user's words

- "all I want is to be able to turn on firecrawl-rs so that I (1) get web scraping inside my AI
  agent sessions but (2) I don't have to pay for firecrawl tokens/subscription. Anything that gets
  me stable feature-parity at no subscription cost is a gain."
- "continue -- do all phases to completion", "use parallel agents", "running natively would be fine
  for now" (no container deployment needed yet).
- "The application should have a Macintosh top-of-screen icon and dropdown menu like these apps do:
  EdgeHost, Docker Desktop, Alfred, Camera Hub, Postman. I'd like to be able to control starting and
  stopping the application / tool / service, setting configuration options, etc."

## State

- `main` and `phase-4` hold Phases 1 to 4: scrape, map, crawl, batch scrape, webhooks, the isolated
  browser, README, `docs/OPERATIONS.md` and `skills/ferrocrawl`. `just ci` passed (606 tests) at the
  code now on `main`. Afterwards `just images` and two consecutive `just test-gated` runs passed
  (6 of 6, real Chromium and both pinned SDKs; one run reported one test as leaky).
- Parity: 262 implemented, 13 emulated, 1550 missing of 1825 (`docs/PARITY.md`).
- v0.1.0 is **not tagged**. Still open: the security checklist review (PROMPT.md section 9) and a
  real-browser submit-once test (assigned to wt-interact).
- `just deploy` still fails by design (no `compose.yaml`). Use `just serve`.

## Unmerged branches

Each is a worktree in `.claude/worktrees/` branched from `2e1e3c0`. They were stopped early, none
was reviewed and only wt-search was reported finished, and the last commit on each may be WIP that does not compile or pass
tests. **Read `docs/handoff/<slice>.md` in that worktree first.** If it is missing, the agent did
not get to write it: inspect `git log phase-4..` and `git status` there.

| Branch | Slice | CONFLICTS IDs |
|---|---|---|
| wt-mcp | M20: native MCP server, CLI parity, per-user data directory, splits `serve()` into engine.rs | C-090..099 |
| wt-menubar | `ferrocrawl service`, native `just deploy`, macOS menu bar app | C-100..104 |
| wt-search | M10: search, map supplementation, local SearXNG on port 8888 | C-030..039 |
| wt-llmwire | M11 wiring: LLM formats, extract, crawl prompt, params-preview | C-040..049 |
| wt-docs | M7 wiring, `/v2/parse`, M17 audio and video | C-050..059 |
| wt-interact | M12: sessions, sandbox, live view, submit-once browser test | C-060..069 |
| wt-index | M15 indexes, M16 tool registry | C-070..079 |
| wt-monitor | M14 monitors, M18 team and threat protection | C-080..089 |

Older worktrees (phase-2, phase-3, wt-crawl, wt-docparse, wt-llm) are already merged or superseded.

### wt-search: reported finished (code head 5bb924b, docs head 0653975), not reviewed or merged

Checked by the lead: clean tree, 6 commits, merges into phase-4 without conflicts. **Reported by
its agent and not re-run:** 674 tests pass, clippy, deps, deny and doc tests clean, `just test-compat`
2 of 2 with both SDKs, 22 injected defects all caught, parity 348 implemented and 26 emulated, and a
live check through a local SearXNG. The real-Chromium and LLM gates were not run on it. Details are in
`docs/features/search.md` and `docs/handoff/search.md` on that branch. Reported gaps:

- `developer` and `gov` give 503 until an index is connected (wt-index); `domainTools`,
  `toolDetail`, Alexandria sources and `threatProtection` give 501.
- The DuckDuckGo fallback uses hand-written fixtures and was never checked live, and does not consult
  robots.txt (C-031, needs the user's decision).
- `location` and some `tbs` forms are emulated with warnings (C-036); PDF and image `parsers` through
  search are untested.
- Its report also raised a privacy default, but that part was cut off. Ask for or look for the default
  that can send queries to an outside search engine before merging.

Review and merge this one first: it is the only complete slice.

## Recommended order

1. **wt-mcp, then wt-menubar.** They deliver the user's goal most directly.
2. wt-search and wt-llmwire, then wt-docs, wt-index, wt-interact, wt-monitor.
3. Then M13 agent (needs search and LLM), M19 v1, M21 packaging and compat proof, M22 hardening.

For each branch: finish it using `docs/handoff/BRIEF.md` (rules, quality bar, conflict avoidance),
merge `phase-4` in, run `just ci` and `just test-gated`, review, merge, regenerate
`docs/PARITY.md` (branches must not commit it), and update README ("What works today", the
migration table, the MCP tool list), STATUS and API_COMPAT.

## Merge hazards

- wt-mcp moves server construction into `Engine::build` and loops into `Engine::spawn_background`.
  Anything a slice wires into `serve()` must move there, or MCP and the CLI won't have it.
- `mcp` may run beside a server on one database: container sweeping must never touch another live
  process, and two monitor schedulers must never run a check twice.
- wt-mcp and wt-menubar must agree on one macOS data directory.
- wt-search defines a `SpecializedSearch` trait that wt-index should implement.
- wt-search creates a `feedback` table and wt-monitor creates one too (CONFIRMED:
  `fc-store/src/search.rs:23` and `fc-store/src/team.rs:31`). `CREATE TABLE IF NOT EXISTS` hides the
  clash, so whichever runs second silently uses the wrong schema. Rename one before merging both.
- wt-search leaves two wiring lines and one purge call in `serve()`; move them into wt-mcp's engine.
- wt-search + wt-llmwire (reported by the search agent, branches never run together): connect extract's
  web search with a `WebSearch` adapter over
  `state.search.engine().search(&EngineQuery::web(query, limit), &cancel)` that collects hit URLs, set
  with `state.jobs.set_web_search(..)`. wt-llmwire also changes `ServiceClient` redirects, so
  `searxng_redirects_to_another_site_are_refused` (fc-search/tests/providers.rs) will need its
  expected message updated. The redirect must still be refused.
- fc-scrape/src/lib.rs is edited by both wt-llmwire and wt-docs; Cargo.lock and parity.toml by all.

## Environment notes

- `export PATH=/opt/homebrew/bin:$PATH` (the default Node may be the wrong architecture). The shell
  is zsh: quote globs, and `$var` is not word-split.
- Docker Desktop is running; the `plane-app-*` containers are the user's. Never touch them.
- Local Ollama (127.0.0.1:11434) is down. A LAN one is at http://10.0.0.222:11434/v1
  (`qwen3.8:27b-mlx`); artificial text only, and never a `:cloud` model.
- Port 8080 is taken on this Mac. `ferrocrawl.toml` in the main checkout is the user's and untracked.
- The Python SDK ignores `FIRECRAWL_API_URL`; it needs `api_url=`.
- New tests should be checked by injecting a defect: one cancellation test passed with
  cancellation disabled until it was rewritten.
