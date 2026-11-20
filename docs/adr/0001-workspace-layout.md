# ADR 0001: Cargo workspace of focused crates

- **Status:** accepted (2026-11-20)
- **Context:** PROMPT.md §3, §8

## Decision

ferrocrawl is one Cargo workspace:

- 25 library crates under `crates/`;
- the `ferrocrawl` binary;
- an `xtask` tooling crate.

The rules:

- Heavy dependencies (Chromium/CDP, sqlx, pdfium, tantivy, utoipa) are isolated in the crates
  that need them.
- The most frequently edited crates (`fc-core`, `fc-extract`, `fc-wire`) stay free of heavy
  dependencies, so the inner edit/test loop stays fast.
- The allowed internal edges are enforced by `cargo xtask deps`.

Supporting decisions:

- **Versions:** they're selected once in M0 and recorded in `[workspace.dependencies]`.
  `Cargo.lock` is committed, and CI builds with `--locked`.
- **Toolchain:** pinned to an exact stable release (`1.100.0`).
- **Lints:** they enforce the "no `unwrap` / `expect` / `panic`" rule. Narrowly scoped
  `#[expect(..., reason = "...")]` attributes are the only exceptions; the test-support crate
  `fc-testkit` has one.
- **Linker:** the fast-linker configuration is opt-in (`.cargo/fast-linker.toml`), so a
  fresh checkout builds with the platform linker.

## Alternatives considered

- **A single crate with modules.** It's simpler, but every edit recompiles everything,
  including Chromium and sqlx bindings, and nothing stops cross-layer coupling.
- **Fewer, larger crates** (for example `core`, `engine`, `server`). This gives faster cold
  builds but weaker boundaries. The chosen split mirrors the milestone plan, so each milestone
  touches a small set of crates.
