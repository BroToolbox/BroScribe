"""Validate the release workflow's pinning and privilege boundaries offline."""

import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path
import unittest
from unittest.mock import patch

from support import REPO, load_script


class ReleaseWorkflow(unittest.TestCase):
    def setUp(self):
        self.workflow = (REPO / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.header, self.jobs = self.workflow.split("\njobs:\n", 1)
        job_parts = re.split(r"^  ([a-z_]+):\n", self.jobs, flags=re.MULTILINE)
        self.jobs = dict(zip(job_parts[1::2], job_parts[2::2], strict=True))

    def test_only_artifact_actions_pinned_by_full_sha(self):
        actions = re.findall(r"(?m)^\s+uses:\s*(\S+)", self.workflow)
        allowed = {"upload-artifact", "download-artifact", "attest-build-provenance", "cache/restore"}
        seen = set()
        for action in actions:
            match = re.fullmatch(r"actions/([a-z-]+(?:/[a-z-]+)?)@[0-9a-f]{40}", action)
            self.assertIsNotNone(match, f"unpinned or non-GitHub action: {action}")
            self.assertIn(match.group(1), allowed)
            seen.add(match.group(1))
        self.assertEqual(allowed, seen)
        # Only the read-only, secret-free `verify` job may restore CI caches (never save).
        self.assertNotIn("actions/cache/save", self.workflow)
        for job_name, body in self.jobs.items():
            if job_name == "verify":
                self.assertIn("actions/cache/restore@", body)
            else:
                self.assertNotIn("actions/cache", body, f"cache action must stay out of {job_name}")
        ci_restore = re.search(r"actions/cache/restore@([0-9a-f]{40})",
                               (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")).group(1)
        for pin in re.findall(r"actions/cache/restore@([0-9a-f]{40})", self.jobs["verify"]):
            self.assertEqual(ci_restore, pin)
        # strategy.matrix is expanded before a runner is allocated, so runner/env/secrets
        # contexts are rejected by GitHub Actions at workflow parse time.
        invalid_strategy_ctx = re.compile(r"(?s)\$\{\{(?:(?!\}\}).)*\b(?:runner|env|secrets)\.")
        self.assertRegex("${{ format('{0}/bs', runner.temp) }}", invalid_strategy_ctx)
        for wf_path in sorted((REPO / ".github/workflows").glob("*.yml")):
            wf_text = wf_path.read_text(encoding="utf-8")
            for match in re.finditer(r"(?m)^    strategy:\n((?:      [^\n]*\n|\n)*)", wf_text):
                block = match.group(1)
                self.assertNotRegex(
                    block,
                    invalid_strategy_ctx,
                    f"invalid context in strategy block of {wf_path.name}",
                )
        self.assertIn('RUST_TOOLCHAIN: "1.100.0"', self.header)
        for job in ("build", "verify", "draft", "publish_nightly"):
            self.assertIn("          scripts/install-rust.sh", self.jobs[job])
        self.assertIn('command -v gh >/dev/null 2>&1 ||', self.jobs["preflight"])
        self.assertNotIn("private-signer-linux-x86_64", self.workflow)
        self.assertIn("name: release-symbols-${{ matrix.platform }}", self.jobs["build"])
        self.assertIn("if-no-files-found: error", self.jobs["build"].split("Upload workflow debug symbols", 1)[1].split("Upload workflow SPDX SBOM", 1)[0])
        self.assertIn('fetch.sh --target "$SHERPA_TARGET"', self.jobs["build"])
        self.assertIn('fetch.sh --target "$SHERPA_TARGET"', self.jobs["verify"])
        self.assertIn('--locked --workspace --all-targets -- -D warnings', self.jobs["verify"])
        expected_runners = {"macos-15", "ubuntu-24.04", "ubuntu-24.04-arm", "windows-2025"}
        self.assertEqual(expected_runners, set(re.findall(r"(?m)^\s+runner:\s*(\S+)", self.jobs["build"])))
        self.assertEqual(expected_runners, set(re.findall(r"(?m)^\s+runner:\s*(\S+)", self.jobs["verify"])))

    def test_build_is_read_only_and_publishing_is_tag_only_and_draft(self):
        self.assertIn("permissions: {}", self.header)
        self.assertIn("tags: ['v*']", self.header)
        self.assertIn("workflow_dispatch:", self.header)
        self.assertEqual(["draft", "publish_nightly"], [name for name, body in self.jobs.items() if "contents: write" in body])
        self.assertIn("contents: read", self.jobs["prepare_plan"])
        self.assertIn("contents: read", self.jobs["prepare_pr"])
        self.assertIn("contents: read", self.jobs["preflight"])
        self.assertIn("contents: read", self.jobs["build"])
        self.assertIn("contents: read", self.jobs["verify"])
        self.assertNotIn("secrets.", self.jobs["prepare_plan"])
        self.assertIn("environment: release-automation", self.jobs["prepare_pr"])
        self.assertIn("needs: prepare_plan", self.jobs["prepare_pr"])
        self.assertIn("needs: preflight", self.jobs["build"])
        self.assertIn("needs: preflight", self.jobs["verify"])
        self.assertIn("if: github.event_name == 'push' && github.ref_type == 'tag' && startsWith(github.ref_name, 'v')", self.jobs["draft"])
        self.assertIn("needs: [preflight, build, verify]", self.jobs["draft"])
        self.assertIn("runs-on: ubuntu-24.04", self.jobs["draft"])
        self.assertIn("timeout-minutes: 20", self.jobs["draft"])
        self.assertIn("environment: update-signing", self.jobs["draft"])
        self.assertIn("'release-signing'", self.jobs["build"])
        self.assertIn("--verify-tag --draft", self.jobs["draft"])
        self.assertNotIn("secrets.", self.jobs["preflight"])
        self.assertNotIn("secrets.", self.jobs["verify"])
        self.assertNotIn("secrets.UPDATE_SIGNING_KEY", self.jobs["build"])
        self.assertEqual(re.findall(r"secrets\.([A-Z_]+)", self.jobs["draft"]), ["UPDATE_SIGNING_KEY"])

        nightly = self.jobs["publish_nightly"]
        self.assertIn(
            "if: github.event_name == 'workflow_dispatch' && inputs.channel == 'nightly' && "
            "github.repository == 'BroToolbox/BroScribe' && "
            "github.ref == format('refs/heads/{0}', github.event.repository.default_branch)",
            nightly,
        )
        self.assertIn("needs: [preflight, build, verify]", nightly)
        self.assertIn("environment: update-signing", nightly)
        self.assertEqual(re.findall(r"secrets\.([A-Z_]+)", nightly), ["UPDATE_SIGNING_KEY"])
        self.assertIn("--channel nightly", nightly)
        self.assertIn("--prerelease", nightly)
        self.assertIn("Refusing to publish nightly without a notarized macOS package", nightly)
        self.assertIn("UPDATE_SIGNING_KEY is required to publish the nightly pre-release.", nightly)
        self.assertIn("Refusing to move nightly backwards", nightly)
        self.assertIn("Refusing stale nightly publish:", nightly)
        self.assertIn("Refusing to modify a draft release tagged nightly", nightly)
        self.assertIn("Refusing to modify a non-prerelease release tagged nightly.", nightly)
        # Validate release state before moving the rolling nightly tag or mutating assets.
        self.assertLess(
            nightly.index("lookup_nightly_release \"$existing_json\" \"$existing_err\""),
            nightly.index("push_nightly_tag"),
        )
        # Upload missing/changed package assets before replacing broscribe-update.json and deleting stale assets.
        self.assertIn("Refusing to clobber live-referenced nightly package", nightly)
        self.assertIn("Failed to verify restoration of previous live broscribe-update.json", nightly)
        self.assertIn("verify-manifest --envelope-stdin --allow-expired", nightly)
        self.assertIn("live_envelope_matches", nightly)
        self.assertLess(
            nightly.index('gh release upload nightly "${assets_to_upload[@]}" --clobber'),
            nightly.index('gh release upload nightly "$RUNNER_TEMP/broscribe-update.json" --clobber'),
        )

        # Exercise the embedded nightly asset-selector directly against an artifacts[] envelope fixture.
        selector_block = nightly.split('"$existing_json" "$prev_envelope" "${package_assets[@]}" > "$RUNNER_TEMP/assets-to-upload.txt" <<\'PY\'\n', 1)[1]
        selector_py = textwrap.dedent(selector_block.split("\n          PY", 1)[0])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            same_pkg = root / "BroScribe-0.5.0-300000010-macos-arm64.zip"
            same_pkg.write_bytes(b"same-bytes")
            new_pkg = root / "BroScribe-0.5.0-300000010-windows-x64.zip"
            new_pkg.write_bytes(b"new-bytes")
            same_digest = "sha256:" + hashlib.sha256(b"same-bytes").hexdigest()
            env_path = root / "prev-env.json"
            manifest_str = json.dumps({
                "artifacts": [
                    {"url": f"https://github.com/BroToolbox/BroScribe/releases/download/nightly/{same_pkg.name}"},
                ]
            })
            env_path.write_text(json.dumps({"manifest": manifest_str}), encoding="utf-8")
            existing_path = root / "existing.json"
            existing_path.write_text(
                json.dumps({"assets": [{"name": same_pkg.name, "digest": same_digest}]}),
                encoding="utf-8",
            )
            ok = subprocess.run(
                [sys.executable, "-c", selector_py, str(existing_path), str(env_path), str(same_pkg), str(new_pkg)],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertEqual(ok.stdout.strip().splitlines(), [str(new_pkg)])

            # Mutate the local package so its digest differs from the live-referenced asset: must refuse.
            same_pkg.write_bytes(b"rebuilt-different-bytes")
            blocked = subprocess.run(
                [sys.executable, "-c", selector_py, str(existing_path), str(env_path), str(same_pkg)],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertNotEqual(blocked.returncode, 0)
            self.assertIn("Refusing to clobber live-referenced nightly package", blocked.stderr)
        self.assertLess(
            nightly.index('gh release upload nightly "$RUNNER_TEMP/broscribe-update.json" --clobber'),
            nightly.index('gh release delete-asset nightly "$stale" --yes'),
        )

    def test_draft_signs_and_verifies_only_after_all_packaged_builds(self):
        draft = self.jobs["draft"]
        preparation, signing = draft.split("      - name: Sign and verify the update envelope", 1)
        signing, publication = signing.split("      - name: Stage draft for owner review", 1)
        self.assertIn("actions/download-artifact@", preparation)
        self.assertIn("pattern: macos-arm64-*", preparation)
        self.assertIn("pattern: linux-*", preparation)
        self.assertIn("pattern: windows-x64-*", preparation)
        self.assertIn("cargo build --locked --release -p broscribe-updates --bin broscribe-update-sign", preparation)
        self.assertIn("--packages artifacts", preparation)
        self.assertIn("--expected-commit \"$GITHUB_SHA\"", preparation)
        self.assertIn("--release-notes-dir \"release-notes/$RELEASE_VERSION\"", preparation)
        self.assertIn("load_localized_release_notes", self.jobs["preflight"])
        self.assertIn("--release-notes-file \"$RUNNER_TEMP/nightly-notes.md\"", self.jobs["publish_nightly"])
        self.assertIn("umask 077", signing)
        self.assertIn('UPDATE_SIGNING_KEY is absent', signing)
        self.assertIn('rm -f -- "$work/seed"', signing)
        self.assertIn('update sign-manifest --key-file "$work/seed"', signing)
        self.assertIn('update verify-manifest --envelope-stdin', signing)
        self.assertIn("actions/attest-build-provenance@", signing)
        self.assertLess(signing.index("verify-manifest"), signing.index("broscribe-update.json"))
        # Both gates name the exact asset set instead of counting files.
        gate = 'python3 scripts/release-metadata.py assets --tag "$GITHUB_REF_NAME"'
        self.assertIn(gate + ' "${assets[@]}"', preparation)
        self.assertIn(gate + ' ${envelope[@]+"${envelope[@]}"} "${assets[@]}"', publication)
        self.assertIn('envelope=(--envelope)', publication)
        self.assertIn("gh release delete-asset", publication)
        self.assertIn("require_draft_state", publication)
        self.assertIn('scripts/release-assets.py verify "$RUNNER_TEMP/staged-assets.json" "$GITHUB_REF_NAME"', publication)
        self.assertIn('scripts/release-assets.py verify "$RUNNER_TEMP/published-nightly-assets.json" nightly',
                      self.jobs["publish_nightly"])
        self.assertNotRegex(draft, r"#assets\[@\]\}\" == \"?1[0-9]")
        self.assertIn('assets+=("$RUNNER_TEMP/broscribe-update.json")', publication)
        self.assertLess(publication.index("release-metadata.py assets"), publication.index("gh release create"))

    def test_update_signing_key_accepts_wrapped_base64_and_rejects_invalid_characters(self):
        signing = self.jobs["draft"].split("      - name: Sign and verify the update envelope", 1)[1]
        python = textwrap.dedent(signing.split("<<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        seed = bytes(range(32))
        encoded = base64.b64encode(seed).decode()
        with tempfile.TemporaryDirectory() as work:
            output = Path(work) / "seed"
            run = lambda key: subprocess.run(
                [sys.executable, "-c", python, str(output)],
                env={**os.environ, "UPDATE_SIGNING_KEY": key}, capture_output=True,
            )
            result = run(f" \t{encoded[:17]}\r\n{encoded[17:]}\n")
            self.assertEqual(0, result.returncode, result.stderr)
            self.assertEqual(seed, output.read_bytes())
            output.unlink()
            self.assertNotEqual(0, run(f"!{encoded}").returncode)
            self.assertFalse(output.exists())

    def test_refresh_targets_published_assets_and_only_uploads_after_verification(self):
        refresh = (REPO / ".github/workflows/refresh-update.yml").read_text(encoding="utf-8")
        self.assertIn("workflow_dispatch:", refresh)
        self.assertRegex(refresh, r"cron: '[^']+ 1 \* \*'")
        self.assertIn("permissions: {}", refresh)
        self.assertEqual(1, refresh.count("contents: write"))
        self.assertNotIn("uses:", refresh)
        self.assertIn('git fetch --quiet --no-tags --depth=1 origin "${GITHUB_SHA}"', refresh)
        self.assertIn('RUSTUP_AUTO_INSTALL: "0"', refresh)
        self.assertIn('CARGO_INCREMENTAL: "0"', refresh)
        self.assertIn('PYTHONUTF8: "1"', refresh)
        self.assertIn('run: scripts/install-rust.sh\n', refresh)
        self.assertIn('timeout-minutes:', refresh)
        self.assertIn(
            "    if: github.repository == 'BroToolbox/BroScribe' && "
            "(github.event_name == 'schedule' || github.ref == format('refs/heads/{0}', github.event.repository.default_branch))\n",
            refresh,
        )
        self.assertIn("gh api \"repos/$GH_REPO/releases/latest\"", refresh)
        self.assertIn("scripts/refresh-update.py", refresh)
        self.assertIn("verify-macos-artifact.py", refresh)
        self.assertIn("UPDATE_SIGNING_KEY is required", refresh)
        self.assertIn("github.event_name == 'workflow_dispatch' && inputs.allow_missing_baseline", refresh)
        self.assertLess(refresh.index("Build a signing CLI"), refresh.index("Authenticate the baseline"))
        self.assertIn("umask 077", refresh)
        self.assertLess(refresh.index('rm -f -- "$work/seed"'), refresh.index("update verify-manifest"))
        self.assertLess(refresh.index("update verify-manifest"), refresh.index('--publish "'))
        self.assertLess(refresh.index("latest release or its assets changed"), refresh.index('--publish "'))

    def test_unsigned_fallback_and_temporary_notary_keychain(self):
        build = self.jobs["build"]
        self.assertIn('BROSCRIBE_SIGN_IDENTITY=- scripts/sign-macos.sh', build)
        self.assertIn('scripts/package-macos-preview.py', build)
        self.assertIn("status=adhoc", build)
        self.assertIn("status=unsigned", build)
        self.assertIn('security delete-keychain "$keychain"', build)
        self.assertIn('BROSCRIBE_NOTARY_KEYCHAIN="$keychain" scripts/notarize-macos.sh', build)
        notary = (REPO / "scripts/notarize-macos.sh").read_text(encoding="utf-8")
        common = (REPO / "scripts/common.sh").read_text(encoding="utf-8")
        self.assertIn('notary_auth+=(--keychain "$BROSCRIBE_NOTARY_KEYCHAIN")', notary)
        self.assertIn('notarize_and_log ', notary)
        self.assertIn('"${notary_auth[@]}"', notary)
        for command in ("submit", "log"):
            self.assertRegex(common, rf'notarytool {command} [^\n]+ "\$\{{notary_auth\[@\]\}}"')

    def test_macos_compiles_before_exposing_signing_credentials(self):
        build = self.jobs["build"]
        unsigned, signing = build.split("      - name: Sign, optionally notarize, and verify macOS", 1)
        self.assertIn("scripts/bundle-macos.sh --build-unsigned", unsigned)
        self.assertNotRegex(unsigned, r"secrets\.(MACOS|NOTARY)_")
        self.assertNotIn("scripts/bundle-macos.sh", signing)
        self.assertIn('BROSCRIBE_SIGN_IDENTITY="$MACOS_SIGN_IDENTITY"', signing)
        self.assertIn('scripts/sign-macos.sh', signing)
        self.assertLess(signing.index("security import"), signing.index("scripts/notarize-macos.sh"))

    def test_ci_workflow_invariants_and_merge_gate(self):
        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        actions = re.findall(r"(?m)^\s+uses:\s*(\S+)", ci)
        # Restore/save use the same immutable official release.
        pins = set()
        for action in actions:
            match = re.fullmatch(r"actions/cache/(?:restore|save)@([0-9a-f]{40})", action)
            self.assertIsNotNone(match, f"unexpected CI action: {action}")
            pins.add(match.group(1))
        self.assertEqual(1, len(pins))
        self.assertEqual(
            1,
            ci.count(
                "      - name: Save shared Cargo registry cache (main push only)\n"
                "        if: github.event_name == 'push' && github.ref == 'refs/heads/main' && steps.registry-cache.outputs.cache-hit != 'true' && steps.populate-registry-cache.outcome == 'success'\n"
                "        continue-on-error: true\n"
            ),
        )
        self.assertEqual(
            4,
            ci.count(
                "      - name: Save Cargo cache (main push only)\n"
                "        if: github.event_name == 'push' && github.ref == 'refs/heads/main' && steps.cargo-cache.outputs.cache-hit != 'true'\n"
            ),
        )
        # Shared cross-OS registry cache: 1 lookup-only restore + 1 save in supply-chain + 4 job restores.
        self.assertEqual(3, ci.count("enableCrossOsArchive: true"))
        self.assertEqual(1, ci.count("with: &registry_cache"))
        self.assertEqual(3, ci.count("with: *registry_cache"))
        self.assertIn("key: cargo-registry-v2-${{ hashFiles('Cargo.lock') }}", ci)
        self.assertIn("cargo-v2-", ci)
        self.assertNotIn("cargo-v1-", ci)
        # Per-job target caches must not duplicate ~/.cargo/registry or ~/.cargo/git.
        self.assertNotIn("~/.cargo/registry/index", ci)
        self.assertNotIn("~/.cargo/registry/cache", ci)
        self.assertNotIn("~/.cargo/git", ci)
        self.assertIn("third_party/sherpa-onnx/SHA256SUMS", ci)
        self.assertIn("**/Cargo.toml", ci)
        self.assertIn("scripts/docker-linux-test.sh", ci)
        self.assertNotIn("paths-ignore:", ci)
        self.assertIn("permissions: {}", ci)
        self.assertIn("PYTHONUTF8: \"1\"", ci)
        self.assertIn("python3 scripts/check-repo-hygiene.py", ci)
        self.assertIn("python3 scripts/check-workflow-actions.py", ci)
        self.assertIn("shellcheck -x -P SCRIPTDIR", ci)
        self.assertIn("name: BroScribe CI", ci)
        self.assertIn("needs: [plan, supply-chain, macos, linux, windows, windows-release]", ci)
        self.assertEqual(5, ci.count("    needs: plan\n"))
        self.assertIn("if: github.event_name != 'pull_request' && needs.plan.outputs.plan == 'full'", ci)
        self.assertIn("if: needs.plan.outputs.plan != 'docs'", ci)
        self.assertEqual(2, ci.count("    if: needs.plan.outputs.plan == 'full'\n"))
        for target, lanes in (("aarch64-apple-darwin", 1), ("x86_64-pc-windows-msvc", 2)):
            self.assertEqual(lanes, ci.count(f"run: scripts/check-shipping-features.sh {target}\n"))
        self.assertIn('scripts/check-shipping-features.sh "$RELEASE_TARGET"\n', self.jobs["verify"])
        # Every lane compiles the shipping packages with the features they ship with.
        # On pull requests Linux arm64 also links them; the other lanes link
        # broscribe-app only through `cargo test`, which builds a package's binaries
        # for its integration tests.
        docker_script = (REPO / "scripts/docker-linux-test.sh").read_text(encoding="utf-8")
        shipping = re.search(r'(?m)^shipping="(.+)"$', docker_script).group(1)
        for target in ("aarch64-apple-darwin", "x86_64-pc-windows-msvc"):
            self.assertIn(f"scripts/build-target.sh {target} check --locked {shipping}\n", ci)
        self.assertTrue(list((REPO / "crates/broscribe-app/tests").glob("*.rs")))
        self.assertIn(
            "        if: github.event_name != 'pull_request'\n"
            "        run: scripts/build-target.sh aarch64-apple-darwin build --locked -p broscribe-app --bin broscribe-app\n",
            ci,
        )
        self.assertIn(
            "BROSCRIBE_SHIPPING_STEPS: ${{ matrix.arch == 'arm64' && 'build' || "
            "github.event_name != 'pull_request' && 'check build' || 'check' }}\n",
            ci,
        )
        self.assertIn("APT::Update::Error-Mode=any", docker_script)

        # Exercise the merge-gate Python snippet directly across PR, push, and failure states.
        gate_section = ci.split("\n  merge-gate:\n", 1)[1]
        gate_py = textwrap.dedent(gate_section.split("<<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        def passes(event, selected, **overrides):
            results = {"plan": "success", "supply-chain": "success", "macos": "success", "linux": "success",
                       "windows": "success", "windows-release": "skipped" if event == "pull_request" else "success"}
            needs = {k: {"result": v} for k, v in (results | overrides).items()}
            needs["plan"]["outputs"] = {"plan": selected}
            return subprocess.run(
                [sys.executable, "-c", gate_py],
                env={**os.environ, "EVENT_NAME": event, "NEEDS_JSON": json.dumps(needs)},
                capture_output=True,
            ).returncode == 0

        native_skips = {"macos": "skipped", "windows": "skipped", "windows-release": "skipped"}
        for event in ("pull_request", "push", "workflow_dispatch"):
            self.assertTrue(passes(event, "full"))
            self.assertFalse(passes(event, "full", macos="skipped"))
            self.assertFalse(passes(event, "full", windows="cancelled"))
            self.assertFalse(passes(event, "full", **{"windows-release": "failure"}))
            self.assertFalse(passes(event, "", **native_skips))
            self.assertEqual(event == "push", passes(event, "reuse", **native_skips))
            self.assertEqual(event != "workflow_dispatch", passes(event, "linux", **native_skips))
            self.assertEqual(event != "workflow_dispatch", passes(event, "docs", linux="skipped", **native_skips))
        self.assertFalse(passes("push", "full", **{"windows-release": "skipped"}))
        self.assertFalse(passes("push", "reuse", linux="skipped", **native_skips))
        self.assertFalse(passes("pull_request", "docs", linux="skipped", **native_skips, **{"supply-chain": "failure"}))
        # Builds no longer wait for the script tests and formatting, so the gate must.
        self.assertFalse(passes("pull_request", "full", **{"supply-chain": "failure"}))
        self.assertFalse(passes("pull_request", "full", plan="failure"))
        planner = ci.split("\n  plan:\n", 1)[1].split("\n  supply-chain:\n", 1)[0]
        self.assertIn("\n          python3 scripts/check-publish-age.py Cargo.lock\n", planner)
        self.assertIn("\n        run: python3 scripts/check-workflow-actions.py\n", planner)

    @unittest.skipUnless(os.name == "posix", "uses executable shell stubs")
    def test_preflight_runs_all_checks_and_propagates_each_failure(self):
        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        for job in (ci.split("\n  supply-chain:\n")[1].split("\n  macos:\n")[0], self.jobs["preflight"]):
            self.assertIn("run: scripts/ci-preflight.sh", job)
        self.assertIn("\n        run: python3 scripts/check-publish-age.py Cargo.lock\n", self.jobs["preflight"])

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tests = root / "scripts/tests"
            tests.mkdir(parents=True)
            script = root / "scripts/ci-preflight.sh"
            script.write_bytes((REPO / "scripts/ci-preflight.sh").read_bytes())
            source = REPO / "scripts/tests"
            expected = {str(p.relative_to(source)) for p in source.rglob("test*.py")}
            for name in expected:
                (tests / name).parent.mkdir(exist_ok=True, parents=True)
                (tests / name).touch()
            for tool in ("python3", "scripts/install-rust.sh", "cargo"):
                stub = root / tool
                stub.write_text('#!/bin/sh\nif [ "$1" = -c ]; then exec "$PYTHON" "$@"; fi\n'
                                'echo "$*" >> "$LOG"\n[ "$*" != "$FAIL" ]\n')
                stub.chmod(0o755)
            log = root / "called"
            commands = {"rustfmt", "fmt --all --check"}
            commands.update(f"-m unittest {name}" for name in expected)
            for fail in ("", "rustfmt", "fmt --all --check", "-m unittest test_release_workflow.py"):
                log.write_text("")
                env = dict(os.environ, PATH=f"{root}{os.pathsep}{os.environ['PATH']}", LOG=str(log), FAIL=fail,
                           PYTHON=sys.executable)
                result = subprocess.run(["bash", str(script)], env=env, capture_output=True)
                self.assertEqual(result.returncode == 0, not fail, result.stderr)
                skipped = {"fmt --all --check"} if fail == "rustfmt" else set()
                self.assertCountEqual(log.read_text().splitlines(), commands - skipped)

    def test_refresh_uses_minimal_update_signer_and_protected_environment(self):
        refresh = (REPO / ".github/workflows/refresh-update.yml").read_text(encoding="utf-8")
        self.assertIn("environment: update-signing", refresh)
        self.assertIn("scripts/check-publish-age.py Cargo.lock", refresh)
        self.assertIn("-p broscribe-updates --bin broscribe-update-sign", refresh)
        self.assertNotIn("third_party/sherpa-onnx/fetch.sh", refresh)
        self.assertIn("--retries 3", refresh)

    def test_only_macos_secret_setup_uses_a_private_umask(self):
        signing = self.jobs["build"].split("      - name: Sign, optionally notarize, and verify macOS", 1)[1]
        signing = signing.split("      - name:", 1)[0]
        public_preview, secrets, public_release = re.split(r"(?m)^ +umask (?:077|022)\n", signing)[1:]
        self.assertIn("scripts/package-macos-preview.py", public_preview)
        self.assertIn("security create-keychain", secrets)
        self.assertIn('work / filename', secrets)
        self.assertNotIn("scripts/sign-macos.sh", secrets)
        self.assertIn("scripts/sign-macos.sh", public_release)
        self.assertIn("scripts/notarize-macos.sh", public_release)

    def test_ci_windows_uses_the_release_msvc_setup_and_prioritizes_the_linker(self):
        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8").split("\n  windows:\n", 1)[1]
        win_dev, win_rel = ci.split("\n  windows-release:\n", 1)
        only_windows = "        if: runner.os == 'Windows'\n"
        for job, condition in ((win_dev, ""), (win_rel, ""),
                               (self.jobs["build"], only_windows), (self.jobs["verify"], only_windows)):
            self.assertIn("      - name: Native Windows prerequisites\n" + condition
                          + "        shell: pwsh\n        run: ./scripts/windows-msvc-env.ps1\n", job)
            self.assertIn("scripts/install-rust.sh", job)
        self.assertIn("'CMAKE_GENERATOR=Ninja'", (REPO / "scripts/windows-msvc-env.ps1").read_text(encoding="utf-8"))
        dev_builds = re.findall(r'msvc_bin="\$\(cygpath -u "\$BROSCRIBE_MSVC_BIN"\)"\n'
                                r' +export PATH="\$msvc_bin:\$PATH"\n'
                                r' +scripts/build-target.sh x86_64-pc-windows-msvc (\w+)', win_dev)
        rel_builds = re.findall(r'msvc_bin="\$\(cygpath -u "\$BROSCRIBE_MSVC_BIN"\)"\n'
                                r' +export PATH="\$msvc_bin:\$PATH"\n'
                                r' +scripts/build-target.sh x86_64-pc-windows-msvc (\w+)', win_rel)
        # Dev lane: Clippy, tests (with examples), and the shipping package check.
        # Release lane: the shipped libraries and executables only.
        self.assertEqual(dev_builds, ["clippy", "test", "check"])
        self.assertEqual(rel_builds, ["build"])
        self.assertIn("x86_64-pc-windows-msvc build --locked --workspace --release\n", win_rel)
        self.assertNotIn("CARGO_BUILD_JOBS", ci.split("\n  merge-gate:\n", 1)[0])

    def test_ci_dev_debug_zero_stays_scoped_to_ci(self):
        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        parts = re.split(r"^  ([a-z-]+):\n", ci.split("\njobs:\n", 1)[1], flags=re.MULTILINE)
        jobs = dict(zip(parts[1::2], parts[2::2], strict=True))
        for name in ("macos", "linux", "windows"):
            self.assertRegex(jobs[name], r'(?m)^\s+CARGO_PROFILE_DEV_DEBUG: "0"$')
        self.assertRegex(self.jobs["verify"], r"(?m)^\s+CARGO_PROFILE_DEV_DEBUG: line-tables-only$")

    def test_windows_timestamp_is_optional_and_a_missing_requested_timestamp_fails(self):
        signing = self.jobs["build"].split("        id: windows_sign", 1)[1].split("      - name:", 1)[0]
        self.assertIn("WINDOWS_TIMESTAMP_SERVER: ${{ vars.WINDOWS_TIMESTAMP_SERVER }}", signing)
        self.assertIn("$status = 'authenticode-untimestamped'", signing)
        self.assertIn("if ($env:WINDOWS_TIMESTAMP_SERVER)", signing)
        self.assertIn("$timestamp.TimestampServer = $env:WINDOWS_TIMESTAMP_SERVER", signing)
        self.assertIn("Set-AuthenticodeSignature -FilePath $path -Certificate $certificate -HashAlgorithm SHA256 @timestamp",
                      signing)
        self.assertIn("$timestamp.Count -and !$signed.TimeStamperCertificate", signing)

    @unittest.skipUnless(os.name == "posix", "requires POSIX bash")
    def test_draft_staging_handles_lost_delete_response_double_fault_create_and_digest_retry(self):
        stage_section = self.jobs["draft"].split("      - name: Stage draft for owner review", 1)[1]
        script = textwrap.dedent(stage_section.split("run: |\n", 1)[1])

        def run_scenario(state: dict) -> tuple[int, str, dict]:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                runner_temp = root / "temp"
                runner_temp.mkdir()
                (runner_temp / "changelog-notes.md").write_text("- Synthetic release note\n", encoding="utf-8")
                (runner_temp / "broscribe-update.json").write_text('{"signed":true}\n', encoding="utf-8")
                # Build exact 12-asset adhoc layout matching release-metadata.py assets gate.
                folders = {
                    "macos-arm64-adhoc": [
                        "BroScribe-1.2.3-42-macos-arm64-adhoc.zip",
                        "BroScribe-1.2.3-42-macos-arm64-adhoc.zip.sha256",
                        "BroScribe-1.2.3-42-macos-arm64-adhoc.provenance.json",
                    ],
                    "linux-x86_64": [
                        "BroScribe-1.2.3-42-linux-x86_64.tar.gz",
                        "BroScribe-1.2.3-42-linux-x86_64.tar.gz.sha256",
                        "BroScribe-1.2.3-42-linux-x86_64.provenance.json",
                    ],
                    "linux-aarch64": [
                        "BroScribe-1.2.3-42-linux-aarch64.tar.gz",
                        "BroScribe-1.2.3-42-linux-aarch64.tar.gz.sha256",
                        "BroScribe-1.2.3-42-linux-aarch64.provenance.json",
                    ],
                    "windows-x64-unsigned": [
                        "BroScribe-1.2.3-42-windows-x64.zip",
                        "BroScribe-1.2.3-42-windows-x64.zip.sha256",
                        "BroScribe-1.2.3-42-windows-x64.provenance.json",
                    ],
                }
                for folder, names in folders.items():
                    (root / "artifacts" / folder).mkdir(parents=True)
                    for name in names:
                        (root / "artifacts" / folder / name).write_text(f"payload:{name}\n", encoding="utf-8")
                (root / "scripts").symlink_to(REPO / "scripts")
                state_file = root / "state.json"
                state_file.write_text(json.dumps(state), encoding="utf-8")
                bin_dir = root / "bin"
                bin_dir.mkdir()
                (bin_dir / "sleep").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                (bin_dir / "sleep").chmod(0o755)
                # The digest fallback retries inside Python, beyond the shell
                # sleep stub. Record that backoff in the synthetic child only.
                (bin_dir / "sitecustomize.py").write_text(
                    'import sys, time\ntime.sleep = lambda seconds: print(f"retry delay {seconds}s", file=sys.stderr)\n',
                    encoding="utf-8",
                )
                (bin_dir / "gh").write_text(
                    f"#!{sys.executable}\n"
                    "import base64, hashlib, json, os, sys\n"
                    "from pathlib import Path\n"
                    "sf = Path(os.environ['STUB_STATE'])\n"
                    "st = json.loads(sf.read_text())\n"
                    "args = sys.argv[1:]\n"
                    "st.setdefault('calls', []).append(args)\n"
                    "def listed_assets():\n"
                    "    assets = []\n"
                    "    for name, b64 in sorted(st.get('assets', {}).items()):\n"
                    "        raw = base64.b64decode(b64)\n"
                    "        entry = {'name': name, 'size': len(raw)}\n"
                    "        if not st.get('omit_digest'):\n"
                    "            entry['digest'] = 'sha256:' + hashlib.sha256(raw).hexdigest()\n"
                    "        assets.append(entry)\n"
                    "    return assets\n"
                    "if args and args[0] == 'api':\n"
                    "    mode = st.get('api_modes', []).pop(0) if st.get('api_modes') else None\n"
                    "    if mode == '500':\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        sys.stderr.write('HTTP 500 internal error\\n')\n"
                    "        sys.exit(1)\n"
                    "    if mode == 'garbage':\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        print('{not-json')\n"
                    "        sys.exit(0)\n"
                    "    if mode == 'duplicate':\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        print(json.dumps([[{'tag_name': 'v1.2.3', 'draft': True, 'assets': []}], "
                    "[{'tag_name': 'v1.2.3', 'draft': True, 'assets': []}]]))\n"
                    "        sys.exit(0)\n"
                    "    if mode == 'published':\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        print(json.dumps([[{'tag_name': 'v1.2.3', 'draft': False, 'assets': []}]]))\n"
                    "        sys.exit(0)\n"
                    "    if mode == 'missing' or not st.get('exists', True):\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        print('[[]]')\n"
                    "        sys.exit(0)\n"
                    "    assets = listed_assets()\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    print(json.dumps([[{'tag_name': 'v1.2.3', 'draft': st.get('is_draft', True), 'assets': assets}]]))\n"
                    "    sys.exit(0)\n"
                    "cmd = args[1] if len(args) > 1 else ''\n"
                    "if cmd == 'view':\n"
                    "    assets = listed_assets()\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    print(json.dumps({'isDraft': st.get('is_draft', True), 'assets': assets}))\n"
                    "    sys.exit(0)\n"
                    "if cmd == 'edit':\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    sys.exit(0)\n"
                    "if cmd == 'delete-asset':\n"
                    "    st['delete_count'] = st.get('delete_count', 0) + 1\n"
                    "    name = args[3]\n"
                    "    outcome = st.get('delete_outcomes', []).pop(0) if st.get('delete_outcomes') else ('lost_deleted' if st.pop('delete_lost_response', False) else 'ok')\n"
                    "    if outcome in ('ok', 'lost_deleted'):\n"
                    "        st.get('assets', {}).pop(name, None)\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    sys.exit(0 if outcome == 'ok' else 1)\n"
                    "if cmd == 'create':\n"
                    "    st['create_count'] = st.get('create_count', 0) + 1\n"
                    "    outcome = st.get('create_outcomes', ['ok']).pop(0) if st.get('create_outcomes') else 'ok'\n"
                    "    if outcome in ('ok', 'lost_created'):\n"
                    "        st['exists'] = True\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    sys.exit(0 if outcome == 'ok' else 1)\n"
                    "if cmd == 'upload':\n"
                    "    st['upload_count'] = st.get('upload_count', 0) + 1\n"
                    "    outcome = st.get('upload_outcomes', ['ok']).pop(0) if st.get('upload_outcomes') else 'ok'\n"
                    "    if outcome != 'ok':\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        sys.exit(1)\n"
                    "    for p in args[3:]:\n"
                    "        if p == '--clobber': continue\n"
                    "        path = Path(p)\n"
                    "        st.setdefault('assets', {})[path.name] = base64.b64encode(path.read_bytes()).decode()\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    sys.exit(0)\n"
                    "if cmd == 'download':\n"
                    "    name = args[args.index('--pattern') + 1]\n"
                    "    out_dir = Path(args[args.index('--dir') + 1])\n"
                    "    if st.get('download_failures', 0) > 0:\n"
                    "        st['download_failures'] -= 1\n"
                    "        sf.write_text(json.dumps(st))\n"
                    "        sys.exit(1)\n"
                    "    raw = base64.b64decode(st['assets'][name])\n"
                    "    if st.get('tamper_download') == name:\n"
                    "        raw = b'X' * len(raw)\n"
                    "    (out_dir / name).write_bytes(raw)\n"
                    "    sf.write_text(json.dumps(st))\n"
                    "    sys.exit(0)\n"
                    "sys.exit(2)\n",
                    encoding="utf-8",
                )
                (bin_dir / "gh").chmod(0o755)
                env = {
                    **os.environ,
                    "PATH": f"{bin_dir}:{os.environ['PATH']}",
                    "PYTHONPATH": str(bin_dir),
                    "RUNNER_TEMP": str(runner_temp),
                    "GITHUB_REF_NAME": "v1.2.3",
                    "GH_TOKEN": "synthetic",
                    "GH_REPO": "BroToolbox/BroScribe",
                    "UPDATE_SIGNED": "true",
                    "STUB_STATE": str(state_file),
                }
                res = subprocess.run(["bash", "-c", script], cwd=root, env=env, capture_output=True, text=True)
                return res.returncode, res.stdout + res.stderr, json.loads(state_file.read_text())

        # 1. Stale asset deleted on server with lost response + missing remote digest + flaky fallback download.
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "assets": {"stale-old.zip": base64.b64encode(b"old").decode()},
            "delete_lost_response": True,
            "omit_digest": True,
            "download_failures": 1,
        })
        self.assertEqual(rc, 0, out)
        self.assertNotIn("stale-old.zip", final["assets"])
        self.assertIn("retry delay 5s", out)
        self.assertIn("verified 13 staged release assets", out)

        # 2. Missing remote digest with tampered fallback download fails closed.
        rc, out, _ = run_scenario({
            "exists": True,
            "is_draft": True,
            "assets": {},
            "omit_digest": True,
            "tamper_download": "broscribe-update.json",
        })
        self.assertNotEqual(rc, 0)
        self.assertIn("Downloaded staged digest mismatch", out)

        # 3. Double fault on create (create loses response, follow-up REST lookup returns 500) must NOT retry create.
        rc, out, final = run_scenario({
            "exists": False,
            "api_modes": ["missing", "500", "500", "500"],
            "create_outcomes": ["lost_created"],
            "assets": {},
        })
        self.assertNotEqual(rc, 0)
        self.assertEqual(final.get("create_count"), 1, out)

        # 4. Create loses response but follow-up REST lookup confirms draft exists -> recovers without second create.
        rc, out, final = run_scenario({
            "exists": False,
            "create_outcomes": ["lost_created"],
            "assets": {},
        })
        self.assertEqual(rc, 0, out)
        self.assertEqual(final.get("create_count"), 1, out)
        self.assertIn("verified 13 staged release assets", out)

        # 5. Create fails and follow-up REST lookup confirms release still absent -> retries create and succeeds.
        rc, out, final = run_scenario({
            "exists": False,
            "create_outcomes": ["failed_not_created", "ok"],
            "assets": {},
        })
        self.assertEqual(rc, 0, out)
        self.assertEqual(final.get("create_count"), 2, out)
        self.assertIn("verified 13 staged release assets", out)

        # 6. Duplicate drafts on initial lookup fail closed cleanly without FileNotFoundError or create.
        rc, out, final = run_scenario({
            "exists": True,
            "api_modes": ["duplicate"],
            "assets": {},
        })
        self.assertNotEqual(rc, 0)
        self.assertIn("Multiple draft releases exist", out)
        self.assertNotIn("FileNotFoundError", out)
        self.assertEqual(final.get("create_count", 0), 0)

        # 7. Duplicate drafts or malformed JSON during create retry must NOT reuse stale 'missing' state.
        for bad_mode in ("duplicate", "garbage"):
            with self.subTest(bad_mode=bad_mode):
                rc, out, final = run_scenario({
                    "exists": False,
                    "api_modes": ["missing", bad_mode],
                    "create_outcomes": ["lost_created"],
                    "assets": {},
                })
                self.assertNotEqual(rc, 0, out)
                self.assertEqual(final.get("create_count"), 1, out)

        # 8. Owner publishes draft mid-staging before delete recheck -> refuses with no second delete or upload.
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "api_modes": [None, None, None, "published"],
            "assets": {"stale-old.zip": base64.b64encode(b"old").decode()},
            "delete_outcomes": ["failed_still_present"],
        })
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Refusing to modify non-draft release state 'published'", out)
        self.assertEqual(final.get("delete_count"), 1, out)
        self.assertEqual(final.get("upload_count", 0), 0, out)

        # 9. Already-published release on initial lookup is refused untouched.
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": False,
            "assets": {},
        })
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Refusing to modify an already published release", out)
        self.assertEqual(final.get("upload_count", 0), 0, out)

        # 10. Failed delete followed by API 500 lookup aborts immediately without retrying delete.
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "api_modes": [None, None, None, "500", "500", "500"],
            "assets": {"stale-old.zip": base64.b64encode(b"old").decode()},
            "delete_outcomes": ["failed_still_present"],
        })
        self.assertNotEqual(rc, 0, out)
        self.assertEqual(final.get("delete_count"), 1, out)
        self.assertEqual(final.get("upload_count", 0), 0, out)

        # 11. Failed delete followed by missing-release lookup aborts immediately without retrying delete or upload.
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "api_modes": [None, None, None, "missing"],
            "assets": {"stale-old.zip": base64.b64encode(b"old").decode()},
            "delete_outcomes": ["failed_still_present"],
        })
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Refusing to modify non-draft release state 'missing'", out)
        self.assertEqual(final.get("delete_count"), 1, out)
        self.assertEqual(final.get("upload_count", 0), 0, out)

        # 12. Pre-upload draft gate refuses when release is published after edit (no stale assets).
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "api_modes": [None, None, "published"],
            "assets": {},
        })
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Refusing to modify non-draft release state 'published'", out)
        self.assertEqual(final.get("upload_count", 0), 0, out)

        # 13. Failed upload attempt 1 followed by publication refuses upload retry (upload_count == 1).
        rc, out, final = run_scenario({
            "exists": True,
            "is_draft": True,
            "api_modes": [None, None, None, "published"],
            "assets": {},
            "upload_outcomes": ["fail", "ok"],
        })
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Refusing to modify non-draft release state 'published'", out)
        self.assertEqual(final.get("upload_count"), 1, out)


