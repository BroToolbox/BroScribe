"""Unit tests for scripts/ci-cache.py."""

import tempfile
import unittest
from pathlib import Path

from support import REPO, load_script

ci_cache = load_script("ci-cache.py")


class CiCacheTests(unittest.TestCase):
    def test_should_normalize_vendor_mtimes(self):
        primary = "cargo-v2-Linux-X64-linux-x64-1111aaaa-3333cccc"
        with tempfile.TemporaryDirectory() as tmp:
            empty_target = Path(tmp) / "empty"
            empty_target.mkdir()
            nonempty_target = Path(tmp) / "nonempty"
            nonempty_target.mkdir()
            (nonempty_target / "stale").write_text("x", encoding="utf-8")

            # Complete miss with missing or empty target dir: safe to normalize.
            self.assertTrue(ci_cache.should_normalize_vendor_mtimes(primary, "", target_dir=Path(tmp) / "absent"))
            self.assertTrue(ci_cache.should_normalize_vendor_mtimes(primary, "", target_dir=empty_target))
            # Complete miss with non-empty target dir (partial restore): refuse to normalize.
            self.assertFalse(ci_cache.should_normalize_vendor_mtimes(primary, "", target_dir=nonempty_target))

        # Exact cache hit: base prefix matches byte-for-byte.
        self.assertTrue(ci_cache.should_normalize_vendor_mtimes(primary, primary))
        # Cargo.lock / Cargo.toml fallback within same base prefix: still safe.
        lock_fallback = "cargo-v2-Linux-X64-linux-x64-1111aaaa-9999dddd"
        self.assertTrue(ci_cache.should_normalize_vendor_mtimes(primary, lock_fallback))
        # Different base prefix (gpui/sherpa/toolchain changed): MUST NOT normalize.
        base_changed = "cargo-v2-Linux-X64-linux-x64-ffffffff-3333cccc"
        self.assertFalse(ci_cache.should_normalize_vendor_mtimes(primary, base_changed))

    def test_normalize_vendor_mtimes_only_touches_gpui(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gpui_file = root / "third_party/gpui-0.3.0/src/gpui.rs"
            gpui_file.parent.mkdir(parents=True)
            gpui_file.write_text("pub fn ok() {}\n", encoding="utf-8")

            platform_file = root / "third_party/gpui_platform_linux-0.3.0/Cargo.toml"
            platform_file.parent.mkdir(parents=True)
            platform_file.touch()

            other_file = root / "third_party/sherpa-onnx/pins.sh"
            other_file.parent.mkdir(parents=True)
            other_file.write_text("#!/bin/sh\n", encoding="utf-8")
            other_mtime_before = int(other_file.stat().st_mtime)

            touched = ci_cache.normalize_vendor_mtimes(root)
            self.assertEqual(2, touched)
            self.assertEqual(ci_cache.FIXED_VENDOR_MTIME, int(platform_file.stat().st_mtime))
            self.assertEqual(ci_cache.FIXED_VENDOR_MTIME, int(gpui_file.stat().st_mtime))
            self.assertEqual(other_mtime_before, int(other_file.stat().st_mtime))

    def test_prune_target_dir_removes_workspace_artifacts_and_preserves_third_party(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            (target / "notices").mkdir(parents=True)
            (target / "notices/NOTICE").write_text("n", encoding="utf-8")
            (target / "linux-features.txt").write_text("tree", encoding="utf-8")

            prof = target / "x86_64-pc-windows-msvc/debug"
            for sub in ("incremental", "examples", "deps", "build", ".fingerprint"):
                (prof / sub).mkdir(parents=True)

            # Top-level workspace binaries (should be pruned).
            (prof / "broscribe-app.exe").write_bytes(b"exe")
            (prof / "broscribe_app.pdb").write_bytes(b"pdb")

            # Workspace package and integration test artifacts in deps/ (should be pruned).
            ws_rlib = prof / "deps/libbroscribe_core-0123456789abcdef.rlib"
            ws_rlib.write_bytes(b"ws")
            ws_test = prof / "deps/link_whisper_sherpa-0123456789abcdef.exe"
            ws_test.write_bytes(b"test")
            ws_test_pdb = prof / "deps/link_whisper_sherpa-0123456789abcdef.pdb"
            ws_test_pdb.write_bytes(b"pdb")
            ws_fp = prof / ".fingerprint/broscribe-core-0123456789abcdef"
            ws_fp.mkdir()
            ws_build = prof / "build/broscribe-app-0123456789abcdef"
            ws_build.mkdir()

            # Third-party artifacts (MUST be kept, including a hypothetical third-party `libruntime`).
            tp_rlib = prof / "deps/libgpui-fedcba9876543210.rlib"
            tp_rlib.write_bytes(b"gpui")
            tp_runtime = prof / "deps/libruntime-fedcba9876543210.rlib"
            tp_runtime.write_bytes(b"thirdparty-runtime")
            tp_fp = prof / ".fingerprint/gpui-fedcba9876543210"
            tp_fp.mkdir()
            tp_build = prof / "build/whisper-rs-sys-fedcba9876543210"
            tp_build.mkdir()

            removed, _ = ci_cache.prune_target_dir_with_stats(target, repo_root=REPO)
            self.assertGreaterEqual(len(removed), 10)
            self.assertFalse((target / "notices").exists())
            self.assertFalse((target / "linux-features.txt").exists())
            self.assertFalse((prof / "incremental").exists())
            self.assertFalse((prof / "examples").exists())
            self.assertFalse((prof / "broscribe-app.exe").exists())
            self.assertFalse((prof / "broscribe_app.pdb").exists())
            self.assertFalse(ws_rlib.exists())
            self.assertFalse(ws_test.exists())
            self.assertFalse(ws_test_pdb.exists())
            self.assertFalse(ws_fp.exists())
            self.assertFalse(ws_build.exists())

            # Third-party deps/build/fingerprints remain intact.
            self.assertTrue(tp_rlib.exists())
            self.assertTrue(tp_runtime.exists())
            self.assertTrue(tp_fp.exists())
            self.assertTrue(tp_build.exists())

            # Re-running on already pruned or missing dir is a no-op.
            self.assertEqual([], ci_cache.prune_target_dir_with_stats(target, repo_root=REPO)[0])
            self.assertEqual([], ci_cache.prune_target_dir_with_stats(Path(tmp) / "missing", repo_root=REPO)[0])

    def test_prune_target_dir_handles_cargo_1_100_build_layout_and_native_intermediates(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            prof = target / "aarch64-apple-darwin/debug"
            build = prof / "build"

            # Cargo 1.100 workspace package directories under build/<pkg>/<hash>/ (MUST be pruned).
            ws_core_out = build / "broscribe-core/0123456789abcdef/out"
            ws_core_out.mkdir(parents=True)
            (ws_core_out / "libbroscribe_core-0123456789abcdef.rlib").write_bytes(b"ws-rlib")
            ws_app_out = build / "broscribe-app/fedcba9876543210/out"
            ws_app_out.mkdir(parents=True)
            (ws_app_out / "broscribe_app-fedcba9876543210").write_bytes(b"ws-test-bin")

            # Third-party crate library + build-script executable under build/<tp>/<hash>/ (MUST be kept).
            gpui_out = build / "gpui/a22cd70123456789/out"
            gpui_out.mkdir(parents=True)
            gpui_rlib = gpui_out / "libgpui-a22cd70123456789.rlib"
            gpui_rmeta = gpui_out / "libgpui-a22cd70123456789.rmeta"
            gpui_rlib.write_bytes(b"rlib")
            gpui_rmeta.write_bytes(b"rmeta")
            bs_exec = build / "whisper-rs-sys/1111222233334444/out/build_script_build"
            bs_exec.parent.mkdir(parents=True)
            bs_exec.write_bytes(b"bin")

            # Third-party native build-script execution dir (`run/` + `out/`):
            # prune CMakeFiles/ and .o/.obj/.pdb/.ilk/.tlog/.idb, keep .a/.lib/.rs and run/.
            whisper_hash = build / "whisper-rs-sys/d3a738bf91bfacf9"
            (whisper_hash / "run").mkdir(parents=True)
            (whisper_hash / "run/stdout").write_text("cargo:rustc-link-lib=static=whisper\n", encoding="utf-8")
            (whisper_hash / "fingerprint").mkdir(parents=True)
            (whisper_hash / "fingerprint/run-build-script").write_text("fp", encoding="utf-8")
            cmake_root_files = whisper_hash / "out/build/CMakeFiles/rules.ninja"
            cmake_root_files.parent.mkdir(parents=True)
            cmake_root_files.write_text("# ninja rules\n", encoding="utf-8")
            cmake_cache = whisper_hash / "out/build/CMakeCache.txt"
            cmake_cache.write_text("CMAKE_BUILD_TYPE:STRING=Release\n", encoding="utf-8")
            build_ninja = whisper_hash / "out/build/build.ninja"
            build_ninja.write_text("include CMakeFiles/rules.ninja\n", encoding="utf-8")
            cmake_obj = whisper_hash / "out/build/src/CMakeFiles/whisper.dir/whisper.cpp.o"
            cmake_obj.parent.mkdir(parents=True)
            cmake_obj.write_bytes(b"o" * 4096)
            kept_build_a = whisper_hash / "out/build/src/libwhisper.a"
            kept_build_a.write_bytes(b"a" * 1024)
            kept_lib_a = whisper_hash / "out/lib/libwhisper.a"
            kept_lib_a.parent.mkdir(parents=True)
            kept_lib_a.write_bytes(b"a" * 1024)
            kept_bindings = whisper_hash / "out/bindings.rs"
            kept_bindings.write_text("pub fn whisper() {}\n", encoding="utf-8")

            sqlite_hash = build / "libsqlite3-sys/79b26b7fac3ce263"
            (sqlite_hash / "run").mkdir(parents=True)
            (sqlite_hash / "out").mkdir(parents=True)
            sqlite_obj = sqlite_hash / "out/8017ddc1302f104c-sqlite3.OBJ"
            sqlite_pdb = sqlite_hash / "out/sqlite3.pdb"
            sqlite_ilk = sqlite_hash / "out/sqlite3.ilk"
            sqlite_tlog = sqlite_hash / "out/cl.tlog"
            sqlite_idb = sqlite_hash / "out/vc143.idb"
            sqlite_lib = sqlite_hash / "out/sqlite3.lib"
            for p in (sqlite_obj, sqlite_pdb, sqlite_ilk, sqlite_tlog, sqlite_idb, sqlite_lib):
                p.write_bytes(b"x" * 512)

            removed, freed = ci_cache.prune_target_dir_with_stats(target, repo_root=REPO)
            self.assertGreater(freed, 6000)
            self.assertGreaterEqual(len(removed), 8)

            # Workspace packages gone.
            self.assertFalse((build / "broscribe-core").exists())
            self.assertFalse((build / "broscribe-app").exists())

            # Native intermediates and paired CMake state files gone.
            self.assertFalse((whisper_hash / "out/build/CMakeFiles").exists())
            self.assertFalse(cmake_cache.exists())
            self.assertFalse(build_ninja.exists())
            self.assertFalse((whisper_hash / "out/build/src/CMakeFiles").exists())
            for p in (sqlite_obj, sqlite_pdb, sqlite_ilk, sqlite_tlog, sqlite_idb):
                self.assertFalse(p.exists())

            # Third-party libraries, build-script binaries, static libs, bindings, and fingerprints kept.
            self.assertTrue(gpui_rlib.exists())
            self.assertTrue(gpui_rmeta.exists())
            self.assertTrue(bs_exec.exists())
            self.assertTrue(kept_build_a.exists())
            self.assertTrue(kept_lib_a.exists())
            self.assertTrue(kept_bindings.exists())
            self.assertTrue((whisper_hash / "run/stdout").exists())
            self.assertTrue((whisper_hash / "fingerprint/run-build-script").exists())
            self.assertTrue(sqlite_lib.exists())

            # Idempotent on second run.
            self.assertEqual([], ci_cache.prune_target_dir_with_stats(target, repo_root=REPO)[0])

    def test_stage_and_unpack_registry_round_trip_and_cold_miss(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cargo_home = root / "cargo-home"
            (cargo_home / "registry/index/index.crates.io-1234").mkdir(parents=True)
            (cargo_home / "registry/index/index.crates.io-1234/serde").write_text("idx", encoding="utf-8")
            (cargo_home / "registry/cache/index.crates.io-1234").mkdir(parents=True)
            (cargo_home / "registry/cache/index.crates.io-1234/serde-1.0.crate").write_bytes(b"crate")
            # Unpacked src/ must NOT be staged.
            (cargo_home / "registry/src/index.crates.io-1234/serde-1.0").mkdir(parents=True)
            (cargo_home / "registry/src/index.crates.io-1234/serde-1.0/lib.rs").write_text("", encoding="utf-8")

            stage = root / ".ci-cargo-registry"
            staged = ci_cache.stage_registry(cargo_home, stage)
            self.assertEqual(["index", "cache"], staged)
            self.assertTrue((stage / "index/index.crates.io-1234/serde").is_file())
            self.assertTrue((stage / "cache/index.crates.io-1234/serde-1.0.crate").is_file())
            self.assertFalse((stage / "src").exists())

            # Unpack into a destination that already has stale index/cache without nesting.
            dest_reg = root / "dest-cargo/registry"
            (dest_reg / "index/stale").mkdir(parents=True)
            unpacked = ci_cache.unpack_registry(stage, dest_registry_dir=dest_reg)
            self.assertEqual(["index", "cache"], unpacked)
            self.assertFalse(stage.exists())
            self.assertTrue((dest_reg / "index/index.crates.io-1234/serde").is_file())
            self.assertFalse((dest_reg / "index/index").exists())
            self.assertFalse((dest_reg / "index/stale").exists())
            self.assertTrue((dest_reg / "cache/index.crates.io-1234/serde-1.0.crate").is_file())

            # Cold cache miss (stage dir absent) is a clean no-op.
            self.assertEqual([], ci_cache.unpack_registry(stage, dest_registry_dir=dest_reg))


if __name__ == "__main__":
    unittest.main()
