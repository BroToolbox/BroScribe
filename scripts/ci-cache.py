#!/usr/bin/env python3
"""Helpers for CI Cargo caching (vendor mtime normalization, registry staging, and pruning).

Subcommands:
  normalize-vendor-mtimes [root] [--target-dir <dir>]
      Sets a fixed past UTC mtime (2020-01-01T00:00:00Z) on every file inside
      `third_party/gpui-pre*`. Only runs when:
        - no cache was restored (`CACHE_MATCHED_KEY == ""`) AND `--target-dir`
          (when given) is absent or empty, OR
        - `CACHE_MATCHED_KEY` matched the cache key prefix through the vendored
          `third_party/gpui-pre*/**` hash.

  stage-registry <cargo-home> <stage-dir>
      Moves `<cargo-home>/registry/{index,cache}` (omitting unpacked `src/`)
      into a workspace-relative `<stage-dir>` so `actions/cache/save` can store
      a single cross-OS archive shared across Linux, macOS, and Windows runners.

  unpack-registry <stage-dir> [dest-registry-dir]
      Moves `{index,cache}` from `<stage-dir>` into `[dest-registry-dir]`
      (defaulting to `$CARGO_HOME/registry` or `~/.cargo/registry`) and removes
      `<stage-dir>` so the repository checkout stays clean. A missing
      `<stage-dir>` (cold cache miss) is a clean no-op.

  prune <target-dir> [repo-root]
      Removes ephemeral CI outputs (`notices/`, `linux-features.txt`,
      `incremental/`, `examples/`), un-reusable workspace crate artifacts across
      both Cargo 1.100's `build/<crate>/<hash>/` layout and legacy `deps/` +
      `.fingerprint/` + `build/<crate>-<hash>/` layouts, and C/C++ native build
      intermediates (`CMakeFiles/`, `.o`, `.obj`, `.pdb`, `.ilk`, `.tlog`,
      `.idb`) inside build-script `out/` directories before saving `target/` to
      GitHub Actions Cache on `main`, while preserving all third-party crates,
      compiled static libraries (`.a`/`.lib`), build-script binaries, and
      fingerprints Cargo needs to stay `Fresh`.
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
HASH_SUFFIX_RE = re.compile(HASH_SUFFIX + r"$")
REGISTRY_SUBDIRS = ("index", "cache")
NATIVE_INTERMEDIATE_DIRS = frozenset({"CMakeFiles"})
CMAKE_STATE_FILES = ("CMakeCache.txt", "build.ninja")
NATIVE_INTERMEDIATE_SUFFIXES = frozenset({".o", ".obj", ".pdb", ".ilk", ".tlog", ".idb"})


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


def _path_size_bytes(path: Path) -> int:
    try:
        if path.is_symlink():
            return 0
        if path.is_file():
            return path.stat().st_size
        if path.is_dir():
            total = 0
            for current_root, _, filenames in os.walk(path, followlinks=False):
                for name in filenames:
                    fpath = Path(current_root) / name
                    if not fpath.is_symlink():
                        try:
                            total += fpath.stat().st_size
                        except OSError:
                            pass
            return total
    except OSError:
        return 0
    return 0


def _remove_path(path: Path, removed: list[Path]) -> int:
    freed = _path_size_bytes(path)
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
        removed.append(path)
        return freed
    if path.exists() or path.is_symlink():
        path.unlink()
        removed.append(path)
        return freed
    return 0


def _prune_native_out_dir(out_dir: Path, removed: list[Path]) -> int:
    """Remove C/C++ build intermediates inside a build-script `out/` directory.

    Keeps compiled static/shared libraries (`.a`, `.lib`, `.so`, `.dylib`, `.dll`),
    generated Rust bindings, headers, and manifests so Cargo and linkers remain
    fully `Fresh` on warm cache hits.
    """
    freed = 0
    if not out_dir.is_dir() or out_dir.is_symlink():
        return 0
    for current_root, dirnames, filenames in os.walk(out_dir, topdown=True, followlinks=False):
        root_path = Path(current_root)
        kept_dirs: list[str] = []
        pruned_cmake_dir = False
        for dirname in sorted(dirnames):
            candidate = root_path / dirname
            if dirname in NATIVE_INTERMEDIATE_DIRS and not candidate.is_symlink():
                freed += _remove_path(candidate, removed)
                pruned_cmake_dir = True
            else:
                kept_dirs.append(dirname)
        dirnames[:] = kept_dirs

        # Keep the CMake build directory consistent: if `CMakeFiles/` was pruned,
        # also remove sibling `CMakeCache.txt` / `build.ninja` so a future build-script
        # rerun reconfigures cleanly instead of failing on missing `CMakeFiles/rules.ninja`.
        if pruned_cmake_dir:
            for state_name in CMAKE_STATE_FILES:
                state_path = root_path / state_name
                if state_path.exists() and not state_path.is_symlink():
                    freed += _remove_path(state_path, removed)

        for filename in sorted(filenames):
            if Path(filename).suffix.lower() in NATIVE_INTERMEDIATE_SUFFIXES:
                candidate = root_path / filename
                if candidate.exists() and not candidate.is_symlink():
                    freed += _remove_path(candidate, removed)
    return freed


def default_cargo_registry_dir() -> Path:
    cargo_home = os.environ.get("CARGO_HOME", "").strip()
    if cargo_home:
        return Path(cargo_home) / "registry"
    return Path.home() / ".cargo" / "registry"


def stage_registry(cargo_home: Path, stage_dir: Path) -> list[str]:
    """Move `<cargo_home>/registry/{index,cache}` into `<stage_dir>` for cross-OS caching."""
    src_registry = cargo_home / "registry"
    present = [sub for sub in REGISTRY_SUBDIRS if (src_registry / sub).is_dir()]
    if not present:
        raise FileNotFoundError(f"no Cargo registry index/cache found under {src_registry}")
    if stage_dir.exists() or stage_dir.is_symlink():
        if stage_dir.is_dir() and not stage_dir.is_symlink():
            shutil.rmtree(stage_dir)
        else:
            stage_dir.unlink()
    stage_dir.mkdir(parents=True, exist_ok=True)
    moved: list[str] = []
    for sub in present:
        shutil.move(str(src_registry / sub), str(stage_dir / sub))
        moved.append(sub)
    return moved


def unpack_registry(stage_dir: Path, dest_registry_dir: Path | None = None) -> list[str]:
    """Move `{index,cache}` from `<stage_dir>` into the Cargo registry dir and remove `<stage_dir>`."""
    if not stage_dir.exists() and not stage_dir.is_symlink():
        return []
    dest = dest_registry_dir if dest_registry_dir is not None else default_cargo_registry_dir()
    moved: list[str] = []
    if stage_dir.is_dir() and not stage_dir.is_symlink():
        dest.mkdir(parents=True, exist_ok=True)
        for sub in REGISTRY_SUBDIRS:
            src_sub = stage_dir / sub
            if not src_sub.is_dir() or src_sub.is_symlink():
                continue
            dst_sub = dest / sub
            if dst_sub.exists() or dst_sub.is_symlink():
                if dst_sub.is_dir() and not dst_sub.is_symlink():
                    shutil.rmtree(dst_sub)
                else:
                    dst_sub.unlink()
            shutil.move(str(src_sub), str(dst_sub))
            moved.append(sub)
        shutil.rmtree(stage_dir)
    else:
        stage_dir.unlink()
    return moved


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


def prune_target_dir_with_stats(target_dir: Path, repo_root: Path | None = None) -> tuple[list[Path], int]:
    removed: list[Path] = []
    freed = 0
    if not target_dir.is_dir():
        return removed, freed

    for rel in ("notices", "linux-features.txt"):
        candidate = target_dir / rel
        if candidate.exists() or candidate.is_symlink():
            freed += _remove_path(candidate, removed)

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
            + r"(?:|\.(?:exe|pdb|ilk|d|dSYM))$"
        )
        if binary_stems
        else None
    )
    top_level_re = (
        re.compile(
            r"^(?:lib)?(?:"
            + "|".join(re.escape(s) for s in sorted(binary_stems | packages))
            + r")(?:|\.(?:exe|pdb|ilk|d|dSYM|rlib|rmeta|so|dylib|dll|lib|exp))$"
        )
        if (binary_stems or packages)
        else None
    )

    for profile_dir in _profile_dirs(target_dir):
        for sub in ("incremental", "examples"):
            candidate = profile_dir / sub
            if candidate.exists() or candidate.is_symlink():
                freed += _remove_path(candidate, removed)

        if top_level_re is not None:
            for entry in sorted(profile_dir.iterdir()):
                if entry.name in ("deps", "build", ".fingerprint", "incremental", "examples"):
                    continue
                if top_level_re.match(entry.name):
                    freed += _remove_path(entry, removed)

        # Legacy `.fingerprint/` layout (`<pkg>-<16hex>`).
        fp_dir = profile_dir / ".fingerprint"
        if pkg_dir_re is not None and fp_dir.is_dir():
            for entry in sorted(fp_dir.iterdir()):
                if pkg_dir_re.match(entry.name):
                    freed += _remove_path(entry, removed)

        # `build/` supports both Cargo 1.100's `build/<crate>/<hash>/` layout and
        # the legacy `build/<crate>-<16hex>/` layout.
        build_dir = profile_dir / "build"
        if build_dir.is_dir():
            for entry in sorted(build_dir.iterdir()):
                if entry.name in packages or (pkg_dir_re is not None and pkg_dir_re.match(entry.name)):
                    freed += _remove_path(entry, removed)
                    continue
                if not entry.is_dir() or entry.is_symlink():
                    continue
                if HASH_SUFFIX_RE.search(entry.name) and (entry / "output").is_file():
                    freed += _prune_native_out_dir(entry / "out", removed)
                else:
                    for hdir in sorted(entry.iterdir()):
                        if (
                            hdir.is_dir()
                            and not hdir.is_symlink()
                            and (hdir / "run").is_dir()
                            and (hdir / "out").is_dir()
                        ):
                            freed += _prune_native_out_dir(hdir / "out", removed)

        # Legacy `deps/` layout.
        deps_dir = profile_dir / "deps"
        if deps_dir.is_dir():
            for entry in sorted(deps_dir.iterdir()):
                if (pkg_deps_re is not None and pkg_deps_re.match(entry.name)) or (
                    bin_deps_re is not None and bin_deps_re.match(entry.name)
                ):
                    freed += _remove_path(entry, removed)

    return removed, freed


def prune_target_dir(target_dir: Path, repo_root: Path | None = None) -> list[Path]:
    removed, _ = prune_target_dir_with_stats(target_dir, repo_root=repo_root)
    return removed


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    usage = (
        "usage: ci-cache.py <normalize-vendor-mtimes [root] [--target-dir <dir>]"
        " | stage-registry <cargo-home> <stage-dir>"
        " | unpack-registry <stage-dir> [dest-registry-dir]"
        " | prune <target-dir> [repo-root]>"
    )
    if not args:
        print(usage, file=sys.stderr)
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
    if cmd == "stage-registry":
        if len(args) != 3:
            print("usage: ci-cache.py stage-registry <cargo-home> <stage-dir>", file=sys.stderr)
            return 2
        moved = stage_registry(Path(args[1]), Path(args[2]))
        print(f"staged shared Cargo registry directories: {', '.join(moved)}")
        return 0
    if cmd == "unpack-registry":
        if len(args) not in (2, 3):
            print("usage: ci-cache.py unpack-registry <stage-dir> [dest-registry-dir]", file=sys.stderr)
            return 2
        dest = Path(args[2]) if len(args) == 3 else None
        moved = unpack_registry(Path(args[1]), dest_registry_dir=dest)
        if moved:
            print(f"unpacked shared Cargo registry directories: {', '.join(moved)}")
        else:
            print("no shared Cargo registry cache to unpack (cold miss)")
        return 0
    if cmd == "prune":
        if len(args) not in (2, 3):
            print("usage: ci-cache.py prune <target-dir> [repo-root]", file=sys.stderr)
            return 2
        repo_root = Path(args[2]).resolve() if len(args) == 3 else REPO
        removed, freed = prune_target_dir_with_stats(Path(args[1]), repo_root=repo_root)
        print(
            f"pruned {len(removed)} ephemeral, workspace, and native-intermediate cache entries "
            f"({freed / 1_048_576:.1f} MiB freed)"
        )
        return 0
    print(f"unknown subcommand: {cmd}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
