#!/usr/bin/env bash
# Build the pinned XFCE desktop image and the debug binaries it runs:
#
#   scripts/linux-desktop/build.sh [--seeded]
#
# --seeded leaves out the GGUF speech helper, which a seeded library never
# starts (screenshots.sh); recording-check.sh needs it.
# The sherpa-onnx archive is fetched and verified inside the image, so the
# host needs only Docker. CARGO_BUILD_JOBS defaults to 2, which fits a
# hosted arm64 runner and Docker Desktop's default memory.
set -euo pipefail
[[ "${BROSCRIBE_LINUX_CARGO_REGISTRY_DIR:-/}" == /* && "${BROSCRIBE_LINUX_TARGET_DIR:-/}" == /* ]] || { echo "the BROSCRIBE_LINUX_*_DIR folders must be absolute paths" >&2; exit 1; }
harness="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$harness/../.." && pwd)"
script="$root/scripts/docker-linux-test.sh"
image="$(sed -n 's/^IMAGE="\(.*\)"$/\1/p' "$script")"
toolchain="$(sed -n 's/^IMAGE_TOOLCHAIN="\(.*\)"$/\1/p' "$script")"
packages="$(sed -n '/apt-get install -y -qq --no-install-recommends/,/ffmpeg/{ /apt-get install/d; s/\\//; s@>/dev/null@@; p; }' "$script" | xargs)"
test -n "$image"
test -n "$packages"
channel="$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$root/rust-toolchain.toml")"
if [[ "$channel" != "$toolchain" ]]; then
  echo "rust-toolchain.toml pins ${channel} but the image is ${toolchain}: update $script" >&2
  exit 1
fi
tag=broscribe-linux-xfce:20261118
for attempt in 1 2 3; do
  if docker build --platform linux/arm64 --progress plain \
    --build-arg "RUST_IMAGE=$image" --build-arg "BUILD_PACKAGES=$packages" \
    -t "$tag" "$harness"; then
    break
  fi
  [[ $attempt != 3 ]] || exit 1
  echo "docker build failed (attempt $attempt); retrying" >&2
  sleep 30
done
# fetch.sh checks the archive against SHA256SUMS and ARCHIVE_SIZES. Only its
# own folder is writable.
docker run --rm --platform linux/arm64 --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$root:/src:ro" -v "$root/third_party/sherpa-onnx:/src/third_party/sherpa-onnx" \
  -w /src "$tag" third_party/sherpa-onnx/fetch.sh --target linux-aarch64
speech="-p broscribe-transcribe"
[[ "${1:-}" != --seeded ]] || speech=""
# Share caches with the workspace Linux test script: its named volumes, or
# the absolute folders it also takes (CI restores them). This build has network
# for the registry; the desktop run uses the binaries with networking disabled.
# RUSTUP_TOOLCHAIN selects the image's toolchain over rust-toolchain.toml, so
# rustup does not download the rustfmt and clippy components it lists, which
# a build does not need; RUSTUP_AUTO_INSTALL=0 refuses any other download.
docker run --rm --platform linux/arm64 --user 0:0 \
  -e "RUSTUP_TOOLCHAIN=$toolchain" -e RUSTUP_AUTO_INSTALL=0 \
  -e CARGO_TARGET_DIR=/target -e "CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}" \
  -e CARGO_INCREMENTAL=0 -e "SPEECH=$speech" \
  -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  -e "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C link-arg=-fuse-ld=lld" \
  -e SHERPA_ONNX_LIB_DIR=/src/third_party/sherpa-onnx/lib-linux-aarch64 \
  -v "$root:/src:ro" -v "${BROSCRIBE_LINUX_CARGO_REGISTRY_DIR:-broscribe-linux-cargo}:/usr/local/cargo/registry" \
  -v "${BROSCRIBE_LINUX_TARGET_DIR:-broscribe-linux-target}:/target" -w /src "$tag" \
  sh -ec '
    # Keep the fixture example’s dev-dependency features out of the app build.
    cargo build --locked -p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker $SPEECH
    # --workspace: the dependency features cargo test uses, so its cache serves here.
    cargo build --locked --workspace --example seed_showcase
  '
