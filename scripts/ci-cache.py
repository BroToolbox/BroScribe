#!/usr/bin/env python3
"""Helpers for CI Cargo caching (vendor mtime normalization and cache pruning).

Subcommands:
  normalize-vendor-mtimes [root] [--target-dir <dir>]
      Sets a fixed past UTC mtime (2020-01-01T00:00:00Z) on every file inside
      `third_party/gpui-pre*`. Only runs when:
        - no cache was restored (`CACHE_MATCHED_KEY == ""`) AND `--target-dir`
          (when given) is absent or empty, OR
        - `CACHE_MATCHED_KEY` matched the cache key prefix through the vendored
          `third_party/gpui-pre*/**` hash.

  prune <target-dir> [repo-root]
      Removes ephemeral CI outputs (`notices/`, `linux-features.txt`,
      `incremental/`, `examples/`) and un-reusable workspace crate artifacts
      (workspace binaries, test executables, PDBs, dSYMs, and workspace entries
      in `deps/`, `build/`, and `.fingerprint/`) before saving `target/` to
      GitHub Actions Cache on `main`, while preserving all third-party crates
      and native build outputs.
"""

from __future__ import annotations

import os
import re
import shutil
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
FIXED_VENDOR_MTIME = 1577836800  # 2020-01-01T00:00:00Z
HASH_SUFFIX = r"-[0-9a-f]{16}"


def should_normalize_vendor_mtimes(
    primary_key: str,
    matched_key: str,
    target_dir: Path | None = None,
) -> bool:
    """Return True iff normalizing `third_party/gpui-pre*` mtimes is sound.

    Cache keys end with `-<base-hash>-<cargo-hash>`, where `<base-hash>` covers
    `rust-toolchain.toml`, `third_party/sherpa-onnx/SHA256SUMS`, and
    `third_party/gpui-pre*/**` (plus `scripts/docker-linux-test.sh` on Linux),
    and hashes are hexadecimal strings containing no hyphens.
    """
    if not matched_key:
        if target_dir is not None and target_dir.is_dir():
            try:
                if any(target_dir.iterdir()):
                    return False
            except OSError:
                return False
        return True
    if not primary_key or "-" not in primary_key:
        return False
    vendor_prefix = primary_key.rsplit("-", 1)[0] + "-"
    return matched_key.startswith(vendor_prefix)


def normalize_vendor_mtimes(root: Path, mtime: int = FIXED_VENDOR_MTIME) -> int:
    third_party = root / "third_party"
    if not third_party.is_dir():
        return 0
    touched = 0
    for vendor_dir in sorted(third_party.glob("gpui-pre*")):
        if not vendor_dir.is_dir():
            continue
        for current_root, _, filenames in os.walk(vendor_dir):
            for name in filenames:
                file_path = Path(current_root) / name
                if file_path.is_symlink():
                    continue
                os.utime(file_path, (mtime, mtime))
                touched += 1
    return touched


def discover_workspace_targets(repo_root: Path) -> tuple[set[str], set[str]]:
    """Return `(package_names, binary_or_test_stems)` for workspace crates under `crates/`."""
    packages: set[str] = set()
    binary_stems: set[str] = set()
    crates_dir = repo_root / "crates"
    if not crates_dir.is_dir():
        return packages, binary_stems

    for manifest in sorted(crates_dir.glob("*/Cargo.toml")):
        crate_dir = manifest.parent
        try:
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, tomllib.TOMLDecodeError):
            continue
        pkg = data.get("package", {})
        name = pkg.get("name")
        if isinstance(name, str) and name:
            packages.add(name)
            binary_stems.add(name)
            binary_stems.add(name.replace("-", "_"))
        for section in ("bin", "test", "example", "bench"):
            entries = data.get(section, [])
            if isinstance(entries, list):
                for entry in entries:
                    if isinstance(entry, dict) and isinstance(entry.get("name"), str):
                        stem = entry["name"]
                        binary_stems.add(stem)
                        binary_stems.add(stem.replace("-", "_"))
        for subdir in ("tests", "examples", "benches", "src/bin"):
            subpath = crate_dir / subdir
            if subpath.is_dir():
                for rs in subpath.glob("*.rs"):
                    binary_stems.add(rs.stem)
                    binary_stems.add(rs.stem.replace("-", "_"))
                for sub_main in subpath.glob("*/main.rs"):
                    stem = sub_main.parent.name
                    binary_stems.add(stem)
                    binary_stems.add(stem.replace("-", "_"))
    return packages, binary_stems


def _remove_path(path: Path, removed: list[Path]) -> None:
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
        removed.append(path)
    elif path.exists() or path.is_symlink():
        path.unlink()
        removed.append(path)


def _profile_dirs(target_dir: Path) -> list[Path]:
    dirs: list[Path] = []
    for profile in ("debug", "release"):
        direct = target_dir / profile
        if direct.is_dir() and not direct.is_symlink():
            dirs.append(direct)
        for nested in sorted(target_dir.glob(f"*/{profile}")):
            if nested.is_dir() and not nested.is_symlink():
                dirs.append(nested)
    return dirs


