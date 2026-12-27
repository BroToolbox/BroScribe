#!/usr/bin/env bash
# Measure candidate release profiles before choosing one (Cargo.toml defines
# release, release-thin-lto and release-cgu1). It records, per profile, the
# clean build time and the packaged executable sizes, and optionally times a
# command you supply against each profile's executables. It changes nothing in the
# repository and decides nothing: adopt a setting in [profile.release] only
# from results recorded on the target hardware.
#
#   scripts/compare-release-profiles.sh [--profiles "release release-thin-lto"]
#       [--runs N] [-- command args…]
#
# The optional command runs with BROSCRIBE_PROFILE_BIN pointing at the
# profile's output folder, e.g. a synthetic benchmark:
#   scripts/compare-release-profiles.sh -- sh -c '"$BROSCRIBE_PROFILE_BIN/broscribe" bench …'
# Results: target/profile-comparison/results.tsv (one row per profile/run).
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"
# shellcheck source=common.sh
source "$repo/scripts/common.sh"

profiles="release release-thin-lto release-cgu1"
runs=3
command=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --profiles) profiles="${2:?--profiles needs a list}"; shift 2 ;;
        --runs) runs="${2:?--runs needs a number}"; shift 2 ;;
        --) shift; command=("$@"); break ;;
        *) echo "usage: $0 [--profiles LIST] [--runs N] [-- command args…]" >&2; exit 2 ;;
    esac
done
if [[ ! "$runs" =~ ^[1-9][0-9]*$ ]]; then echo "--runs must be a positive integer" >&2; exit 2; fi
# Each name becomes a folder that is deleted below: accept only the known ones.
read -rd '' -a names <<<"$profiles" || true
for profile in "${names[@]:-}"; do
    case "$profile" in
        release|release-thin-lto|release-cgu1) ;;
        *) echo "unknown release profile: '$profile'" >&2; exit 2 ;;
    esac
done
# Nothing below may delete or write through a link that leads elsewhere.
out_root="${CARGO_TARGET_DIR:-$repo/target}/profile-comparison"
for path in "$out_root" "$out_root"/{results.tsv,packaged,release,release-thin-lto,release-cgu1}; do
    if [[ -L "$path" ]]; then echo "refusing the symbolic link $path" >&2; exit 2; fi
done

require_cargo_1_100
host="$(rustc -vV | awk '$1 == "host:" { sub(/\r$/, "", $2); print $2 }')"
if [[ -z "$host" ]]; then echo "could not determine the Rust host target" >&2; exit 1; fi
build=(cargo build --target "$host")
if [[ "$host" == x86_64-pc-windows-msvc ]]; then
    # Apply the same static CRT policy as Windows packaging.
    build=("$repo/scripts/build-target.sh" "$host" build)
fi
mkdir -p "$out_root"
results="$out_root/results.tsv"
printf 'profile\tmetric\trun\tvalue\n' >"$results"
binaries=(broscribe-app broscribe broscribed broscribe-worker broscribe-transcribe broscribe-update-runner)

now() { python3 -c 'import time; print(f"{time.monotonic():.3f}")'; }
elapsed() { python3 -c 'import sys; print(f"{float(sys.argv[2]) - float(sys.argv[1]):.3f}")' "$1" "$2"; }
# Writes the executable as packaging ships it to $out_root/packaged. Windows
# keeps its symbols in a separate file, so nothing is stripped there.
packaged_copy() {
    case "$(uname)" in
        Darwin) strip -x -o "$out_root/packaged" "$1" ;;
        Linux) strip --strip-unneeded -o "$out_root/packaged" "$1" ;;
        *) cp "$1.exe" "$out_root/packaged" ;;
    esac
}

for profile in "${names[@]}"; do
    target_dir="$out_root/$profile"
    rm -rf "$target_dir"
    start="$(now)"
    CARGO_TARGET_DIR="$target_dir" "${build[@]}" --locked --profile "$profile" \
        -p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker -p broscribe-transcribe -p broscribe-update-runner
    printf '%s\tclean_build_seconds\t1\t%s\n' "$profile" "$(elapsed "$start" "$(now)")" >>"$results"
    bin_dir="$target_dir/$host/$profile"
    for binary in "${binaries[@]}"; do
        packaged_copy "$bin_dir/$binary"
        printf '%s\tbytes:%s\t1\t%s\n' "$profile" "$binary" "$(wc -c <"$out_root/packaged" | tr -d ' ')" >>"$results"
    done
    if [[ ${#command[@]} -gt 0 ]]; then
        for run in $(seq 1 "$runs"); do
            start="$(now)"
            BROSCRIBE_PROFILE_BIN="$bin_dir" "${command[@]}" >/dev/null
            printf '%s\tcommand_seconds\t%s\t%s\n' "$profile" "$run" "$(elapsed "$start" "$(now)")" >>"$results"
        done
    fi
done
echo "results: $results"
