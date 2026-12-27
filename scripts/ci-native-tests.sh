#!/usr/bin/env bash
# Keep --workspace on both PR runners. Splitting by package changes Cargo's
# feature resolution and forces a different set of dependencies to compile.
set -euo pipefail
cd "$(dirname "$0")/.."
target="${1:?missing target}"
suite="${2:?missing test suite}"
test_cmd=(scripts/build-target.sh "$target" test --locked --workspace --no-fail-fast)
case "$suite" in
  full)
    "${test_cmd[@]}"
    ;;
  unit)
    "${test_cmd[@]}" --lib
    ;;
  integration)
    # --bins would override test=false on shipping binaries. Select only
    # targets that Cargo would run in a plain workspace test.
    python=python3
    if [[ "$target" == x86_64-pc-windows-msvc ]]; then python=python; fi
    # Normalize Windows line endings before splitting selectors. A trailing
    # carriage return becomes part of the target name passed to Cargo.
    selectors="$(cargo metadata --locked --no-deps --format-version 1 | "$python" -c '
import json, sys
seen = set()
for package in json.load(sys.stdin)["packages"]:
    for target in package["targets"]:
        kind = target["kind"][0]
        key = (kind, target["name"])
        if target["test"] and kind in ("test", "bin", "example", "bench") and key not in seen:
            print(f"--{kind}", target["name"])
            seen.add(key)
' | tr -d '\r')"
    args=()
    while read -r flag name; do
      if [[ -n "$flag" ]]; then args+=("$flag" "$name"); fi
    done <<< "$selectors"
    [[ ${#args[@]} -gt 0 ]] || { echo "No integration targets found" >&2; exit 1; }
    result=0
    "${test_cmd[@]}" "${args[@]}" || result=1
    # Plain cargo test also builds examples and runs doctests. Explicit
    # target selectors turn both off, and --doc must run by itself.
    scripts/build-target.sh "$target" build --locked --workspace --profile test --examples || result=1
    "${test_cmd[@]}" --doc || result=1
    exit "$result"
    ;;
  *)
    echo "Unknown test suite: $suite" >&2
    exit 2
    ;;
esac
