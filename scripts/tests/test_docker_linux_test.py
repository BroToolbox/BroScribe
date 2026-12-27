import json
import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

from support import REPO


SCRIPT = REPO / "scripts" / "docker-linux-test.sh"


def _write_executable(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


@unittest.skipIf(shutil.which("bash") is None or os.name == "nt", "POSIX bash is required")
class DockerLinuxTestScriptTests(unittest.TestCase):
    def _run_with_stubs(self, *args: str, extra_env: dict[str, str] | None = None) -> tuple[list[list[str]], str]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            docker_log = tmp_path / "docker-calls.jsonl"
            cargo_log = tmp_path / "cargo-calls.log"

            _write_executable(
                bin_dir / "docker",
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "with open(os.environ['STUB_DOCKER_LOG'], 'a', encoding='utf-8') as f:\n"
                "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n",
            )
            _write_executable(
                bin_dir / "cargo",
                "#!/usr/bin/env bash\n"
                "echo \"HOST CARGO INVOKED: $*\" >> \"$STUB_CARGO_LOG\"\n"
                "exit 99\n",
            )

            env = dict(os.environ)
            env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
            env["STUB_DOCKER_LOG"] = str(docker_log)
            env["STUB_CARGO_LOG"] = str(cargo_log)
            for key in (
                "BROSCRIBE_LINUX_CARGO_REGISTRY_DIR",
                "BROSCRIBE_LINUX_CARGO_GIT_DIR",
                "BROSCRIBE_LINUX_TARGET_DIR",
            ):
                env.pop(key, None)
            if extra_env:
                env.update(extra_env)

            proc = subprocess.run(
                ["bash", str(SCRIPT), *args],
                cwd=REPO,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"docker-linux-test.sh failed (rc={proc.returncode}):\n"
                f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}",
            )
            self.assertFalse(
                cargo_log.exists(),
                "host cargo must never be invoked while preparing the container script",
            )
            calls = [
                json.loads(line)
                for line in docker_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(calls, "expected at least one docker invocation")
            run_call = calls[-1]
            self.assertEqual(run_call[0], "run")
            self.assertEqual(run_call[-3:-1], ["bash", "-c"])
            inner_script = run_call[-1]

            # Both the container wrapper and its nested USER_EOF script must be valid bash.
            for label, script_body in (
                ("outer container script", inner_script),
                (
                    "inner USER_EOF script",
                    inner_script.split("<<'USER_EOF'\n", 1)[1].rsplit("\nUSER_EOF", 1)[0],
                ),
            ):
                syntax = subprocess.run(
                    ["bash", "-n"],
                    input=script_body,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(
                    syntax.returncode,
                    0,
                    f"rendered {label} failed bash -n:\n{syntax.stderr}",
                )
            return calls, inner_script

    def test_default_workspace_defers_cargo_tree_to_container(self):
        calls, inner = self._run_with_stubs()
        self.assertEqual(len(calls), 1)
        self.assertIn("--platform", calls[0])
        self.assertIn("linux/arm64", calls[0])
        self.assertIn("cargo test --locked --no-fail-fast --workspace\nif true; then\n", inner)
        self.assertIn("-e BROSCRIBE_SHIPPING_STEPS", " ".join(calls[0]))
        shipping = (
            "-p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker -p broscribe-transcribe -p broscribe-update-runner"
        )
        self.assertIn(
            f'  for step in ${{BROSCRIBE_SHIPPING_STEPS:-check}}; do cargo "$step" --locked {shipping}; done\n', inner
        )
        self.assertIn('if true; then scripts/check-shipping-features.sh "aarch64-unknown-linux-gnu"; fi\n', inner)
        # Keep fontconfig link dir mtimes recursively stable across ephemeral containers,
        # clean up background setup processes on failure, and skip unused rustfmt downloads.
        self.assertIn("find \"$dir\" -newermt '@1577836800' -exec touch -h -d '@1577836800' {} +", inner)
        self.assertIn("find -L \"$dir\" -newermt '@1577836800' -exec touch -d '@1577836800' {} + 2>/dev/null || true", inner)
        self.assertIn('RUSTUP_TOOLCHAIN="1.100.0" RUSTUP_AUTO_INSTALL=0', inner)
        self.assertIn("trap cleanup_bg EXIT", inner)

    def test_package_selector_is_shell_quoted_and_keeps_container_expansion(self):
        calls, inner = self._run_with_stubs("-p", "broscribe-[^a]pp")
        self.assertEqual(len(calls), 1)
        self.assertIn("cargo test --locked --no-fail-fast -p broscribe-\\[\\^a\\]pp \nif false; then\n", inner)

    def test_amd64_builds_ubuntu_baseline_before_running_container(self):
        calls, inner = self._run_with_stubs("--amd64", "-p", "broscribe-core")
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0][0], "build")
        self.assertIn("linux/amd64", calls[0])
        self.assertEqual(calls[1][0], "run")
        self.assertIn("linux/amd64", calls[1])
        self.assertIn("cargo test --locked --no-fail-fast -p broscribe-core \n", inner)

    def test_host_cache_env_vars_bind_mount_instead_of_named_volumes(self):
        with tempfile.TemporaryDirectory() as cache_tmp:
            base = Path(cache_tmp)
            reg = base / "registry"
            git = base / "git"
            tgt = base / "target"
            calls, inner = self._run_with_stubs(
                extra_env={
                    "BROSCRIBE_LINUX_CARGO_REGISTRY_DIR": str(reg),
                    "BROSCRIBE_LINUX_CARGO_GIT_DIR": str(git),
                    "BROSCRIBE_LINUX_TARGET_DIR": str(tgt),
                }
            )
            self.assertEqual(len(calls), 1)
            run_args = calls[0]
            self.assertIn(f"{reg}:/usr/local/cargo/registry", run_args)
            self.assertIn(f"{git}:/usr/local/cargo/git", run_args)
            self.assertIn(f"{tgt}:/target", run_args)
            self.assertNotIn("broscribe-linux-cargo:/usr/local/cargo/registry", run_args)
            self.assertNotIn("broscribe-linux-target:/target", run_args)
            self.assertTrue(reg.is_dir())
            self.assertTrue(git.is_dir())
            self.assertTrue(tgt.is_dir())
            self.assertIn(
                'find /target /usr/local/cargo/registry /usr/local/cargo/git ! -uid "$src_uid" -exec chown -h broscribe:broscribe {} +',
                inner,
            )

    def test_relative_host_cache_path_is_rejected(self):
        env = dict(os.environ)
        env["BROSCRIBE_LINUX_TARGET_DIR"] = "relative/target"
        proc = subprocess.run(
            ["bash", str(SCRIPT)],
            cwd=REPO,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(0, proc.returncode)
        self.assertIn("must be an absolute path", proc.stderr)

    def test_shipping_feature_check_rejects_test_features_and_cargo_errors(self):
        def check(cargo_body: str) -> int:
            with tempfile.TemporaryDirectory() as tmp:
                _write_executable(Path(tmp) / "cargo", f"#!/usr/bin/env bash\n{cargo_body}\n")
                return subprocess.run(
                    ["bash", str(REPO / "scripts/check-shipping-features.sh"), "aarch64-unknown-linux-gnu"],
                    env={**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}"},
                    capture_output=True,
                    check=False,
                ).returncode

        self.assertEqual(0, check("""echo '├── broscribe-core feature "default"'"""))
        for feature in ("test-no-fsync", "test-support"):
            self.assertEqual(1, check(f"""echo '├── broscribe-core feature "{feature}"'"""))
        self.assertEqual(101, check("exit 101"))


if __name__ == "__main__":
    unittest.main()