def prune_target_dir(target_dir: Path, repo_root: Path | None = None) -> list[Path]:
    removed: list[Path] = []
    if not target_dir.is_dir():
        return removed

    for rel in ("notices", "linux-features.txt"):
        candidate = target_dir / rel
        if candidate.exists() or candidate.is_symlink():
            _remove_path(candidate, removed)

    root = repo_root if repo_root is not None else REPO
    packages, binary_stems = discover_workspace_targets(root)
    pkg_snakes = {p.replace("-", "_") for p in packages}

    pkg_dir_re = (
        re.compile(
            r"^(?:" + "|".join(re.escape(p) for p in sorted(packages)) + r")" + HASH_SUFFIX + r"$"
        )
        if packages
        else None
    )
    pkg_deps_re = (
        re.compile(
            r"^(?:lib)?(?:"
            + "|".join(re.escape(p) for p in sorted(pkg_snakes))
            + r")"
            + HASH_SUFFIX
            + r"(?:\.|$)"
        )
        if pkg_snakes
        else None
    )
    # Only delete non-library executables/debuginfo for integration test and bin stems so
    # short stems (e.g. `runner`, `runtime`) can never collide with third-party `.rlib`s.
    bin_deps_re = (
        re.compile(
            r"^(?:"
            + "|".join(re.escape(s) for s in sorted(binary_stems))
            + r")"
            + HASH_SUFFIX
            + r"(?:|\.(?:exe|pdb|d|dSYM))$"
        )
        if binary_stems
        else None
    )
    top_level_re = (
        re.compile(
            r"^(?:lib)?(?:"
            + "|".join(re.escape(s) for s in sorted(binary_stems | packages))
            + r")(?:|\.(?:exe|pdb|d|dSYM|rlib|rmeta|so|dylib|dll|lib|exp))$"
        )
        if (binary_stems or packages)
        else None
    )

    for profile_dir in _profile_dirs(target_dir):
        for sub in ("incremental", "examples"):
            candidate = profile_dir / sub
            if candidate.exists() or candidate.is_symlink():
                _remove_path(candidate, removed)

        if top_level_re is not None:
            for entry in sorted(profile_dir.iterdir()):
                if entry.name in ("deps", "build", ".fingerprint", "incremental", "examples"):
                    continue
                if top_level_re.match(entry.name):
                    _remove_path(entry, removed)

        if pkg_dir_re is not None:
            for meta_dir_name in (".fingerprint", "build"):
                meta_dir = profile_dir / meta_dir_name
                if not meta_dir.is_dir():
                    continue
                for entry in sorted(meta_dir.iterdir()):
                    if pkg_dir_re.match(entry.name):
                        _remove_path(entry, removed)

        deps_dir = profile_dir / "deps"
        if deps_dir.is_dir():
            for entry in sorted(deps_dir.iterdir()):
                if (pkg_deps_re is not None and pkg_deps_re.match(entry.name)) or (
                    bin_deps_re is not None and bin_deps_re.match(entry.name)
                ):
                    _remove_path(entry, removed)

    return removed


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if not args:
        print(
            "usage: ci-cache.py <normalize-vendor-mtimes [root] [--target-dir <dir>] | prune <target-dir> [repo-root]>",
            file=sys.stderr,
        )
        return 2
    cmd = args[0]
    if cmd == "normalize-vendor-mtimes":
        rest = args[1:]
        target_dir: Path | None = None
        positional: list[str] = []
        i = 0
        while i < len(rest):
            if rest[i] == "--target-dir":
                if i + 1 >= len(rest):
                    print("usage: ci-cache.py normalize-vendor-mtimes [root] [--target-dir <dir>]", file=sys.stderr)
                    return 2
                target_dir = Path(rest[i + 1])
                i += 2
            else:
                positional.append(rest[i])
                i += 1
        if len(positional) > 1:
            print("usage: ci-cache.py normalize-vendor-mtimes [root] [--target-dir <dir>]", file=sys.stderr)
            return 2
        root = Path(positional[0]).resolve() if positional else REPO
        primary_key = os.environ.get("CACHE_PRIMARY_KEY", "")
        matched_key = os.environ.get("CACHE_MATCHED_KEY", "")
        if not should_normalize_vendor_mtimes(primary_key, matched_key, target_dir=target_dir):
            print("skipping vendor mtime normalization: restored cache did not match vendored gpui-pre hash")
            return 0
        count = normalize_vendor_mtimes(root)
        print(f"normalized mtimes for {count} vendored gpui-pre files")
        return 0
    if cmd == "prune":
        if len(args) not in (2, 3):
            print("usage: ci-cache.py prune <target-dir> [repo-root]", file=sys.stderr)
            return 2
        repo_root = Path(args[2]).resolve() if len(args) == 3 else REPO
        removed = prune_target_dir(Path(args[1]), repo_root=repo_root)
        print(f"pruned {len(removed)} ephemeral and workspace cache entries")
        return 0
    print(f"unknown subcommand: {cmd}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
