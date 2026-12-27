#!/usr/bin/env bash
# Builds and tests the whole workspace on Linux (arm64 by default)
# in a container pinned by digest to the toolchain in rust-toolchain.toml:
#
#   scripts/docker-linux-test.sh                 build + test the workspace
#   scripts/docker-linux-test.sh --amd64          Ubuntu 24.04 x64 baseline
#   scripts/docker-linux-test.sh -p broscribe-platform-linux   package selectors only
#
# Steps: install the native build dependencies and fetch/verify the
# selected sherpa-onnx libraries as root, then drop to an unprivileged
# user (the checkout owner's UID) for the rest so permission-based tests are enforced:
# reject Metal in the workspace feature tree (except wgpu's own inert
# "metal" feature, below), then warning-free Clippy, the dev-only feature check
# of the shipping packages (full workspace), `cargo test` (which builds and
# links workspace tests, examples and `broscribe-app` with lld), then for the
# full workspace the shipping packages with their own features and the
# third-party licence inventory. BROSCRIBE_SHIPPING_STEPS names the Cargo
# commands for the shipping packages: `check` (default), `build` (links them) or
# both. Linux builds the portable CPU baseline.
#
# Cargo's registry cache and the Linux target folder live in named Docker
# volumes by default, never in the host's target/. CI can override them with
# absolute host directories via BROSCRIBE_LINUX_CARGO_REGISTRY_DIR,
# BROSCRIBE_LINUX_CARGO_GIT_DIR and BROSCRIBE_LINUX_TARGET_DIR (bind-mounted
# into the container for GitHub Actions Cache). CARGO_BUILD_JOBS (default 4) caps
# parallel rustc/link jobs so the final links fit Docker Desktop's memory.
# CARGO_PROFILE_DEV_DEBUG, BROSCRIBE_PROPTEST_LONG and BROSCRIBE_SCALE_MEETINGS,
# when set, reach the container unchanged.
set -euo pipefail

# rust:1.100.0-trixie (multi-arch index), verified from Docker Hub on 2026-11-16.
# Update together with rust-toolchain.toml.
IMAGE_TOOLCHAIN="1.100.0"
IMAGE="docker.io/library/rust:1.100.0-trixie@sha256:e19840879045c951c905d0eaa9887f3439c62000e429963371b376bac8d38c31"
PLATFORM="linux/arm64"
ARCHIVE_TARGET="linux-aarch64"
TRIPLE="aarch64-unknown-linux-gnu"
TRIPLE_UPPER="AARCH64_UNKNOWN_LINUX_GNU"
VOLUME_NAME=broscribe-linux
ubuntu_baseline=false
if [[ "${1:-}" == --amd64 ]]; then
  shift
  PLATFORM="linux/amd64"
  ARCHIVE_TARGET="linux-x64"
  TRIPLE="x86_64-unknown-linux-gnu"
  TRIPLE_UPPER="X86_64_UNKNOWN_LINUX_GNU"
  VOLUME_NAME=broscribe-linux-x64
  ubuntu_baseline=true
fi

root="$(cd "$(dirname "$0")/.." && pwd)"
channel="$(sed -n 's/^channel = "\(.*\)"$/\1/p' "${root}/rust-toolchain.toml")"
if [[ "$channel" != "$IMAGE_TOOLCHAIN" ]]; then
  echo "rust-toolchain.toml pins ${channel} but the image is ${IMAGE_TOOLCHAIN}: update IMAGE in $0" >&2
  exit 1
fi

if "$ubuntu_baseline"; then
  # Use the same pinned Rust distribution with the supported Ubuntu userland.
  # Ubuntu glibc and system libraries are used for compilation and linking.
  toolchain_image="$IMAGE"
  IMAGE="broscribe-linux-test:noble-${IMAGE_TOOLCHAIN}"
  docker build --platform "$PLATFORM" --tag "$IMAGE" - <<DOCKERFILE
FROM $toolchain_image AS rust
FROM docker.io/library/ubuntu:24.04@sha256:9a04f13b3f80ef056361e30868593b1cfd2279fe19e4081cb93a90bf56819d6a
COPY --from=rust /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH="/usr/local/cargo/bin:\$PATH"
DOCKERFILE
fi

