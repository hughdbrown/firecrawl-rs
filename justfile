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
    FERROCRAWL_BROWSER_TESTS=1 FERROCRAWL_MEDIA_TESTS=1 cargo {{cargo_config}} nextest run --workspace --locked \
        --run-ignored only --no-tests=fail -E 'not test(routes_cover_every_pinned_operation) & not test(real_endpoint) & not binary(ocr_models) & not package(ferrocrawl-menubar) & not test(launchd_runs_the_enabled_service)'

# The menu bar app's GUI self-test and the real-launchd test. Needs a macOS login session;
# the launchd test takes about a minute. Both use a temporary home and a launchd label of their own.
[macos]
test-mac:
    FERROCRAWL_GUI_TESTS=1 FERROCRAWL_LAUNCHD_TESTS=1 cargo {{cargo_config}} nextest run \
        -p ferrocrawl-menubar -p ferrocrawl --locked --run-ignored only --no-tests=fail \
        -E 'package(ferrocrawl-menubar) | test(launchd_runs_the_enabled_service)'

# Real local-model smoke test. Set FERROCRAWL_LLM_MODEL and optionally FERROCRAWL_LLM_BASE_URL.
test-llm:
    FERROCRAWL_LLM_TESTS=1 cargo {{cargo_config}} nextest run -p fc-llm -p ferrocrawl --locked \
        --run-ignored only --no-tests=fail --no-capture -E 'test(real_endpoint)'

# Real OCR through the parser worker process, with the models from `just ocr-models` (or
# FERROCRAWL_TEST_OCR_DIR) and, if it is installed, tesseract.
test-ocr dir="data/ocr-models":
    FERROCRAWL_OCR_TESTS=1 FERROCRAWL_TEST_OCR_DIR="$(cd {{dir}} && pwd)" cargo {{cargo_config}} nextest run \
        -p ferrocrawl --locked --run-ignored only --no-tests=fail -E 'binary(ocr_models)'

# Pinned official SDKs against a running ferrocrawl (needs uv and node; installs the locked SDKs).
test-compat: spec
    cd tests/compat/python && uv sync --locked -q
    cd tests/compat/node && npm ci --ignore-scripts --no-audit --no-fund
    FERROCRAWL_BROWSER_TESTS=1 cargo {{cargo_config}} nextest run -p ferrocrawl --locked --run-ignored only --no-tests=fail \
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

# Where `just deploy` installs, e.g. `just bin_dir=/opt/x deploy`. No launch_app: don't open the app.
bin_dir := home_directory() / ".local/bin"
app_dir := home_directory() / "Applications"
launch_app := "yes"
target_dir := env("CARGO_TARGET_DIR", justfile_directory() / "target")
app_bundle := target_dir / "Ferrocrawl.app"

# Run the server in the foreground with an optional config file.
serve config="ferrocrawl.toml":
    cargo {{cargo_config}} run --locked -p ferrocrawl -- serve --config {{config}}

# Run any ferrocrawl CLI command, e.g. `just run scrape https://example.com`.
run *args:
    cargo {{cargo_config}} run --locked -p ferrocrawl -- {{args}}

# Packages are installed anew every week, not taken from a layer cached earlier.
fresh_packages := "--build-arg PACKAGES_WEEK=$(( $(date +%s) / 604800 ))"

# Build the isolation images the browser engine needs (fc-egress gateway + headless Chromium).
images: images-media
    docker build --pull {{fresh_packages}} -f deploy/egress.Dockerfile -t ferrocrawl-egress:latest .
    docker build --pull {{fresh_packages}} -t ferrocrawl-browser:latest deploy/browser

# Build the image the media formats need (yt-dlp + ffmpeg).
images-media:
    docker build --pull {{fresh_packages}} -t ferrocrawl-media:latest deploy/media

