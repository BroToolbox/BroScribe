"""Unit tests for scripts/ci-cache.py."""

import tempfile
import unittest
from pathlib import Path

from support import REPO, load_script

ci_cache = load_script("ci-cache.py")


class CiCacheTests(unittest.TestCase):
    def test_should_normalize_vendor_mtimes(self):
        primary = "cargo-v1-Linux-X64-linux-x64-1111aaaa-3333cccc"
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
        lock_fallback = "cargo-v1-Linux-X64-linux-x64-1111aaaa-9999dddd"
        self.assertTrue(ci_cache.should_normalize_vendor_mtimes(primary, lock_fallback))
        # Different base prefix (gpui-pre/sherpa/toolchain changed): MUST NOT normalize.
        base_changed = "cargo-v1-Linux-X64-linux-x64-ffffffff-3333cccc"
        self.assertFalse(ci_cache.should_normalize_vendor_mtimes(primary, base_changed))

    def test_normalize_vendor_mtimes_only_touches_gpui_pre(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gpui_file = root / "third_party/gpui-pre-0.3.12/src/lib.rs"
            gpui_file.parent.mkdir(parents=True)
            gpui_file.write_text("pub fn ok() {}\n", encoding="utf-8")

            other_file = root / "third_party/sherpa-onnx/pins.sh"
            other_file.parent.mkdir(parents=True)
            other_file.write_text("#!/bin/sh\n", encoding="utf-8")
            other_mtime_before = int(other_file.stat().st_mtime)

            touched = ci_cache.normalize_vendor_mtimes(root)
            self.assertEqual(1, touched)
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
            tp_rlib = prof / "deps/libgpui_pre-fedcba9876543210.rlib"
            tp_rlib.write_bytes(b"gpui")
            tp_runtime = prof / "deps/libruntime-fedcba9876543210.rlib"
            tp_runtime.write_bytes(b"thirdparty-runtime")
            tp_fp = prof / ".fingerprint/gpui-pre-fedcba9876543210"
            tp_fp.mkdir()
            tp_build = prof / "build/whisper-rs-sys-fedcba9876543210"
            tp_build.mkdir()

            removed = ci_cache.prune_target_dir(target, repo_root=REPO)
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
            self.assertEqual([], ci_cache.prune_target_dir(target, repo_root=REPO))
            self.assertEqual([], ci_cache.prune_target_dir(Path(tmp) / "missing", repo_root=REPO))


if __name__ == "__main__":
    unittest.main()
