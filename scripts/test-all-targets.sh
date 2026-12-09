#!/usr/bin/env bash
# Runs the tests on every target that can be executed on this machine.
# The determinism tests compare against constants embedded in the source, so passing tests on a
# target show that it produces bit-identical results to x86-64.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd -W 2>/dev/null || pwd)"
export CARGO_TARGET_WASM32_WASIP1_RUNNER="node --no-warnings $ROOT/scripts/runwasi.mjs"
PKGS="${PKGS:--p sim-math -p sim-frame -p sim-physics -p sim-core -p sim-rollback -p sim-net -p sim-testkit}"
HOST="$(rustc -vV | sed -n 's/^host: //p')"
for target in "$HOST" ${EXTRA_TARGETS:-i686-pc-windows-msvc wasm32-wasip1}; do
  echo "=== $target ==="
  cargo test --release --target "$target" $PKGS "$@" 2>&1 | grep -E "^error|test result|FAILED|panicked|Running" || true
done