# Download the two OCR models (about 12 MB) for `[ocr] engine = "ocrs"`. Nothing else ever does.
ocr-models dir="data/ocr-models":
    mkdir -p {{dir}}
    curl -fsSL -o {{dir}}/text-detection.onnx https://ocrs-models.s3-accelerate.amazonaws.com/text-detection.onnx
    curl -fsSL -o {{dir}}/text-recognition.onnx https://ocrs-models.s3-accelerate.amazonaws.com/text-recognition.onnx
    printf '%s  %s\n' \
        a917b23dbd9524b465df7e922641b3ff2981623df4ded5a0234004ef2fee7cfe {{dir}}/text-detection.onnx \
        86c145c2edb96c8caed5b1ebb8f44d706408922211451c309c625157dd6061c5 {{dir}}/text-recognition.onnx \
        | shasum -a 256 -c -

# Build the sandbox image interact code (node, python, bash) runs in.
images-sandbox:
    docker build --pull {{fresh_packages}} -t ferrocrawl-sandbox:latest deploy/sandbox

# Build, install and (re)start ferrocrawl on this machine (with its menu bar app on macOS).
deploy: release _install _install-app _images-if-docker
    @"{{bin_dir}}/ferrocrawl" service restart
    @just --justfile "{{justfile()}}" bin_dir="{{bin_dir}}" app_dir="{{app_dir}}" launch_app="{{launch_app}}" _after-deploy

# Stop the background service.
stop: _require-installed
    @"{{bin_dir}}/ferrocrawl" service stop

# Show the background service's state.
status: _require-installed
    @"{{bin_dir}}/ferrocrawl" service status || [ $? -eq 3 ]

# Follow the background service's log.
logs: _require-installed
    @"{{bin_dir}}/ferrocrawl" service logs -f

# Build Ferrocrawl.app, the macOS menu bar app, in the target directory (ad-hoc signed).
[macos]
menubar-app:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo {{cargo_config}} build --release --locked -p ferrocrawl-menubar
    app="{{app_bundle}}"
    icons=$(mktemp -d)
    trap 'rm -rf "$icons"' EXIT
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cp "{{target_dir}}/release/ferrocrawl-menubar" "$app/Contents/MacOS/"
    version=$(cargo pkgid -p ferrocrawl-menubar | sed 's/.*[#@]//')
    sed "s/@VERSION@/$version/g" crates/ferrocrawl-menubar/macos/Info.plist > "$app/Contents/Info.plist"
    plutil -lint -s "$app/Contents/Info.plist"
    "{{target_dir}}/release/ferrocrawl-menubar" --export-iconset "$icons/Ferrocrawl.iconset"
    iconutil -c icns -o "$app/Contents/Resources/Ferrocrawl.icns" "$icons/Ferrocrawl.iconset"
    codesign --force --sign - --identifier dev.ferrocrawl.menubar "$app"
    codesign --verify --strict "$app"
    echo "built $app"

# Install by renaming, so that a running ferrocrawl keeps its old file until it restarts.
_install:
    @mkdir -p "{{bin_dir}}"
    @cp "{{target_dir}}/release/ferrocrawl" "{{bin_dir}}/.ferrocrawl.new"
    @mv -f "{{bin_dir}}/.ferrocrawl.new" "{{bin_dir}}/ferrocrawl"
    @echo "installed {{bin_dir}}/ferrocrawl"

[macos]
_install-app: menubar-app
    #!/usr/bin/env bash
    set -euo pipefail
    target="{{app_dir}}/Ferrocrawl.app"
    mkdir -p "{{app_dir}}"
    # Quit the copy being replaced, and only that one. The service keeps running.
    for pid in $(pgrep -x ferrocrawl-menubar || true); do
        if [ "$(ps -p "$pid" -o comm=)" = "$target/Contents/MacOS/ferrocrawl-menubar" ]; then
            kill "$pid" || true
        fi
    done
    rm -rf "$target.new"
    ditto "{{app_bundle}}" "$target.new"
    rm -rf "$target"
    mv "$target.new" "$target"
    echo "installed $target"

[linux]
_install-app:

_images-if-docker:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! docker info >/dev/null 2>&1; then
        echo "warning: Docker is not running, so the browser images were not built. Scraping works;" >&2
        echo "         screenshots, actions and JavaScript rendering need: start Docker, then 'just images'" >&2
    elif ! just --justfile "{{justfile()}}" images images-sandbox; then
        echo "warning: building the container images failed; run 'just images images-sandbox' to see why" >&2
    fi

