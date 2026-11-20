# ADR 0002: Pin the Firecrawl contract at an immutable docs revision

- **Status:** accepted (2026-11-20)
- **Context:** PROMPT.md §1.3, §2.0

## Problem

The Firecrawl API contract (the OpenAPI specs plus the docs pages that define behavior) is
published in `firecrawl/firecrawl-docs`. That repository **has no license**, so its files can't
be redistributed. There are also two pinning hazards:

- the `docs.firecrawl.dev` URLs are mutable;
- a checksum on its own only detects drift. It can't recover the pinned bytes.

## Decision

Use the **revision-addressed upstream** branch of PROMPT.md §2.0.

- **The pin file.** `spec/pins.toml` (committed) records:
  - the repository and the full commit SHA;
  - the retrieval date;
  - the repository path and SHA-256 of each of the 21 pinned files: the v2, v1 and webhooks
    specs, the errors reference, the webhook pages and the cited feature pages.
- **Fetching.** `cargo xtask fetch-spec` (or `just spec`):
  - downloads each file from
    `https://raw.githubusercontent.com/<repository>/<sha>/<path>`, which is immutable for a
    given SHA;
  - writes it into the git-ignored `spec/raw/`;
  - fails if any hash differs or the source is unreachable. That's a clear error, never a
    silent skip.
- **Repinning.** `cargo xtask fetch-spec --update` is the only way to repin:
  - it uses the GitHub API to *discover* the newest commit;
  - it writes `spec/DRIFT.md` with the added and removed operations;
  - it rewrites `spec/pins.toml` and `spec/SOURCES.md`.

  The result is reviewed and committed on its own.
- **No raw bytes are committed.** Tests (`fc-testkit::Contract`), `xtask parity` and CI read
  only `spec/raw/`, after verification.

## Alternatives considered

- **Vendoring the specs.** This was rejected: the repository has no license that permits
  redistribution.
- **Committing a stripped "derived contract"** (the specs with prose and examples removed).
  An early prototype did this. It was dropped because PROMPT.md §2.0 reserves that branch for
  when no revision-addressed source exists, and one does. Upstream examples are also needed
  for the M1 example tests.
- **Fetching from `docs.firecrawl.dev`.** This was rejected: those URLs are mutable, so the
  pinned bytes could change under the same URL.
