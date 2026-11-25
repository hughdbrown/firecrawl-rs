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

- `main` holds everything but the unmerged branches below and M13, M19, M21 and M22: scrape, map, crawl, batch
  scrape, webhooks, the isolated browser, search (M10), LLM features (M11), MCP and CLI (M20), the menu
  bar app, documents and media (M7, M17), indexes and the tool registry (M15, M16), interact (M12), README, `docs/OPERATIONS.md` and `skills/ferrocrawl`. Every commit since `5c6a88e`
  builds with `--locked` and passes the default tests. Before search was merged, `just images` and
  two consecutive `just test-gated` runs passed (6 of 6, real Chromium and both pinned SDKs; one run
  reported one test as leaky).
- Parity: 561 implemented, 300 emulated, 964 missing of 1825 (`docs/PARITY.md`).
- v0.1.0 is **not tagged**. Still open: the security checklist review (PROMPT.md section 9).
- `just deploy` builds, installs and starts the per-user background service and, on macOS, the
  menu bar app (`docs/features/menubar.md`). The Compose recipes are `compose-*` and still fail by
  design (no `compose.yaml`).

## Unmerged branches

Each branches from the old `2e1e3c0`. They were stopped early, none was reviewed, and the last commit
on each may be WIP that does not compile or pass tests. The worktree directories are gone: run
`git worktree prune`, then add a worktree per branch. **Read `docs/handoff/<slice>.md` there first.**
If it is missing, inspect `git log 2e1e3c0..<branch>`.

`main` was rewritten from `5c6a88e`, so move each branch onto it before anything else. `97b78ed` is
the rewritten `2e1e3c0`:

```text
git rebase --onto 97b78ed 2e1e3c0 <branch>
```

Tried on 2026-11-24: clean for all the branches below. Merging onto the tip may conflict further. A rebased branch must
pass `active` to `Store::claim_job_limited` and `fail_exhausted_jobs`, and must add its schema to the
one list in `Store::init`.

| Branch | Slice | CONFLICTS IDs |
|---|---|---|
| wt-monitor | M14 monitors, M18 team and threat protection | C-080..089 |

Older worktrees (phase-2, phase-3, phase-4, wt-crawl, wt-docparse, wt-llm) are already merged or superseded.

### wt-search: merged

`main` has a rebuilt copy of its commits, with fixes, so git still lists the original `wt-search` as
unmerged. Don't merge it again. Details are in `docs/features/search.md` and
`docs/handoff/search.md`. Not run on it: the real-Chromium and LLM gates. Gaps:

- `threatProtection` gives 501 (wt-monitor).
- The DuckDuckGo fallback is off by default (C-038), obeys robots.txt (C-031), uses hand-written
  fixtures and was never checked live.
- `location` and some `tbs` forms are emulated with warnings (C-036).

### wt-monitor: not merged

An earlier merge commit claimed otherwise. Its `feedback` table no longer clashes, but
`Store::put_feedback` does (see the hazards).

## Recommended order

1. wt-menubar, wt-mcp, wt-llmwire (M11), wt-docs (M7, M17; C-110, C-111), wt-index (M15, M16;
   C-120 to C-129) and wt-interact (M12; C-130 to C-139) are merged.
2. wt-monitor.
3. Then M13 agent (needs search and LLM), M19 v1, M21 packaging and compat proof, M22 hardening.

For each branch: finish it using `docs/handoff/BRIEF.md` (rules, quality bar, conflict avoidance),
rebase it as above, run `just ci` and `just test-gated`, review, merge, regenerate
`docs/PARITY.md` (branches must not commit it), and update README ("What works today", the
migration table, the MCP tool list), STATUS and API_COMPAT.

## Merge hazards

- Services are built in `Engine::build` and loops start in `Engine::spawn_jobs` and `spawn_sweeper`
  (crates/ferrocrawl/src/engine.rs). Anything a slice wires into `serve()` must move there, or MCP and
  the CLI won't have it.
- `mcp` may run beside a server on one database: two monitor schedulers must never run a check twice.
  Containers and networks are labelled with `fc_browser::instance::label_args`, and only those whose
  process has let go of its lock are swept; label any new kind the same way.
- The engine's scraper uses `InteractService::backend()` and `retention()`. Opening a page any other way
  ignores warm pages and the profiles sessions save to. A scrape whose ID the caller gets sets
  `ScrapeContext::retain`.
- Browser targets of type `browser_ui` (Chromium's own interface) share a page's context and must stay
  out of the CDP filter.
- The background service, the CLI and `ferrocrawl mcp` share the data directory of
  `fc_core::dirs::user_data_dir`. New per-user files belong there.
- Tests that load a launchd job or open a window are gated behind `just test-mac`; they use a
  temporary home and their own launchd label. A login item carries `HOME`, or the job would use the
  real home.
- Indexes and tools are `state.indexes` and `state.tools`, built in `AppState::new` from the scraper's
  fetcher, robots cache and document pool. Anything that builds a `SearchRequest` sets `tools`
  (`None` for none).
- `fc_testkit::test_config` turns every index and provider URL off, so a test never reaches a public
  API by accident.
- A new secret option belongs in the menu bar's `fields.rs`: that is what makes its file private.
- Search uses the table `search_feedback` and wt-monitor uses `feedback`, so the tables don't clash.
  Both define `Store::put_feedback`: rename one.
- A slice that needs a model takes the shared runtime, `state.scraper.llm()` (an
  `fc_llm::LlmRuntime`: one client, one concurrency limit, one usage meter, the ZDR approvals), and
  tests with `LlmRuntime::with_client(.., ScriptedLlm)`. Never build a second client.
- `ServiceClient` follows redirects only within the service's own origin; a redirect elsewhere comes
  back as the 3xx response.
- `AppState::with_search` also gives extract its web search (`state.jobs.set_web_search(..)`, first
  call wins).
- Documents and media: `Scraper::with_documents` / `with_media` are set in
  `ferrocrawl/src/media_docs.rs`; a `Scraper` built without them parses in-process and refuses media.
  `Scraper::parse_upload` parses bytes or a file with scrape options. `ArtifactSink::store_file` stores a large file without loading it.
  `FERROCRAWL_TEST_*` variables are never configuration keys.
- fc-scrape/src/lib.rs is also edited by wt-monitor; Cargo.lock and parity.toml by all.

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
