#!/usr/bin/env bash
# Independent checks on the same Ubuntu runner. Join every child before any
# platform job can start, even if a different check already failed.
set -euo pipefail
cd "$(dirname "$0")/.."

(
  cd scripts/tests
  # Start the largest files first and pass each filename intact.
  python3 -c '
from pathlib import Path
for test in sorted(Path(".").glob("test_*.py"), key=lambda p: -p.stat().st_size):
    print(test, end="\0")
' | xargs -0 -n 1 -P 4 python3 -m unittest
) &
tests=$!
python3 scripts/check-publish-age.py Cargo.lock &
age=$!
(scripts/install-rust.sh rustfmt && cargo fmt --all --check) &
format=$!

result=0
wait "$tests" || { echo "Shipping-script tests failed" >&2; result=1; }
wait "$age" || { echo "Lock-file check failed" >&2; result=1; }
wait "$format" || { echo "Rust setup or formatting failed" >&2; result=1; }
exit "$result"
