"""Tests for small build scripts, run with fake tools in a temporary folder."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from support import REPO, SCRIPTS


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
        for profiles in ("../outside", "release ../outside", "release\n../outside", "../*", "dev", " "):
            with self.subTest(profiles):
                run = self.run_script("compare-release-profiles.sh", "--profiles", profiles,
                                      CARGO_TARGET_DIR=str(self.root))
                self.assertEqual(run.returncode, 2, run.stderr)
                self.assertIn("unknown release profile", run.stderr)
                self.assertTrue(keep.exists())
                self.assertEqual(results.read_text(), "synthetic")

    def test_profile_comparison_never_follows_a_link_out_of_its_folder(self):
        outside = self.root / "outside"
        (outside / "release").mkdir(parents=True)
        for file in (outside / "release/keep", outside / "results.tsv"):
            file.write_text("synthetic")
        comparison = self.root / "profile-comparison"
        for link, target in ((comparison, outside), (comparison / "release", outside / "release"),
                             (comparison / "results.tsv", outside / "results.tsv")):
            with self.subTest(link.name):
                link.parent.mkdir(exist_ok=True)
                link.symlink_to(target)
                run = self.run_script("compare-release-profiles.sh", "--profiles", "release",
                                      CARGO_TARGET_DIR=str(self.root))
                self.assertEqual(run.returncode, 2, run.stderr)
                self.assertIn("symbolic link", run.stderr)
                self.assertTrue((outside / "release/keep").exists())
                self.assertEqual((outside / "results.tsv").read_text(), "synthetic")
                link.unlink()

    def test_profile_comparison_builds_every_line_of_the_list(self):
        self.fake("rustc", 'echo "host: x86_64-unknown-linux-gnu"')
        self.fake("uname", "echo Linux")
        self.fake("cargo", '[ "$1" = --version ] && echo "cargo 1.100.0" && exit\n'
                  '[ "$2 $3" = "--target x86_64-unknown-linux-gnu" ] || exit 1\n'
                  'dir="$CARGO_TARGET_DIR/$3"\n'
                  'while [ "$1" != --profile ]; do shift; done\n'
                  'mkdir -p "$dir/$2" && cd "$dir/$2"\n'
                  'touch broscribe broscribed broscribe-app broscribe-worker broscribe-transcribe '
                  'broscribe-update-runner')
        self.fake("strip", 'while [ $# -gt 2 ]; do shift; done; test -f "$2" && echo 12345 >"$1"')
        run = self.run_script("compare-release-profiles.sh", "--profiles", "release\nrelease-cgu1",
                              CARGO_TARGET_DIR=str(self.root), CARGO_BUILD_TARGET="aarch64-unknown-linux-gnu")
        self.assertEqual(run.returncode, 0, run.stderr)
        rows = (self.root / "profile-comparison/results.tsv").read_text()
        for profile in ("release", "release-cgu1"):
            self.assertIn(f"{profile}\tbytes:broscribed\t1\t6\n", rows)

    def test_profile_comparison_uses_msvc_build_wrapper_and_target_directory(self):
        scripts = self.root / "scripts"
        scripts.mkdir()
        script = shutil.copy2(SCRIPTS / "compare-release-profiles.sh", scripts)
        shutil.copy2(SCRIPTS / "common.sh", scripts)
        self.fake("rustc", 'printf "host: x86_64-pc-windows-msvc\\r\\n"')
        self.fake("uname", "echo MINGW64_NT")
        wrapper = scripts / "build-target.sh"
        wrapper.write_text(
            '#!/bin/sh\n[ "$1 $2 $3 $4 $5" = "x86_64-pc-windows-msvc build --locked --profile release" ] || exit 1\n'
            'dir="$CARGO_TARGET_DIR/$1/$5"\nmkdir -p "$dir" && cd "$dir" || exit 1\n'
            'for bin in broscribe broscribed broscribe-app broscribe-worker broscribe-transcribe '
            'broscribe-update-runner; do echo exe > "$bin.exe"; done\n')
        wrapper.chmod(0o755)
        run = self.run_script(str(script), "--profiles", "release", "--runs", "1",
                              "--", "sh", "-c", 'test -f "$BROSCRIBE_PROFILE_BIN/broscribe.exe"',
                              CARGO_TARGET_DIR=str(self.root))
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("release\tbytes:broscribed\t1\t4\n", (self.root / "profile-comparison/results.tsv").read_text())

    def test_rust_install_retries_and_links_with_rust_lld_only_on_windows(self):
        pin = re.search(r'channel = "(.+)"', (REPO / "rust-toolchain.toml").read_text())[1]
        lld = self.root / "lib/rustlib/x86_64-pc-windows-msvc/bin/rust-lld.exe"
        lld.parent.mkdir(parents=True)
        lld.touch()
        calls, github_env = self.root / "calls", self.root / "github-env"
        # The first download fails.
        self.fake("rustup", f'echo "$@" >>"{calls}"; [ "$(wc -l <"{calls}")" -gt 1 ]')
        self.fake("sleep", "")
        self.fake("cargo", f'echo "cargo {pin} (synthetic)"')
        self.fake("rustc", f'[ "$1" = --print ] && echo "{self.root}" || echo "rustc {pin} (synthetic)"')
        self.fake("cygpath", 'echo "$2"')
        install = f"toolchain install {pin} --profile minimal --component rustfmt --component clippy\n"
        for system in ("Linux", "Windows"):
            calls.write_text("")
            github_env.write_text("")
            run = self.run_script("install-rust.sh", "rustfmt", "clippy", RUST_TOOLCHAIN=pin,
                                  RUNNER_OS=system, GITHUB_ENV=str(github_env))
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(calls.read_text(), install * 2)
            self.assertEqual(github_env.read_text(), "" if system == "Linux" else
                             f"CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER={lld}\n")
        calls.write_text("")
        self.assertNotEqual(self.run_script("install-rust.sh", RUST_TOOLCHAIN="1.0.0").returncode, 0)
        self.assertEqual(calls.read_text(), "")


if __name__ == "__main__":
    unittest.main()
