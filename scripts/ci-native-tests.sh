#!/usr/bin/env bash
# Keep --workspace on both PR runners. Splitting by package changes Cargo's
# feature resolution and forces a different set of dependencies to compile.
set -euo pipefail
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
    extra="$(cargo metadata --locked --no-deps --format-version 1 | "$python" -c '
import json, sys
for package in json.load(sys.stdin)["packages"]:
    for target in package["targets"]:
        kind = target["kind"][0]
        if target["test"] and kind in ("bin", "example", "bench"):
            print(f"--{kind}", target["name"])
')"
    args=(--test '*')
    while read -r flag name; do
      if [[ -n "$flag" ]]; then args+=("$flag" "${name%$'\r'}"); fi
    done <<< "$extra"
    "${test_cmd[@]}" "${args[@]}"
    # Plain cargo test also builds examples and runs doctests. Explicit
    # target selectors turn both off, and --doc must run by itself.
    scripts/build-target.sh "$target" build --locked --workspace --profile test --examples
    "${test_cmd[@]}" --doc
    ;;
  *)
    echo "Unknown test suite: $suite" >&2
    exit 2
    ;;
esac
