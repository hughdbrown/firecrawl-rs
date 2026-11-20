#!/usr/bin/env bash
# Capture the wire requests of the pinned official SDKs into fixtures/wire/ (PROMPT.md M0a).
# Requires: uv (Python SDK, tests/compat/python/uv.lock) and npm (tests/compat/node).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
out="$root/fixtures/wire"
mkdir -p "$out"
tmp="$(mktemp -d)"
trap 'kill "${pid:-}" 2>/dev/null || true; rm -rf "$tmp"' EXIT

capture() {
  local name="$1"; shift
  rm -f "$tmp/port"
  python3 -I "$here/recorder.py" "$out/$name.jsonl" "$tmp/port" &
  pid=$!
  for _ in $(seq 50); do [[ -s "$tmp/port" ]] && break; sleep 0.1; done
  local base="http://127.0.0.1:$(cat "$tmp/port")"
  echo "== $name ($base)"
  "$@" "$base"
  kill "$pid"; wait "$pid" 2>/dev/null || true
  echo "   $(wc -l < "$out/$name.jsonl") requests recorded"
}

(cd "$here/python" && uv sync --locked -q)
(cd "$here/node" && npm ci --ignore-scripts --no-audit --no-fund >/dev/null)
capture "firecrawl-py-4.57.0" bash -c 'cd "$0/python" && uv run --locked python -I capture.py "$1"' "$here"
capture "firecrawl-js-4.54.0" bash -c 'cd "$0/node" && node capture.mjs "$1"' "$here"