_after-deploy:
    #!/usr/bin/env bash
    set -euo pipefail
    "{{bin_dir}}/ferrocrawl" service status
    if [ "{{os()}}" = macos ] && [ -n "{{launch_app}}" ]; then
        open "{{app_dir}}/Ferrocrawl.app"
        echo
        echo "Ferrocrawl is in the menu bar: start, stop, settings, logs and agent setup."
    fi
    echo
    echo "Try it:          {{bin_dir}}/ferrocrawl scrape https://example.com"
    echo "Agents:          menu bar > Connect an AI Agent (or docs/features/menubar.md)"
    echo "Control:         just status, just stop, just logs; ferrocrawl service --help"
    echo "Start at login:  {{bin_dir}}/ferrocrawl service enable"
    case ":$PATH:" in *":{{bin_dir}}:"*) ;; *) echo "note: {{bin_dir}} is not on your PATH" ;; esac

_require-installed:
    @test -x "{{bin_dir}}/ferrocrawl" || { echo "ferrocrawl is not installed in {{bin_dir}}; run 'just deploy'" >&2; exit 1; }

# Build the compose stack's images.
compose-build: _require-compose
    docker compose -f {{compose_file}} build

# Start the full compose stack (ferrocrawl, fc-egress, SearXNG, sandbox runner) in the background.
compose-up: _require-compose
    docker compose -f {{compose_file}} up -d

# Start the compose stack including the optional Ollama profile.
compose-up-llm: _require-compose
    docker compose -f {{compose_file}} --profile ollama up -d

# Stop the compose stack.
compose-down: _require-compose
    docker compose -f {{compose_file}} down

# Follow the compose stack's logs.
compose-logs: _require-compose
    docker compose -f {{compose_file}} logs -f

# Build the compose stack's images and (re)start it.
compose-deploy: compose-build compose-up

# Search backend, pinned by digest (multi-arch index of searxng/searxng:latest, 2026-11-24).
searxng_image := "searxng/searxng@sha256:a7fc607aa6723f5a8982105bcc5ffba4d1b9fc7c6922a31a88d6e4cba49ef12a"
searxng_settings := justfile_directory() / "deploy/searxng/settings.yml"

# Start a local SearXNG on 127.0.0.1 and wait until it answers JSON. Point `[search] searxng_url` at it.
searxng-up port="8888" name="ferrocrawl-searxng":
    #!/usr/bin/env bash
    set -euo pipefail
    if docker container inspect {{name}} >/dev/null 2>&1; then
        docker start {{name}} >/dev/null
    else
        docker run -d --name {{name}} --restart unless-stopped \
            --publish 127.0.0.1:{{port}}:8080 \
            --cap-drop ALL --security-opt no-new-privileges \
            --memory 1g --pids-limit 512 \
            --env SEARXNG_SECRET="$(openssl rand -hex 32)" \
            --volume "{{searxng_settings}}:/etc/searxng/settings.yml:ro" \
            {{searxng_image}} >/dev/null
    fi
    # 400 ("No query") means JSON is enabled; no search engine is contacted.
    for _ in $(seq 60); do
        status="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:{{port}}/search?format=json" || true)"
        if [ "$status" = 400 ] || [ "$status" = 200 ]; then
            echo "SearXNG is ready: [search] searxng_url = \"http://127.0.0.1:{{port}}\""
            exit 0
        fi
        sleep 1
    done
    echo "SearXNG did not become ready (last HTTP status: $status); see: docker logs {{name}}" >&2
    exit 1

# Stop and remove the local SearXNG.
searxng-down name="ferrocrawl-searxng":
    docker rm --force {{name}}

# Remove build artifacts and downloaded contract bytes.
clean:
    cargo clean
    rm -rf spec/raw

_require-compose:
    @test -f {{compose_file}} || { echo "{{compose_file}} does not exist yet (packaging lands in M21)" >&2; exit 1; }
