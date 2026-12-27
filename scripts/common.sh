# shellcheck shell=bash
# Helpers sourced by the build scripts; never executed directly.

# Fails unless the active Cargo is at least 1.100, the first release that
# enforces registry.global-min-publish-age (AGENTS.md, "Dependencies").
require_cargo_1_100() {
  local version major minor
  version="$(cargo --version | awk '{ print $2 }')"
  IFS=. read -r major minor _ <<<"${version%%-*}"
  if [[ ! "$major" =~ ^[0-9]+$ || ! "$minor" =~ ^[0-9]+$ ]] \
    || ((major < 1 || (major == 1 && minor < 100))); then
    echo "Cargo ${version} does not enforce the three-day publish-age rule; use the pinned 1.100.0 toolchain (rust-toolchain.toml)" >&2
    return 1
  fi
}

# Prints `true` when the git working tree at $1 differs from its HEAD commit: a
# tracked change, staged or not, or an untracked file .gitignore does not
# exclude (a new source file is built but is not in the commit), else `false`.
# Fails when git cannot read the tree's status, so a build is never recorded as
# clean by default. Takes no optional locks: it never rewrites the index.
git_tree_dirty() {
  local status
  if ! status="$(GIT_OPTIONAL_LOCKS=0 git -C "$1" status --porcelain=v1 --untracked-files=normal)"; then
    echo "cannot read the git status of $1" >&2
    return 1
  fi
  if [[ -n "$status" ]]; then echo true; else echo false; fi
}

# notarytool --wait limit for `xcrun notarytool submit … --timeout`, from
# BROSCRIBE_NOTARY_TIMEOUT (default 45m): a positive duration in s, m or h.
NOTARY_TIMEOUT_DEFAULT=45m
# Upload and status-polling time on top of the --wait limit before the outer
# wall-clock bound stops a stuck notarytool.
NOTARY_UPLOAD_GRACE_SECONDS=600

# Prints the validated BROSCRIBE_NOTARY_TIMEOUT, or fails.
checked_notary_timeout() {
  local value="${BROSCRIBE_NOTARY_TIMEOUT:-$NOTARY_TIMEOUT_DEFAULT}"
  if [[ ! "$value" =~ ^[1-9][0-9]{0,3}[smh]$ ]]; then
    echo 'BROSCRIBE_NOTARY_TIMEOUT must be a duration such as 45m.' >&2
    return 1
  fi
  printf '%s\n' "$value"
}

# Prints the wall-clock seconds one `notarytool submit --wait --timeout $1` may
# take in all: the --wait limit plus NOTARY_UPLOAD_GRACE_SECONDS.
notary_wall_seconds() {
  local value="$1" amount unit
  if [[ ! "$value" =~ ^([1-9][0-9]{0,3})([smh])$ ]]; then
    echo "not a notarytool duration: $value" >&2
    return 1
  fi
  amount="${BASH_REMATCH[1]}"
  unit="${BASH_REMATCH[2]}"
  case "$unit" in
    s) ;;
    m) amount=$((amount * 60)) ;;
    h) amount=$((amount * 3600)) ;;
  esac
  echo $((amount + NOTARY_UPLOAD_GRACE_SECONDS))
}

# Runs a native tool for at most $1 seconds: exit 124 when it has to be stopped.
# When BROSCRIBE_BOUNDED_STDERR is set, redirects only the child's stderr to that
# path while keeping bounded's own timeout diagnostic on stderr.
bounded() {
  python3 -c 'import os, subprocess, sys
err_path = os.environ.get("BROSCRIBE_BOUNDED_STDERR")
err_file = open(err_path, "wb") if err_path else None
try:
    sys.exit(subprocess.run(sys.argv[2:], timeout=int(sys.argv[1]), stderr=err_file).returncode)
except subprocess.TimeoutExpired:
    print(f"{sys.argv[2]} did not finish within {sys.argv[1]} s", file=sys.stderr)
    sys.exit(124)
finally:
    if err_file is not None:
        err_file.close()' "$@"
}

# Runs a command up to $1 times with $2*attempt second pause between transient failures.
retry_cmd() {
  local max_attempts="$1" base_delay="$2"
  shift 2
  local attempt=1
  while true; do
    local status=0
    if "$@"; then
      return 0
    else
      status=$?
    fi
    if (( attempt >= max_attempts )); then
      return "$status"
    fi
    local wait_s=$((base_delay * attempt))
    echo "command failed (exit $status); retrying ($attempt/$max_attempts) in ${wait_s}s: $1" >&2
    sleep "$wait_s"
    attempt=$((attempt + 1))
  done
}

# Retries `xcrun stapler staple` to absorb Apple CloudKit ticket propagation lag.
staple_with_retry() {
  retry_cmd "${BROSCRIBE_STAPLE_ATTEMPTS:-5}" "${BROSCRIBE_STAPLE_BACKOFF:-10}" xcrun stapler staple "$1"
}

# Accepts a Developer ID Application name or a 40-hex certificate SHA-1
# selector (matching codesign and sign-macos.sh).
is_distribution_sign_identity() {
  local identity="${1:-}"
  [[ "$identity" == 'Developer ID Application:'* || "$identity" =~ ^[0-9A-Fa-f]{40}$ ]]
}

