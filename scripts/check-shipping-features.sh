#!/usr/bin/env bash
# Fail when a dev-only test feature reaches the six shipping packages on one
# Rust target:
#
#   scripts/check-shipping-features.sh <rust-target>
#
# Offline: run it after a Cargo command that fetched the target's crates.
set -euo pipefail
target="${1:?usage: $0 <rust-target>}"
cd "$(dirname "$0")/.."
tree="$(cargo tree --locked --offline --target "$target" --edges normal -e features \
  -p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker -p broscribe-transcribe -p broscribe-update-runner)"
if grep -E 'feature "(test-no-fsync|test-support)"' <<<"$tree"; then
  echo "error: shipping dependency graph activates a dev-only test feature" >&2
  exit 1
fi