refresh = load_script("refresh-update.py")
CLI = Path("/synthetic/broscribe")


def envelope(published_at):
    return json.dumps({"manifest": json.dumps({"build": 42, "published_at": published_at})}).encode()


class RefreshUpdate(unittest.TestCase):
    def test_missing_baseline_requires_explicit_dispatch(self):
        release = {"assets": []}
        for event, opted_in in (("schedule", False), ("schedule", True), ("workflow_dispatch", False)):
            with self.assertRaisesRegex(ValueError, "no update envelope"):
                refresh.require_baseline(release, event, opted_in)
        with patch("sys.stderr") as log:
            self.assertFalse(refresh.require_baseline(release, "workflow_dispatch", True))
            self.assertIn("Explicit manual bootstrap", log.write.call_args_list[0].args[0])
        self.assertTrue(refresh.require_baseline({"assets": [{"name": refresh.ENVELOPE}]}, "schedule", False))

    def test_baseline_must_pass_cli_verification_before_the_manifest_is_read(self):
        with tempfile.TemporaryDirectory() as folder:
            baseline = Path(folder) / refresh.ENVELOPE
            baseline.write_bytes(b"synthetic forged envelope")
            command = [str(CLI), "update", "verify-manifest", "--envelope-stdin", "--allow-expired"]
            refused = subprocess.CalledProcessError(1, command)
            with patch.object(refresh.subprocess, "run", side_effect=refused) as run:
                with self.assertRaises(subprocess.CalledProcessError):
                    refresh.authenticate_baseline(baseline, CLI)
                run.assert_called_once_with(command, input=baseline.read_bytes(),
                                            stdout=subprocess.DEVNULL, check=True)
            baseline.write_bytes(envelope("2000-01-01T00:00:00Z"))
            with patch.object(refresh.subprocess, "run") as run:
                self.assertEqual(42, refresh.authenticate_baseline(baseline, CLI)["build"])
                run.assert_called_once_with(command, input=baseline.read_bytes(),
                                            stdout=subprocess.DEVNULL, check=True)

    def test_refresh_preserves_release_notes_across_refreshes(self):
        old = {"format": "broscribe-release-manifest", "schema": 1, "build": 42,
               "published_at": "2026-11-01T00:00:00Z", "expires_at": "2027-01-30T00:00:00Z",
               "release_notes": "## Added\n- Feature X"}
        fresh = {**old, "published_at": "2026-12-01T00:00:00Z", "expires_at": "2027-03-01T00:00:00Z"}
        refresh.check_previous(old, fresh)
        changed = {**fresh, "release_notes": "tampered"}
        with self.assertRaisesRegex(ValueError, "different release artifacts"):
            refresh.check_previous(old, changed)

        # Schema 1 -> 2 rollover is allowed ONLY when all non-timestamp fields match cleanly.
        rollover = {**fresh, "schema": 2}
        refresh.check_previous(old, rollover)
        rollover_with_new_i18n = {
            **rollover,
            "release_notes_i18n": {"en": {"highlights": ["Feature X"], "body": "- Feature X"}},
        }
        with self.assertRaisesRegex(ValueError, "different release artifacts"):
            refresh.check_previous(old, rollover_with_new_i18n)
        with self.assertRaisesRegex(ValueError, "different release artifacts"):
            refresh.check_previous(old, {**rollover, "build": 43})

        # Schema 2 -> 2 preserves both release_notes and release_notes_i18n and rejects tampering or downgrade.
        old_v2 = {
            **rollover,
            "release_notes_i18n": {
                "en": {"highlights": ["Feature X"], "body": "- Feature X"},
                "pt-BR": {"highlights": ["Recurso X"], "body": "- Recurso X"},
                "fr": {"highlights": ["Fonction X"], "body": "- Fonction X"},
            },
        }
        fresh_v2 = {**old_v2, "published_at": "2026-12-15T00:00:00Z", "expires_at": "2027-03-15T00:00:00Z"}
        refresh.check_previous(old_v2, fresh_v2)
        tampered_i18n = {
            **fresh_v2,
            "release_notes_i18n": {
                **old_v2["release_notes_i18n"],
                "fr": {"highlights": ["Modifié"], "body": "- Modifié"},
            },
        }
        with self.assertRaisesRegex(ValueError, "different release artifacts"):
            refresh.check_previous(old_v2, tampered_i18n)
        with self.assertRaisesRegex(ValueError, "different release artifacts"):
            refresh.check_previous(old_v2, {**fresh, "schema": 1})

    def test_failed_upload_or_changed_download_restores_the_backup_and_fails(self):
        for failure in ("upload", "download", None):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                backup = root / "previous" / refresh.ENVELOPE
                backup.parent.mkdir()
                backup.write_bytes(envelope("2000-01-01T00:00:00Z"))
                signed = root / refresh.ENVELOPE
                signed.write_bytes(envelope("2026-11-26T00:00:00Z"))
                uploaded = []
                verified = []

                def run(command, *, input=None, **_):
                    if input is not None:
                        verified.append((input, "--allow-expired" in command))
                    elif command[2] == "upload":
                        uploaded.append(Path(command[4]))
                        if failure == "upload" and uploaded == [signed]:
                            raise subprocess.CalledProcessError(1, command)
                    else:
                        self.assertIn("--clobber", command)
                        public = Path(command[command.index("--dir") + 1]) / refresh.ENVELOPE
                        asset = backup if failure == "download" else uploaded[-1]
                        public.write_bytes(asset.read_bytes())

                with patch.object(refresh.subprocess, "run", side_effect=run):
                    if failure is None:
                        refresh.publish_envelope("v1.2.3", CLI, signed, backup)
                        self.assertEqual([signed], uploaded)
                        self.assertEqual((signed.read_bytes(), False), verified[-1])
                    else:
                        with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                            refresh.publish_envelope("v1.2.3", CLI, signed, backup)
                        self.assertEqual([signed, backup], uploaded)
                        self.assertEqual((backup.read_bytes(), True), verified[-1])

    def test_publish_envelope_retries_transient_upload_and_download_failures(self):
        for transient in ("upload", "download"):
            with self.subTest(transient=transient), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                backup = root / "previous" / refresh.ENVELOPE
                backup.parent.mkdir()
                backup.write_bytes(envelope("2000-01-01T00:00:00Z"))
                signed = root / refresh.ENVELOPE
                signed.write_bytes(envelope("2026-11-26T00:00:00Z"))
                counts = {"upload": 0, "download": 0}

                def run(command, *, input=None, **_):
                    if input is not None:
                        return
                    if command[2] == "upload":
                        counts["upload"] += 1
                        if transient == "upload" and counts["upload"] == 1:
                            raise subprocess.CalledProcessError(1, command)
                    elif command[2] == "download":
                        counts["download"] += 1
                        if transient == "download" and counts["download"] == 1:
                            raise subprocess.CalledProcessError(1, command)
                        public = Path(command[command.index("--dir") + 1]) / refresh.ENVELOPE
                        public.write_bytes(signed.read_bytes())

                with patch.object(refresh.time, "sleep"), patch.object(refresh.subprocess, "run", side_effect=run):
                    refresh.publish_envelope("v1.2.3", CLI, signed, backup, retries=3)
                self.assertEqual(counts[transient], 2)

    def test_publish_envelope_rollover_from_schema_1_to_schema_2_and_restore_on_failure(self):
        v1_manifest = {
            "format": "broscribe-release-manifest", "schema": 1, "product": "BroScribe",
            "channel": "stable", "version": "1.2.3", "build": 42,
            "published_at": "2026-10-01T00:00:00Z", "expires_at": "2026-12-30T00:00:00Z",
            "release_notes": "- Prior notes", "artifacts": [],
        }
        v2_manifest = {
            **v1_manifest, "schema": 2,
            "published_at": "2026-12-13T00:00:00Z", "expires_at": "2027-03-13T00:00:00Z",
        }
        v1_env = json.dumps({"format": "broscribe-update-envelope", "schema": 1, "manifest": json.dumps(v1_manifest)}).encode()
        v2_env = json.dumps({"format": "broscribe-update-envelope", "schema": 1, "manifest": json.dumps(v2_manifest)}).encode()

        for fail_upload in (False, True):
            with self.subTest(fail_upload=fail_upload), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                backup = root / "previous" / refresh.ENVELOPE
                backup.parent.mkdir()
                backup.write_bytes(v1_env)
                signed = root / refresh.ENVELOPE
                signed.write_bytes(v2_env)
                uploaded = []
                verified = []

                def run(command, *, input=None, **_):
                    if input is not None:
                        verified.append((json.loads(json.loads(input)["manifest"])["schema"], "--allow-expired" in command))
                    elif command[2] == "upload":
                        uploaded.append(Path(command[4]))
                        if fail_upload and uploaded == [signed]:
                            raise subprocess.CalledProcessError(1, command)
                    else:
                        public = Path(command[command.index("--dir") + 1]) / refresh.ENVELOPE
                        public.write_bytes(uploaded[-1].read_bytes())

                with patch.object(refresh.subprocess, "run", side_effect=run):
                    if not fail_upload:
                        refresh.publish_envelope("v1.2.3", CLI, signed, backup)
                        self.assertEqual([signed], uploaded)
                        self.assertEqual([(2, False), (1, True), (2, False)], verified)
                    else:
                        with self.assertRaises(subprocess.CalledProcessError):
                            refresh.publish_envelope("v1.2.3", CLI, signed, backup)
                        self.assertEqual([signed, backup], uploaded)
                        self.assertEqual((1, True), verified[-1])
