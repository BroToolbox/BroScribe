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
    def _run_with_stubs(self, *args: str) -> tuple[list[list[str]], str]:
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
        self.assertIn(
            'selected_packages="$(cargo tree --locked --depth 0 --workspace)"',
            inner,
        )
        self.assertIn(
            "if grep -E '^broscribe-app v' >/dev/null <<<\"$selected_packages\"; then",
            inner,
        )
        self.assertIn("if true; then", inner)

    def test_package_selector_is_shell_quoted_and_keeps_container_expansion(self):
        calls, inner = self._run_with_stubs("-p", "broscribe-[^a]pp")
        self.assertEqual(len(calls), 1)
        self.assertIn(
            'selected_packages="$(cargo tree --locked --depth 0 -p broscribe-\\[\\^a\\]pp )"',
            inner,
        )
        self.assertIn(
            "if grep -E '^broscribe-app v' >/dev/null <<<\"$selected_packages\"; then",
            inner,
        )
        self.assertIn("if false; then", inner)

    def test_amd64_builds_ubuntu_baseline_before_running_container(self):
        calls, inner = self._run_with_stubs("--amd64", "-p", "broscribe-core")
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0][0], "build")
        self.assertIn("linux/amd64", calls[0])
        self.assertEqual(calls[1][0], "run")
        self.assertIn("linux/amd64", calls[1])
        self.assertIn(
            'selected_packages="$(cargo tree --locked --depth 0 -p broscribe-core )"',
            inner,
        )


if __name__ == "__main__":
    unittest.main()
