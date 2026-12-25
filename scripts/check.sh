#!/usr/bin/env bash
# Every automated check, in the order a failure is cheapest to find. Run from anywhere;
# re-enters `nix develop` when the toolchain is not on PATH.
#
#   scripts/check.sh          format, clippy, all native tests, the wasm UI type check
#   scripts/check.sh --ui     also build the UI with trunk (writes dist/)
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
step cargo clippy --locked --all-targets -- -D warnings
step cargo clippy --locked -p slskr-web --target wasm32-unknown-unknown -- -D warnings
# soulseek (incl. the two-peer interop suite), slskr (http_smoke, web, documented routes),
# slskr-types (API.md tables) and repo-checks (UI, boundaries, docs, tracked files).
step cargo test --locked
$ui && (cd crates/slskr-web && NO_COLOR=true step trunk build --frozen)
$nix && step nix build .#slskr
echo ok
