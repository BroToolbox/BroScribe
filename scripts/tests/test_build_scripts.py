"""Tests for small build scripts, run with fake tools in a temporary folder."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from support import SCRIPTS


@unittest.skipUnless(os.name == "posix", "POSIX shell scripts")
class BuildScriptTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.fake("cargo", 'echo "cargo 1.100.0"')

    def fake(self, name: str, body: str) -> None:
        tool = self.bin / name
        tool.write_text(f"#!/bin/sh\n{body}\n")
        tool.chmod(0o755)

    def run_script(self, name: str, *args: str, **env: str) -> subprocess.CompletedProcess:
        return subprocess.run([SCRIPTS / name, *args], capture_output=True, text=True,
                              env={**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}", **env})

    def test_profile_comparison_deletes_nothing_for_an_unknown_profile(self):
        keep = self.root / "outside/keep"
        results = self.root / "profile-comparison/results.tsv"
        for file in (keep, results):
            file.parent.mkdir()
            file.write_text("synthetic")
        for profiles in ("../outside", "release ../outside", "../*", "dev", " "):
            with self.subTest(profiles):
                run = self.run_script("compare-release-profiles.sh", "--profiles", profiles,
                                      CARGO_TARGET_DIR=str(self.root))
                self.assertEqual(run.returncode, 2, run.stderr)
                self.assertIn("unknown release profile", run.stderr)
                self.assertTrue(keep.exists())
                self.assertEqual(results.read_text(), "synthetic")


if __name__ == "__main__":
    unittest.main()
