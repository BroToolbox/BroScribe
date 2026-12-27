"""Unit tests for scripts/check-workflow-actions.py and .github/dependabot.yml."""

import contextlib
import io
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from support import REPO, load_script

checker = load_script("check-workflow-actions.py")


class CheckWorkflowActionsTests(unittest.TestCase):
    def test_repo_workflows_pass(self):
        count, problems = checker.check_repo(REPO)
        self.assertGreaterEqual(count, 4)
        self.assertEqual([], problems)

    def test_accepts_official_tags_subpaths_and_full_shas(self):
        yaml_text = (
            "# Regular comment describing workflow action policy\n"
            "jobs:\n"
            "  build:\n"
            "    steps:\n"
            "      - name: Unbalanced brace { does not break later steps\n"
            "        env:\n"
            "          EXPR: ${{ github.event_name == 'push' && 'ok' || 'no' }}\n"
            "        run: echo ok\n"
            "      - uses: actions/cache/restore@v6\n"
            "      - uses: actions/cache/save@v6.1.0 # pinned tag\n"
            "      - uses: 'actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9' # v7.0.2\n"
            "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333\n"
        )
        self.assertEqual([], checker.check_workflow_text("ok.yml", yaml_text))

    def test_rejects_third_party_local_docker_branch_and_bad_refs(self):
        bad_lines = [
            "uses: Swatinem/rust-cache@v2",
            "uses: dtolnay/rust-toolchain@stable",
            "uses: actions/cache@main",
            "uses: actions/cache@master",
            "uses: actions/cache@v6.1",
            "uses: actions/cache@v6-beta",
            "uses: actions/cache@55cc834",
            "uses: actions/cache@55CC8345863C7CC4C66A329AEC7E433D2D1C52A9",
            "uses: ./local-action",
            "uses: docker://alpine:3.20",
            "uses: actions/cache/../../evil/action@v6",
            "uses: |",
            "uses: 'actions/cache@v6\"",
        ]
        for line in bad_lines:
            with self.subTest(line=line):
                problems = checker.check_workflow_text("bad.yml", f"steps:\n  - {line}\n")
                self.assertTrue(problems, f"expected rejection for: {line}")

    def test_catches_uses_after_multiline_scalars_and_flow_sequences(self):
        cases = [
            (
                "steps:\n"
                "  - name: |\n"
                "      multiline step name\n"
                "    uses: evil/action@v1\n"
            ),
            (
                "steps:\n"
                "  - if: >-\n"
                "      github.event_name == 'push'\n"
                "    uses: evil/action@v1\n"
            ),
            (
                'steps:\n'
                '  - name: "x\n'
                ' y: |\n'
                '    "\n'
                '    uses: evil/action@main\n'
            ),
            "steps: [uses: evil/action@main]\n",
            'steps: [ "uses": evil/action@main ]\n',
            "steps: [run: echo ok, uses: evil/action@main]\n",
        ]
        for text in cases:
            with self.subTest(text=text):
                problems = checker.check_workflow_text("shape.yml", text)
                self.assertTrue(problems, f"expected rejection for:\n{text}")

    def test_rejects_yaml_key_smuggling_and_flow_mappings(self):
        cases = [
            "steps:\n  - ? uses\n    : evil/action@v1\n",
            "steps:\n  - {\n      ? uses\n      : evil/action@v1\n    }\n",
            "steps:\n  - { name: x, ? uses\n    : evil/action@v1 }\n",
            'steps:\n  - { ? "us\\\n    es" : evil/action@v1 }\n',
            "steps:\n  - { *a : evil/action@v1 }\n",
            'steps:\n  - { name: "a\nb # c", uses: evil/action@v1 }\n',
            'steps:\n  - { name: "a\n# b", uses: evil/action@v1 }\n',
            'steps:\n  - { name: "a\nb # c", "\\x75ses": evil/action@v1 }\n',
            "steps:\n  - { env: {\n\u00a0#: x }, uses: evil/action@v1\n  }\n",
            "steps:\n  - &k uses: evil/action@v1\n",
            "steps:\n  - !!str uses: evil/action@v1\n",
            'steps:\n  - "\\x75ses": evil/action@v1\n',
            'steps:\n  - "\\u0075ses": evil/action@v1\n',
            "steps:\n  -\n    {\n      name: ok,\n      uses: evil/action@v1\n    }\n",
            "steps:\n  - {\n      name: ok, uses: evil/action@v1\n    }\n",
            "steps: [{ name: x, uses: evil/action@v1 }]\n",
            'steps: [{ "uses": "evil/action@v1" }]\n',
            "steps: [{ 'uses': 'actions/cache@v6' }]\n",
            "steps:\n  - name: ok\u2028uses: evil/action@v1\n",
            "steps:\n  - name: ok\x85uses: evil/action@v1\n",
        ]
        for text in cases:
            with self.subTest(text=text):
                self.assertTrue(checker.check_workflow_text("smuggle.yml", text))

    def test_scans_composite_actions_and_fails_if_no_workflows(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            count, problems = checker.check_repo(root)
            self.assertEqual(0, count)
            self.assertTrue(problems)

            action = root / ".github/actions/helper/action.yaml"
            action.parent.mkdir(parents=True)
            action.write_text("runs:\n  steps:\n    - uses: actions/cache@v6\n", encoding="utf-8")
            count, problems = checker.check_repo(root)
            self.assertEqual(1, count)
            self.assertIn("no workflow YAML files found", problems[0])

            (root / ".github/workflows").mkdir(parents=True)
            (root / ".github/workflows/ci.yml").write_text(
                "jobs:\n  a:\n    steps:\n      - uses: actions/cache/restore@v6\n",
                encoding="utf-8",
            )
            action.write_text(
                "runs:\n  steps:\n    - uses: third-party/bad@v1\n",
                encoding="utf-8",
            )
            count, problems = checker.check_repo(root)
            self.assertEqual(2, count)
            self.assertEqual(1, len(problems))
            self.assertIn(".github/actions/helper/action.yaml", problems[0])

    def test_workflow_read_error_takes_precedence_over_policy_violations(self):
        with tempfile.TemporaryDirectory() as tmp:
            workflows = Path(tmp) / ".github/workflows"
            workflows.mkdir(parents=True)
            (workflows / "a.yml").touch()
            (workflows / "b.yml").touch()
            with (patch.object(Path, "read_text", side_effect=[PermissionError("denied"), "uses: other/bad@v1"]),
                  contextlib.redirect_stderr(io.StringIO()) as err):
                self.assertEqual(2, checker.main([tmp]))
            self.assertIn("a.yml: unable to read", err.getvalue())
            self.assertIn("b.yml:1: invalid", err.getvalue())

    def test_dependabot_config_tracks_github_actions_with_cooldown(self):
        dependabot = (REPO / ".github/dependabot.yml").read_text(encoding="utf-8")
        self.assertIn("package-ecosystem: github-actions", dependabot)
        self.assertIn("directory: /", dependabot)
        self.assertIn("default-days: 3", dependabot)


if __name__ == "__main__":
    unittest.main()