# Submits $1 to notarytool with timeout $9 (wall-clock $8), saving any failure
# log to $5/${3}-<id>.log inside a mode-0700 $5. Remaining arguments are the
# notarytool auth flags. Sets NOTARY_SUBMISSION and NOTARY_STATUS on success.
notarize_and_log() {
  local artifact="$1" label="$2" log_prefix="$3" work="$4" dist="$5" repo="$6" target_dir="$7" wall="$8" timeout="$9"
  shift 9
  local notary_auth=("$@")
  local max_attempts="${BROSCRIBE_NOTARY_SUBMIT_ATTEMPTS:-3}"
  local retry_delay="${BROSCRIBE_NOTARY_RETRY_DELAY:-15}"
  local attempt=1 submit_status=1 submission="" status=""
  while true; do
    rm -f "$work/submit.json" "$work/submit.stderr"
    set +e
    BROSCRIBE_BOUNDED_STDERR="$work/submit.stderr" bounded "$wall" \
      xcrun notarytool submit "$artifact" "${notary_auth[@]}" --wait --timeout "$timeout" \
      --output-format json >"$work/submit.json"
    submit_status=$?
    set -e
    submission="$(python3 -c 'import json, sys
try:
    print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))
except (OSError, ValueError):
    print("")' "$work/submit.json" id)"
    status="$(python3 -c 'import json, sys
try:
    print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))
except (OSError, ValueError):
    print("")' "$work/submit.json" status)"
    if [[ "$status" == Accepted ]]; then
      break
    fi
    # Retry only transient transport errors (non-timeout, no submission id or Apple status).
    if [[ $submit_status -ne 124 && -z "$submission" && -z "$status" && $attempt -lt $max_attempts ]]; then
      local wait_s=$((retry_delay * attempt))
      echo "${label} transport failure (exit ${submit_status}); retrying (${attempt}/${max_attempts}) in ${wait_s}s" >&2
      sleep "$wait_s"
      attempt=$((attempt + 1))
      continue
    fi
    break
  done
  if [[ "$status" != Accepted ]]; then
    echo "${label} ${status:-failed} (notarytool exit ${submit_status})" >&2
    local redact=(--redact "$HOME" --redact "$repo" --redact "$target_dir")
    if [[ -n "${USER:-}" ]]; then redact+=(--redact "$USER"); fi
    if [[ -n "${RUNNER_TEMP:-}" ]]; then redact+=(--redact "$RUNNER_TEMP"); fi
    if [[ -n "${BROSCRIBE_SIGN_IDENTITY:-}" ]]; then redact+=(--redact "$BROSCRIBE_SIGN_IDENTITY"); fi
    local extra_roots
    extra_roots="$(python3 - "$repo" "$target_dir" <<'PY'
import sys
from pathlib import Path
repo, target = Path(sys.argv[1]), Path(sys.argv[2])
sys.path.insert(0, str(repo / "scripts"))
from desktop_artifacts import build_roots, build_root_spellings
for _, p in build_root_spellings(build_roots(target_dir=target, repo_dir=repo)):
    print(p)
PY
    )"
    while IFS= read -r extra; do
      [[ -n "$extra" ]] && redact+=(--redact "$extra")
    done <<<"$extra_roots"
    _print_redacted_stderr_tail() {
      local src="$1" heading="$2"
      [[ -s "$src" ]] || return 0
      python3 - "$src" "$heading" "${redact[@]}" <<'PY' >&2
import re, sys
from pathlib import Path
src = Path(sys.argv[1])
heading = sys.argv[2]
tokens = []
args = sys.argv[3:]
i = 0
while i + 1 < len(args):
    if args[i] == "--redact" and args[i + 1]:
        tokens.append(args[i + 1])
    i += 2
tokens = sorted(set(tokens), key=len, reverse=True)
lines = src.read_text(encoding="utf-8", errors="replace").splitlines()[-20:]
out = []
for line in lines:
    for tok in tokens:
        line = line.replace(tok, "<redacted>")
    line = re.sub(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", "<redacted-email>", line)
    out.append(line)
if out:
    print(f"{heading}:")
    for line in out:
        print(f"  {line}")
PY
    }
    _print_redacted_stderr_tail "$work/submit.stderr" "sanitized notarytool submit diagnostics"
    if [[ "$submission" =~ ^[0-9A-Fa-f-]{36}$ ]]; then
      if BROSCRIBE_BOUNDED_STDERR="$work/log.stderr" bounded "$wall" \
        xcrun notarytool log "$submission" "${notary_auth[@]}" "$work/notary-log.json" >/dev/null; then
        mkdir -p "$dist"
        chmod 700 "$dist"
        local log="$dist/${log_prefix}-${submission}.log"
        python3 "$repo/scripts/release-metadata.py" notary-log \
          --in "$work/notary-log.json" --out "$log" "${redact[@]}"
        echo "sanitized notarization log saved: ${log##*/}" >&2
      else
        _print_redacted_stderr_tail "$work/log.stderr" "sanitized notarytool log diagnostics"
        echo "could not retrieve the notarization log for submission $submission" >&2
      fi
    else
      echo "notarytool returned no submission id; nothing was accepted" >&2
    fi
    return 1
  fi
  # shellcheck disable=SC2034
  NOTARY_SUBMISSION="$submission"
  # shellcheck disable=SC2034
  NOTARY_STATUS="$status"
}
