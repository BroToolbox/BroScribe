"""Offline checks for CI selection, release eligibility and runner recovery."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import textwrap
import tomllib
import unittest
from unittest.mock import patch

from support import REPO
import ci_plan as ci


BASE, SHA, TREE = "a" * 40, "b" * 40, "c" * 40
SLUG = "example/project"


def run_data(event, sha):
    return {"id": 17, "head_sha": sha, "path": ".github/workflows/ci.yml",
            "event": event, "head_repository": {"full_name": SLUG}, "head_branch": "main",
            "status": "completed", "conclusion": "success"}


def jobs(suffix=""):
    native = {ci.MAC, ci.WINDOWS}
    if suffix:
        native = {f"{platform} ({suite}){suffix}" for platform in ("macOS arm64", "Windows x86-64 MSVC")
                  for suite in ("app", "workspace")}
    states = dict.fromkeys(ci.COMMON | native, "success")
    states[ci.WINDOWS_RELEASE] = "skipped" if suffix else "success"
    return {"total_count": len(states), "jobs": [{"name": k, "conclusion": v} for k, v in states.items()]}


class PlanTests(unittest.TestCase):
    def test_only_known_editorial_paths_can_skip_linux(self):
        for diff, expected in [(b"README.md\0", "docs"), (b"docs/design.md\0README.md\0", "linux"),
                               (b"docs/new.md\0", "full"), (b"Cargo.lock\0README.md\0", "full"),
                               (b"README.md\nother\0", "full"), (b"", "full")]:
            with patch.object(ci, "git", return_value=diff):
                self.assertEqual(expected, ci.plan("pull_request", BASE, SHA, TREE))
                self.assertEqual("full", ci.plan("workflow_dispatch", BASE, SHA, TREE))

    @patch.dict(os.environ, GITHUB_REPOSITORY=SLUG, GITHUB_SERVER_URL="https://example.invalid")
    def test_reuse_needs_exact_squash_pr_head_and_tested_merge_tree(self):
        pr = {"number": 7, "merged_at": "today", "merge_commit_sha": SHA,
              "base": {"ref": "main", "sha": BASE}, "head": {"repo": {"full_name": SLUG}, "sha": "d" * 40}}
        run = run_data("pull_request", pr["head"]["sha"])
        proof = jobs(f" [PR 7 tree {TREE}]")

        def select(diff=b"crates/a/src/lib.rs\0", parent=BASE, day=b"1"):
            with patch.object(ci, "git", side_effect=[diff, parent.encode(), b"1", day]), \
                 patch.object(ci, "api", side_effect=[[pr], {"workflow_runs": [run]}, proof]):
                return ci.plan("push", BASE, SHA, TREE)

        self.assertEqual("reuse", select())
        self.assertEqual("full", select(day=b"86401"))
        self.assertEqual("full", select(parent="f" * 40))
        for path in (b"Cargo.toml", b"crates/a/build.rs", b"crates/broscribe-platform-windows/src/lib.rs",
                     b".github/workflows/ci.yml", b"scripts/ci_plan.py", b"third_party/file"):
            self.assertEqual("full", select(path + b"\0"))
        with patch.dict(run, head_sha=SHA):
            self.assertEqual("full", select())
        with patch.dict(pr, merge_commit_sha=BASE):
            self.assertEqual("full", select())
        with patch.dict(run, event="workflow_dispatch"):
            self.assertEqual("full", select())
        for job in proof["jobs"]:
            if " [PR " in job["name"]:
                with patch.dict(job, conclusion="skipped"):
                    self.assertEqual("full", select())
                with patch.dict(job, name=job["name"].replace(TREE, SHA)):
                    self.assertEqual("full", select())
        proof["jobs"][0]["conclusion"] = "cancelled"
        self.assertEqual("full", select())

    def test_tag_requires_a_whole_main_run_on_the_exact_commit(self):
        run, proof = run_data("push", SHA), jobs()

        def verify():
            with patch.object(ci, "api", side_effect=[{"workflow_runs": [run]}, proof]):
                return ci.verified_run(SLUG, SHA)

        self.assertEqual(17, verify())
        with patch.dict(run, event="workflow_dispatch"):
            self.assertEqual(17, verify())
        for field in ({"event": "pull_request"}, {"head_sha": BASE}, {"head_branch": "feature"}):
            with patch.dict(run, **field):
                self.assertIsNone(verify())
        proof["jobs"][-1]["conclusion"] = "skipped"
        self.assertIsNone(verify())
        proof["jobs"].pop()
        self.assertIsNone(verify())


class NativeTests(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "uses POSIX shell fixtures")
    def test_the_workspace_suite_turns_off_only_the_app_unit_tests_and_only_in_ci(self):
        manifest = "crates/broscribe-app/Cargo.toml"
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name in ("scripts/ci-native-tests.sh", manifest):
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(REPO / name, root / name)
            stub = root / "scripts/build-target.sh"
            stub.write_text('#!/bin/bash\nprintf "%s\\n" "$@" > args\n')
            stub.chmod(0o755)

            def run(actions):
                return subprocess.run(["bash", root / "scripts/ci-native-tests.sh", "triple", "workspace"],
                                      env={**os.environ, "GITHUB_ACTIONS": actions}, capture_output=True).returncode

            before = (root / manifest).read_text(encoding="utf-8")
            self.assertNotEqual(0, run(""))
            self.assertEqual(before, (root / manifest).read_text(encoding="utf-8"))
            self.assertEqual(0, run("true"))
            self.assertEqual("triple test --locked --workspace --no-fail-fast".split(), (root / "args").read_text().split())
            after = tomllib.loads((root / manifest).read_text(encoding="utf-8"))
            self.assertIs(False, after["lib"].pop("test"))
            self.assertEqual(tomllib.loads(before), after)


class RecoveryTests(unittest.TestCase):
    def test_only_retry_a_confirmed_unassigned_runner_once_for_the_current_pr(self):
        workflow = (REPO / ".github/workflows/retry-ci.yml").read_text()
        script = textwrap.dedent(workflow.split("        run: |\n", 1)[1])
        run = {"event": "pull_request", "run_attempt": 1, "conclusion": "failure",
               "head_sha": SHA, "pull_requests": [{"number": 7}]}
        pr = {"state": "open", "head": {"sha": SHA}, "base": {"ref": "main"}}
        job = {"name": ci.MAC, "id": 22, "conclusion": "cancelled", "steps": [],
               "labels": ["macos-15"], "runner_id": 0}
        annotation = {"annotation_level": "failure",
                      "message": "The job was not acquired by Runner of type hosted even after multiple attempts"}

        def posts(*other_jobs, second_annotations=()):
            attempt = [job, {"name": "BroScribe CI", "conclusion": "failure"}, *other_jobs]
            results = {
                "actions/runs/17": run,
                "actions/runs/17/jobs?per_page=100": {"total_count": len(attempt), "jobs": attempt},
                "check-runs/22/annotations": [annotation],
                "check-runs/23/annotations": list(second_annotations),
                "pulls/7": pr,
            }
            sent = []

            def request(cmd):
                _, _, endpoint, *args = cmd
                if args:
                    sent.append((endpoint, args))
                else:
                    return json.dumps(results[endpoint.removeprefix(f"repos/{SLUG}/")])

            with patch.dict(os.environ, GITHUB_REPOSITORY=SLUG, RUN_ID="17"), \
                 patch.object(subprocess, "check_output", request), patch("builtins.print"):
                try:
                    exec(script, {})
                except SystemExit as stop:
                    self.assertEqual(0, stop.code)
            return sent

        for runner_id in (0, None):
            with patch.dict(job, runner_id=runner_id):
                self.assertEqual([(f"repos/{SLUG}/actions/jobs/22/rerun", ["--method", "POST"])], posts())
        second = dict(job, id=23, name="macOS arm64 (workspace)")
        self.assertEqual([(f"repos/{SLUG}/actions/runs/17/rerun-failed-jobs", ["--method", "POST"])],
                         posts(second, second_annotations=[annotation]))
        self.assertEqual([], posts(second))  # Every cancellation needs its own allocation evidence.
        self.assertEqual([], posts(second, {"name": ci.WINDOWS, "conclusion": "failure"},
                                   second_annotations=[annotation]))
        # A Windows test failure alongside an unallocated Mac needs a fix before retrying.
        self.assertEqual([], posts({"name": ci.WINDOWS, "conclusion": "failure"}))
        for obj, change in [(job, {"runner_id": 1}), (job, {"steps": [{}]}), (job, {"conclusion": "failure"}),
                            (annotation, {"message": "cancelled"}), (run, {"run_attempt": 2}),
                            (pr, {"head": {"sha": BASE}}), (pr, {"state": "closed"})]:
            with patch.dict(obj, **change):
                self.assertEqual([], posts())
