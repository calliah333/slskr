#!/usr/bin/env bash
# Every automated check, in the order a failure is cheapest to find. Run from anywhere;
# re-enters `nix develop` when the toolchain is not on PATH.
#
#   scripts/check.sh          format, clippy, all native tests, the wasm UI type check
#   scripts/check.sh --ui     also run the UI's unit tests, and build the executable
#                             (target/debug/slskr) and the UI with trunk (writes dist/)
#   scripts/check.sh --nix    also build the packaged binary with the embedded UI
set -euo pipefail
cd "$(dirname "$0")/.."
if ! command -v cargo >/dev/null; then exec nix develop -c scripts/check.sh "$@"; fi

ui=false nix=false
for arg in "$@"; do
  case $arg in
    --ui) ui=true ;;
    --nix) nix=true ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

step() { printf '\n== %s\n' "$*"; "$@"; }

step cargo fmt --all --check

# The wasm check shares nothing with the native build, so it runs beside it, in its own
# target directory because cargo locks one per build. Its output follows the tests.
wasm_log=$(mktemp)
CARGO_TARGET_DIR=target/wasm-check cargo clippy --locked -p slskr-web \
  --target wasm32-unknown-unknown -- -D warnings >"$wasm_log" 2>&1 &
wasm=$!
trap 'kill "$wasm" 2>/dev/null || true; rm -f "$wasm_log"' EXIT

# clippy-driver is rustc plus the lints, so the test build is also the clippy run; a
# separate `cargo clippy` would compile every dependency a second time.
# soulseek (incl. the two-peer interop suite), slskr (http_smoke, web, documented routes),
# slskr-types (API.md tables) and repo-checks (UI, boundaries, docs, tracked files).
export RUSTC_WORKSPACE_WRAPPER=clippy-driver CARGO_BUILD_WARNINGS=deny
# The UI's unit tests need Leptos built for this machine too, so only --ui runs them.
if $ui; then step cargo test --locked --workspace; else step cargo test --locked; fi
# The tests never compile the daemon library or executable without their test code, so only
# this sees what nothing but a test uses.
$ui && step cargo build --locked
unset RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_WARNINGS

printf '\n== cargo clippy -p slskr-web (wasm32)\n'
wait "$wasm" || { cat "$wasm_log"; exit 1; }
tail -n 1 "$wasm_log"

$ui && (cd crates/slskr-web && NO_COLOR=true step trunk build --frozen)
$nix && step nix build .#slskr
echo ok
