#!/usr/bin/env bash
# Tests for one native CI job. Pull requests split them in two:
#
#   app        the unit tests of broscribe-app. That one crate is the longest
#              compile and over a third of the test time.
#   workspace  every other target and doctest, exactly as `cargo test` picks them.
#   full       everything in one job, for pushes and manual runs.
set -euo pipefail
cd "$(dirname "$0")/.."
target="${1:?missing target}"
suite="${2:?missing test suite}"
manifest=crates/broscribe-app/Cargo.toml
case "$suite" in
  full) ;;
  app)
    exec scripts/build-target.sh "$target" test --locked --no-fail-fast -p broscribe-app --lib
    ;;
  workspace)
    # `--exclude broscribe-app` would change the features of about 50 cached
    # dependencies. Switch off that one test target in this checkout instead.
    # A later full run here would skip the app's tests, so only a CI checkout may do it.
    [[ -n "${GITHUB_ACTIONS:-}" ]] || { echo "the workspace suite edits $manifest: CI only" >&2; exit 1; }
    [[ "$(grep -c '^\[lib\]$' "$manifest")" == 1 ]] || { echo "$manifest: expected one [lib] section" >&2; exit 1; }
    awk '{ print } $0 == "[lib]" { print "test = false" }' "$manifest" > "$manifest.ci"
    mv "$manifest.ci" "$manifest"
    ;;
  *)
    echo "Unknown test suite: $suite" >&2
    exit 2
    ;;
esac
exec scripts/build-target.sh "$target" test --locked --workspace --no-fail-fast