full_workspace=false
if [[ $# -gt 0 ]]; then
  packages="$(printf '%q ' "$@")"
  for arg in "$@"; do
    case "$arg" in
      --workspace|--all)
        full_workspace=true
        ;;
    esac
  done
else
  packages="--workspace"
  full_workspace=true
fi
shipping="-p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker -p broscribe-transcribe -p broscribe-update-runner"

# Packages: PipeWire and ALSA (capture, cpal), clang (bindgen for pipewire-sys),
# cmake (whisper.cpp), and the X11/Wayland/font/Vulkan headers GPUI's Linux
# backend builds against. dbus-daemon runs the isolated Wayland portal test.
read -r -d '' inner <<EOF || true
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
# The container is thrown away after this run: skip dpkg's fsyncs and the
# documentation, manual pages and translations of the build packages.
printf 'force-unsafe-io\n' >/etc/dpkg/dpkg.cfg.d/broscribe-unsafe-io
printf '%s\n' 'path-exclude=/usr/share/doc/*' 'path-exclude=/usr/share/man/*' \
  'path-exclude=/usr/share/locale/*' >/etc/dpkg/dpkg.cfg.d/broscribe-no-docs
printf '%s\n' \
  'Acquire::Retries "3";' \
  'Acquire::http::Timeout "30";' \
  'Acquire::Languages "none";' \
  'Acquire::IndexTargets::deb::DEP-11::DefaultEnabled "false";' \
  'Acquire::IndexTargets::deb::CNF::DefaultEnabled "false";' \
  >/etc/apt/apt.conf.d/80-broscribe-retries
# Overlap independent downloads with apt-get when the base image already carries
# CA certificates and fetch prerequisites (e.g. rust:trixie on arm64).
clippy_pid=""
fetch_pid=""
cleanup_bg() {
  for pid in "\$clippy_pid" "\$fetch_pid"; do
    if [[ -n "\$pid" ]]; then
      kill -TERM -- "-\$pid" 2>/dev/null || kill -TERM "\$pid" 2>/dev/null || true
      wait "\$pid" 2>/dev/null || true
    fi
  done
}
trap cleanup_bg EXIT
if [[ -f /etc/ssl/certs/ca-certificates.crt ]]; then
  (exec setsid rustup component add clippy --toolchain "$IMAGE_TOOLCHAIN") &
  clippy_pid=\$!
  if command -v curl >/dev/null 2>&1 && command -v bzip2 >/dev/null 2>&1; then
    (cd /src && exec setsid third_party/sherpa-onnx/fetch.sh --target "$ARCHIVE_TARGET") &
    fetch_pid=\$!
  fi
fi
echo "installing the native build packages"
for attempt in 1 2 3; do
  if apt-get -o APT::Update::Error-Mode=any update -qq && (
    apt-get install -y -qq --no-install-recommends \
      libpipewire-0.3-dev libspa-0.2-dev libasound2-dev libclang-dev clang lld pkg-config cmake \
      libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev libwayland-dev \
      libfontconfig-dev libfreetype-dev libvulkan-dev libzstd-dev \
      build-essential git bzip2 ca-certificates curl ffmpeg python3 dbus-daemon >/dev/null
  ); then
    break
  fi
  [[ "\$attempt" -lt 3 ]] || exit 1
  rm -rf /var/lib/apt/lists/*
  sleep \$((attempt * 5))
done
echo "native build packages installed"
# yeslogic-fontconfig-sys emits cargo:rerun-if-changed for fontconfig's pkg-config
# link directory (e.g. /usr/lib/<arch>-linux-gnu). Cargo inspects rerun-if-changed
# directories recursively, so normalize nested entries touched by apt to a fixed
# mtime (consistent with FIXED_VENDOR_MTIME in scripts/ci-cache.py) to keep
# fontconfig and GPUI fresh across ephemeral containers.
fontconfig_libdir="\$(pkg-config --variable=libdir fontconfig 2>/dev/null || true)"
for dir in /usr/lib/*-linux-gnu \${fontconfig_libdir:+"\$fontconfig_libdir"}; do
  if [[ -d "\$dir" ]]; then
    find "\$dir" -newermt '@1577836800' -exec touch -h -d '@1577836800' {} +
    find -L "\$dir" -newermt '@1577836800' -exec touch -d '@1577836800' {} + 2>/dev/null || true
  fi
done
cd /src
if [[ -z "\$clippy_pid" ]]; then
  (exec setsid rustup component add clippy --toolchain "$IMAGE_TOOLCHAIN") &
  clippy_pid=\$!
fi
if [[ -z "\$fetch_pid" ]]; then
  (exec setsid third_party/sherpa-onnx/fetch.sh --target "$ARCHIVE_TARGET") &
  fetch_pid=\$!
fi
wait "\$clippy_pid" || { rc=\$?; clippy_pid=""; exit "\$rc"; }
clippy_pid=""
wait "\$fetch_pid" || { rc=\$?; fetch_pid=""; exit "\$rc"; }
fetch_pid=""
trap - EXIT
# Drop root before Cargo runs so chmod-based failure tests are enforced.
# Take the checkout owner's UID so tests that keep fixtures beside their
# crate can write there (CI checkouts belong to the runner user); a
# root-owned checkout falls back to 2000. --non-unique allows an image user's UID.
src_uid="\$(stat -c %u /src)"
[[ "\$src_uid" != 0 ]] || src_uid=2000
useradd --create-home --non-unique --uid "\$src_uid" --user-group --shell /bin/bash broscribe
chown broscribe:broscribe /usr/local/cargo
rm -f /usr/local/cargo/.package-cache /usr/local/cargo/.package-cache-mutate
mkdir -p /usr/local/cargo/registry /usr/local/cargo/git
find /target /usr/local/cargo/registry /usr/local/cargo/git ! -uid "\$src_uid" -exec chown -h broscribe:broscribe {} +
export SHERPA_ONNX_LIB_DIR=/src/third_party/sherpa-onnx/lib-$ARCHIVE_TARGET
export CARGO_TARGET_DIR=/target
export CARGO_TARGET_${TRIPLE_UPPER}_RUSTFLAGS="-C link-arg=-fuse-ld=lld"
# Select the image's toolchain explicitly (matching scripts/linux-desktop/build.sh)
# so rust-toolchain.toml does not trigger an unused rustfmt download on every run.
exec setpriv --reuid=broscribe --regid=broscribe --init-groups \
  env HOME=/home/broscribe USER=broscribe LOGNAME=broscribe \
  RUSTUP_TOOLCHAIN="$IMAGE_TOOLCHAIN" RUSTUP_AUTO_INSTALL=0 \
  bash -euo pipefail -s <<'USER_EOF'
cd /src
cargo --version
cargo tree --locked -e features --workspace > /target/linux-features.txt
# gpui_renderer_wgpu enables wgpu's "metal" feature on Linux too; it reaches only
# wgpu and wgpu-core, whose Metal dependencies (wgpu-core-deps-apple) are
# Apple-only, so it builds nothing here. Any other metal feature or crate fails,
# including wgpu-hal's, which would compile MSL output on Linux.
if grep -E '"metal"|[ /]metal( |$)' /target/linux-features.txt \
  | grep -vE '── (wgpu|wgpu-core) feature "metal"( \(\*\))?$'; then
  echo "error: a metal feature is enabled in the Linux build" >&2
  exit 1
fi
cargo clippy --locked --all-targets ${packages} -- -D warnings
if $full_workspace; then scripts/check-shipping-features.sh "$TRIPLE"; fi
cargo test --locked --no-fail-fast ${packages}
if $full_workspace; then
  # cargo test links broscribe-app with test features; these use the features
  # that ship.
  for step in \${BROSCRIBE_SHIPPING_STEPS:-check}; do cargo "\$step" --locked $shipping; done
  python3 scripts/third-party-notices.py --target "$TRIPLE" --native-lib-dir "/src/third_party/sherpa-onnx/lib-$ARCHIVE_TARGET" --out-dir /target/notices
fi
echo "linux build, clippy, tests and feature check passed"
USER_EOF
EOF

volume_args=(-v "${root}:/src")

add_cache_volume() {
  local variable=$1 destination=$2 fallback=${3:-}
  local directory=${!variable:-}
  if [[ -n "$directory" ]]; then
    if [[ "$directory" != /* ]]; then
      echo "$variable must be an absolute path: $directory" >&2
      exit 1
    fi
    mkdir -p "$directory"
    volume_args+=(-v "$directory:$destination")
  elif [[ -n "$fallback" ]]; then
    volume_args+=(-v "$fallback:$destination")
  fi
}

add_cache_volume BROSCRIBE_LINUX_CARGO_REGISTRY_DIR /usr/local/cargo/registry "${VOLUME_NAME}-cargo"
add_cache_volume BROSCRIBE_LINUX_CARGO_GIT_DIR /usr/local/cargo/git
add_cache_volume BROSCRIBE_LINUX_TARGET_DIR /target "${VOLUME_NAME}-target"

exec docker run --rm --platform "$PLATFORM" \
  -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
  -e CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}" \
  -e CARGO_PROFILE_DEV_DEBUG \
  -e CARGO_TERM_COLOR \
  -e BROSCRIBE_PROPTEST_LONG \
  -e BROSCRIBE_SCALE_MEETINGS \
  -e BROSCRIBE_SHIPPING_STEPS \
  "${volume_args[@]}" \
  "$IMAGE" bash -c "$inner"
