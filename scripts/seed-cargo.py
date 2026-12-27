#!/usr/bin/env python3
"""Warm plain Cargo checks in a fresh macOS worktree from a trusted, idle local build."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

REPO = Path(__file__).resolve().parents[1]
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
# These builds record the absolute sherpa library path or keep CMake build trees.
LOCAL_NATIVE = {"sherpa-onnx-sys", "transcribe-cpp-sys", "whisper-rs-sys"}


def seed(source: Path, repo: Path) -> int:
    import fcntl

    source = source.resolve()
    debug = source / "target/debug"
    target = repo / "target"
    if target.exists() or target.is_symlink():
        raise ValueError(f"{target} already exists, leaving it untouched")
    if debug.stat().st_dev != repo.stat().st_dev:
        raise ValueError("use a worktree on the same APFS volume")
    # Cargo 1.100 locks debug/build while writing the per-package directories.
    with (debug / ".cargo-build-lock").open("rb") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("source build is busy") from None
        for path in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml"):
            if (source / path).read_bytes() != (repo / path).read_bytes():
                raise ValueError(f"{path} differs between worktrees")

        packages = tomllib.loads((repo / "Cargo.lock").read_text(encoding="utf-8"))["package"]
        registry = {p["name"] for p in packages if p.get("source") == CRATES_IO}
        excluded = LOCAL_NATIVE | {p["name"] for p in packages if p.get("source") != CRATES_IO}
        # Cargo will also rebuild dependents of each omitted crate.
        while True:
            dependents = {p["name"] for p in packages
                          if any(dep.split()[0] in excluded for dep in p.get("dependencies", []))}
            if dependents <= excluded:
                break
            excluded.update(dependents)
        allowed = registry - excluded
        dirs = sorted(p for p in (debug / "build").iterdir()
                      if p.name in allowed and not p.is_symlink() and p.is_dir())
        if not dirs:
            raise ValueError("no registry builds found")

        # Keep the new target invisible until the clone succeeds. Never hard-link
        # artifacts or carry across workspace binaries, incremental state or locks.
        with tempfile.TemporaryDirectory(dir=repo, prefix=".seed-") as tmp:
            stage = Path(tmp) / "target"
            build = stage / "debug/build"
            build.mkdir(parents=True)
            # Cargo only tags the cache when it creates target itself.
            shutil.copyfile(debug.parent / "CACHEDIR.TAG", stage / "CACHEDIR.TAG")
            subprocess.run(["/usr/bin/tmutil", "addexclusion", stage], check=True)
            subprocess.run(["/bin/cp", "-cRp", *dirs, build], check=True)
            if target.exists() or target.is_symlink():
                raise ValueError("target appeared during copy")
            stage.rename(target)
    return len(dirs)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="trusted checkout with a warm target/debug")
    args = parser.parse_args()
    if sys.platform != "darwin" or os.environ.get("CI"):
        parser.error("only for local macOS development")
    overrides = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_BUILD_TARGET")
    if any(os.environ.get(key) for key in overrides):
        parser.error("only for Cargo's default target directory")
    try:
        count = seed(args.source, REPO)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    print(f"Seeded {count} registry package directories. Run Cargo as usual.")


if __name__ == "__main__":
    main()
