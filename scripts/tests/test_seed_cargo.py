"""Offline checks for the optional macOS worktree seed."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from support import load_script

seed = load_script("seed-cargo.py")


@unittest.skipUnless(os.name == "posix", "requires file locks")
class WorktreeSeed(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.source = Path(tmp.name).resolve() / "source"
        self.repo = self.source.parent / "fresh"
        self.debug = self.source / "target/debug"
        for root in (self.source, self.repo):
            (root / ".cargo").mkdir(parents=True)
            for name in ("Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml"):
                (root / name).touch()
            (root / "Cargo.lock").write_text(
                '[[package]]\nname = "local"\n'
                f'[[package]]\nname = "wrapper"\nsource = "{seed.CRATES_IO}"\ndependencies = ["local 1.0.0"]\n'
                + "".join(f'[[package]]\nname = "{name}"\nsource = "{seed.CRATES_IO}"\n'
                          for name in ("serde", "sherpa-onnx-sys", "whisper-rs-sys", "transcribe-cpp-sys"))
            )
        for name in ("local", "wrapper", "obsolete", "serde", *seed.LOCAL_NATIVE):
            (self.debug / "build" / name).mkdir(parents=True)
        (self.debug.parent / "CACHEDIR.TAG").write_text("cache")
        (self.debug / ".cargo-build-lock").touch()

    def test_only_portable_registry_builds_reach_the_new_target(self):
        def copy(args, *, check):
            self.assertTrue(check)
            if args[0] == "/usr/bin/tmutil":
                self.assertEqual(args[1], "addexclusion")
                return
            self.assertEqual(args[:2], ["/bin/cp", "-cRp"])
            self.assertEqual(args[2:-1], [self.debug / "build/serde"])
            (args[-1] / "serde").mkdir()

        with patch.object(seed.subprocess, "run", side_effect=copy):
            self.assertEqual(seed.seed(self.source, self.repo), 1)
        self.assertTrue((self.repo / "target/debug/build/serde").is_dir())
        self.assertEqual((self.repo / "target/CACHEDIR.TAG").read_text(), "cache")
        with self.assertRaisesRegex(ValueError, "already exists"):
            seed.seed(self.source, self.repo)

    def test_busy_or_incompatible_source_leaves_no_target(self):
        import fcntl

        with (self.debug / ".cargo-build-lock").open("rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(ValueError, "busy"):
                seed.seed(self.source, self.repo)
        (self.source / "Cargo.lock").write_text("different")
        with self.assertRaisesRegex(ValueError, "Cargo.lock differs"):
            seed.seed(self.source, self.repo)
        self.assertFalse((self.repo / "target").exists())
