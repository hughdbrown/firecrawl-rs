# ferrocrawl task runner. `just` lists recipes; `just ci` runs what CI runs.
#
# Opt into the fast linker (clang/lld; see .cargo/fast-linker.toml) with `just fast=1 <recipe>`.

set shell := ["bash", "-euo", "pipefail", "-c"]

fast := ""
cargo_config := if fast != "" { "--config .cargo/fast-linker.toml" } else { "" }
compose_file := "compose.yaml"

# List recipes.
default:
    @just --list --unsorted

# ---------------------------------------------------------------------------------------------
# Contract
# ---------------------------------------------------------------------------------------------

# Download and verify the pinned upstream contract (spec/pins.toml) into spec/raw/.
spec:
    cargo xtask fetch-spec

# Discover a newer upstream revision, re-pin it, and write spec/DRIFT.md (review before commit).
spec-update:
    cargo xtask fetch-spec --update

# Regenerate docs/PARITY.md from the pinned contract and parity.toml.
parity: spec
    cargo xtask parity

# Fail if the committed docs/PARITY.md is stale (the CI parity job).
parity-check: spec
    cargo xtask parity
    git diff --exit-code -- docs/PARITY.md

# Fail if any parity item is still missing (the v1.0 gate, M21).
parity-complete: spec
    cargo xtask parity --check

# ---------------------------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------------------------

# Fast type-check of every crate and target.
check:
    cargo {{cargo_config}} check --workspace --all-targets --locked

# Debug build of the workspace.
build:
    cargo {{cargo_config}} build --workspace --locked

# Optimized build of the ferrocrawl binary.
release:
    cargo {{cargo_config}} build --release --locked -p ferrocrawl

# Report optional build accelerators (clang, lld, sccache, nextest, cargo-deny).
doctor-build:
    cargo xtask doctor-build

# ---------------------------------------------------------------------------------------------
# Quality
# ---------------------------------------------------------------------------------------------

# Format all code.
fmt:
    cargo fmt --all

# Check formatting without changing files.
fmt-check:
    cargo fmt --all --check

# Clippy with warnings denied, across feature combinations.
clippy:
    cargo {{cargo_config}} clippy --workspace --all-targets --all-features --locked -- -D warnings
    cargo {{cargo_config}} clippy --workspace --all-targets --no-default-features --locked -- -D warnings

# License, advisory, ban and source checks.
deny:
    cargo deny check

# Enforce the internal crate dependency diagram (docs/DESIGN.md).
deps:
    cargo xtask deps

# ---------------------------------------------------------------------------------------------
# Test
# ---------------------------------------------------------------------------------------------

# Run the whole default test suite (needs the pinned contract).
test: spec
    cargo {{cargo_config}} nextest run --workspace --locked --no-tests=fail

# Run tests for one crate, e.g. `just test-crate fc-wire`.
test-crate crate: spec
    cargo {{cargo_config}} nextest run -p {{crate}} --locked --no-tests=fail

# The contract-example job: example deserialization + schema validation, including the
# rejecting (negative) tests. Fails if it selects zero tests.
test-contract: spec
    cargo {{cargo_config}} nextest run --workspace --locked --no-tests=fail \
        -E 'binary(contract) | test(/contract|conform|reject/)'

# Doc tests (nextest does not run them).
test-doc:
    cargo {{cargo_config}} test --workspace --doc --locked

# Real-browser and pinned-SDK suites (Rust tests marked #[ignore]). Optional model tests
# run explicitly with test-llm; each gate fails if it selects zero tests.
test-gated: spec
    FERROCRAWL_BROWSER_TESTS=1 cargo {{cargo_config}} nextest run --workspace --locked \
        --run-ignored only --no-tests=fail -E 'not test(routes_cover_every_pinned_operation) & not binary(ollama_smoke)'

# Real local-model smoke test. Set FERROCRAWL_LLM_MODEL and optionally FERROCRAWL_LLM_BASE_URL.
test-llm:
    FERROCRAWL_LLM_TESTS=1 cargo {{cargo_config}} nextest run -p fc-llm --locked \
        --run-ignored only --no-tests=fail -E 'test(real_endpoint_smoke)'

# Pinned official SDKs against a running ferrocrawl (needs uv and node; installs the locked SDKs).
test-compat: spec
    cd tests/compat/python && uv sync --locked -q
    cd tests/compat/node && npm ci --ignore-scripts --no-audit --no-fund
    cargo {{cargo_config}} nextest run -p ferrocrawl --locked --run-ignored only --no-tests=fail \
        -E 'test(pinned_sdks)'

# The M21 gate: every pinned operation must be served (expected to fail until then).
test-route-coverage: spec
    cargo {{cargo_config}} nextest run -p fc-server --locked --run-ignored only --no-tests=fail \
        -E 'test(routes_cover_every_pinned_operation)'

# Everything CI runs, in CI order.
ci: fmt-check check clippy deps deny test test-contract test-doc parity-check

# ---------------------------------------------------------------------------------------------
# Run and deploy
# ---------------------------------------------------------------------------------------------

# Run the server locally with an optional config file.
serve config="ferrocrawl.toml":
    cargo {{cargo_config}} run --locked -p ferrocrawl -- serve --config {{config}}

# Run any ferrocrawl CLI command, e.g. `just run scrape https://example.com`.
run *args:
    cargo {{cargo_config}} run --locked -p ferrocrawl -- {{args}}

# Build the isolation images the browser engine needs (fc-egress gateway + headless Chromium).
images:
    docker build -f deploy/egress.Dockerfile -t ferrocrawl-egress:latest .
    docker build -t ferrocrawl-browser:latest deploy/browser

# Build the compose stack's images.
docker-build: _require-compose
    docker compose -f {{compose_file}} build

# Start the full stack (ferrocrawl, fc-egress, SearXNG, sandbox runner) in the background.
up: _require-compose
    docker compose -f {{compose_file}} up -d

# Start the stack including the optional Ollama profile.
up-llm: _require-compose
    docker compose -f {{compose_file}} --profile ollama up -d

# Stop the stack.
down: _require-compose
    docker compose -f {{compose_file}} down

# Follow stack logs.
logs: _require-compose
    docker compose -f {{compose_file}} logs -f

# Deploy: build images and (re)start the stack.
deploy: docker-build up

# Remove build artifacts and downloaded contract bytes.
clean:
    cargo clean
    rm -rf spec/raw

_require-compose:
    @test -f {{compose_file}} || { echo "{{compose_file}} does not exist yet (packaging lands in M21)" >&2; exit 1; }
