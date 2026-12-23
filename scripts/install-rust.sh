#!/usr/bin/env bash
# Install the toolchain that rust-toolchain.toml pins, in a GitHub Actions job:
#
#   scripts/install-rust.sh [component…]
#
# RUST_TOOLCHAIN is the version the workflow expects. On Windows the next steps
# also link with the toolchain's own rust-lld.exe, much faster than link.exe
# (still /MT through .cargo/config.toml).
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=common.sh
source scripts/common.sh

channel="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
if [[ "$channel" != "$RUST_TOOLCHAIN" ]]; then
  echo "rust-toolchain.toml pins ${channel}; the workflow expects ${RUST_TOOLCHAIN}" >&2
  exit 1
fi
args=(--profile minimal)
for component in "$@"; do args+=(--component "$component"); done
retry_cmd 3 5 rustup toolchain install "$RUST_TOOLCHAIN" "${args[@]}"
rustc --version | grep -F "rustc ${RUST_TOOLCHAIN} "
cargo --version | grep -F "cargo ${RUST_TOOLCHAIN} "
if [[ "${RUNNER_OS:-}" == Windows ]]; then
  sysroot="$(cygpath -u "$(rustc --print sysroot)")"
  rust_lld="$sysroot/lib/rustlib/x86_64-pc-windows-msvc/bin/rust-lld.exe"
  if [[ -f "$rust_lld" ]]; then
    echo "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=$(cygpath -w "$rust_lld")" >> "$GITHUB_ENV"
  fi
fi
