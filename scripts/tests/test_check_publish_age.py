"""Offline tests for scripts/check-publish-age.py (synthetic lock files and index)."""

from __future__ import annotations

import contextlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

from support import load_script

age = load_script("check-publish-age.py")

NOW = "2026-11-17T00:00:00Z"
OLD = "2026-10-01T00:00:00Z"
NEW = "2026-11-16T12:00:00Z"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def entry(version, pubtime=OLD, yanked=False, deps=()):
    return {"name": "x", "vers": version, "pubtime": pubtime, "yanked": yanked,
            "deps": [dict(d) for d in deps], "cksum": "0" * 64, "features": {}}


class Fixture:
    """A workspace with one member `app` and an offline index directory."""

    def __init__(self, test: unittest.TestCase, app_deps: dict, lock_packages: list, index: dict):
        self._tmp = tempfile.TemporaryDirectory()
        test.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        (self.root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\n')
        app = self.root / "crates" / "app"
        app.mkdir(parents=True)
        deps = "\n".join(f'{k} = "{v}"' for k, v in app_deps.items())
        (app / "Cargo.toml").write_text(f'[package]\nname = "app"\nversion = "0.1.0"\n\n[dependencies]\n{deps}\n')
        blocks = ['version = 4\n']
        for pkg in lock_packages:
            lines = [f'name = "{pkg["name"]}"', f'version = "{pkg["version"]}"']
            source = pkg.get("source", REGISTRY)
            if source:
                lines.append(f'source = "{source}"')
                if source in age.CRATES_IO_SOURCES and pkg.get("checksum") is not False:
                    lines.append(f'checksum = "{pkg.get("checksum", "0" * 64)}"')
            if pkg.get("dependencies"):
                lines.append("dependencies = [" + ", ".join(f'"{d}"' for d in pkg["dependencies"]) + "]")
            blocks.append("[[package]]\n" + "\n".join(lines) + "\n")
        self.lock = self.root / "Cargo.lock"
        self.lock.write_text("\n".join(blocks))
        self.exceptions = self.root / "publish-age-exceptions.toml"
        self.exceptions.write_text("")
        self.index = self.root / "index"
        for name, entries in index.items():
            path = self.index / age.index_path(name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("".join(json.dumps(e) + "\n" for e in entries))

    def run(self, *extra):
        out = io.StringIO()
        err = io.StringIO()
        with (
            patch.object(age, "EXCEPTIONS_FILE", self.exceptions),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            code = age.main([str(self.lock), "--index-dir", str(self.index), "--offline", "--now", NOW, *extra])
        return code, out.getvalue() + err.getvalue()

    def approve(self, crate="widget", version="1.2.3", until="2026-11-19T12:00:00Z"):
        self.exceptions.write_text(
            f'[[exception]]\ncrate = "{crate}"\nversion = "{version}"\n'
            f'reason = "Test approval"\napproved_by = "test owner"\nuntil = {until}\n')


def app_on(*deps):
    return {"name": "app", "version": "0.1.0", "source": None, "dependencies": list(deps)}


class PublishAgeTests(unittest.TestCase):
    def test_exact_exception_allows_young_unyanked_version(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
                     {"widget": [entry("1.2.3", NEW)]})
        fx.approve()
        code, out = fx.run()
        self.assertEqual(code, 0, out)
        self.assertIn("1 approved exception(s)", out)
        self.assertIn("widget 1.2.3", out)

    def test_exception_requires_both_exact_crate_and_version(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
                     {"widget": [entry("1.2.3", NEW)]})
        for crate, version in (("other", "1.2.3"), ("widget", "1.2.2")):
            with self.subTest(crate=crate, version=version):
                fx.approve(crate, version)
                code, out = fx.run()
                self.assertEqual(code, 1, out)
                self.assertIn("younger than 3 days", out)

    def test_exception_cannot_allow_yanked_version(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
                     {"widget": [entry("1.2.3", NEW, yanked=True)]})
        fx.approve()
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertIn("widget 1.2.3: yanked", out)

    def test_expired_exception_fails_even_when_version_is_unlocked(self):
        fx = Fixture(self, {}, [app_on()], {})
        fx.approve(until=NOW)
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertIn("widget 1.2.3: publish-age exception expired", out)

    def test_old_unyanked_lock_passes_offline(self):
        fx = Fixture(self, {"widget": "1.2"}, [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
                     {"widget": [entry("1.2.3")]})
        code, out = fx.run()
        self.assertEqual(code, 0, out)
        self.assertIn("ok: 1 crates.io packages", out)

    def test_too_new_suggests_newest_old_compatible_release_not_prerelease(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.3.1"}],
                     {"widget": [entry("1.2.3"), entry("1.2.9"), entry("1.3.0-rc.1"),
                                 entry("1.2.10", yanked=True), entry("1.3.1", NEW)]})
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertIn("widget 1.3.1: published 2026-11-16 12:00 UTC", out)
        self.assertIn("--precise 1.2.9", out)
        self.assertNotIn("rc.1", out)
        self.assertNotIn("1.2.10", out)

    def test_suggestion_respects_workspace_requirement(self):
        fx = Fixture(self, {"widget": "1.2.5"}, [app_on("widget"), {"name": "widget", "version": "1.2.6"}],
                     {"widget": [entry("1.2.4"), entry("1.2.6", NEW)]})
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertNotIn("--precise", out)
        self.assertIn("app 0.1.0 needs 1.2.5", out)

    def test_suggestion_respects_excluded_local_patch_requirement(self):
        fx = Fixture(self, {"outer": "2"}, [
            app_on("outer"),
            {"name": "outer", "version": "2.0.0", "source": None, "dependencies": ["widget"]},
            {"name": "widget", "version": "1.2.3"},
        ], {"widget": [entry("1.2.2"), entry("1.2.3", NEW)]})
        with (fx.root / "Cargo.toml").open("a") as manifest:
            manifest.write('exclude = ["crates/outer"]\n[patch.crates-io]\nouter = { path = "crates/outer" }\n')
        outer = fx.root / "crates/outer"
        outer.mkdir()
        (outer / "UPSTREAM.toml").touch()
        (outer / "Cargo.toml").write_text(
            '[package]\nname = "outer"\nversion = "2.0.0"\n[dependencies]\nwidget = "=1.2.3"\n')
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertNotIn("unreviewed", out)
        self.assertNotIn("--precise", out)
        self.assertIn("outer 2.0.0 needs =1.2.3", out)

    def test_suggestion_respects_registry_dependent_requirement(self):
        fx = Fixture(self, {"outer": "2"}, [
            app_on("outer"),
            {"name": "outer", "version": "2.0.0", "dependencies": ["widget"]},
            {"name": "widget", "version": "0.4.7"},
        ], {
            "outer": [entry("2.0.0", deps=[{"name": "widget", "req": "^0.4.5", "kind": "normal"}])],
            "widget": [entry("0.4.3"), entry("0.4.5"), entry("0.4.7", NEW)],
        })
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertIn("--precise 0.4.5", out)

    def test_yanked_lock_entry_fails_and_suggests_compatible_replacement(self):
        fx = Fixture(self, {"widget": "1.2"}, [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
                     {"widget": [entry("1.2.3", yanked=True), entry("1.2.4"), entry("2.0.0")]})
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertIn("widget 1.2.3: yanked", out)
        self.assertIn("--precise 1.2.4", out)
        self.assertNotIn("2.0.0", out)

    def test_prerelease_lock_may_move_to_older_prerelease(self):
        fx = Fixture(self, {"widget": "=1.0.0-beta.3"},
                     [app_on("widget"), {"name": "widget", "version": "1.0.0-beta.3"}],
                     {"widget": [entry("1.0.0-beta.2"), entry("1.0.0-beta.3", NEW)]})
        fx.root.joinpath("crates/app/Cargo.toml").write_text(
            '[package]\nname = "app"\nversion = "0.1.0"\n\n[dependencies]\nwidget = ">=1.0.0-beta.1, <2"\n')
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertIn("--precise 1.0.0-beta.2", out)

    def test_git_and_unknown_sources_are_rejected(self):
        fx = Fixture(self, {}, [
            app_on(),
            {"name": "gitdep", "version": "0.1.0", "source": "git+https://example.invalid/repo#abc"},
            {"name": "mirror", "version": "0.1.0", "source": "registry+https://mirror.invalid/index"},
        ], {})
        code, out = fx.run()
        self.assertEqual(code, 1)
        self.assertIn("gitdep 0.1.0: git dependency", out)
        self.assertIn("mirror 0.1.0: unknown source", out)

    def test_offline_without_index_file_is_an_error_not_a_pass(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.0.0"}], {})
        code, out = fx.run()
        self.assertEqual(code, 2)
        self.assertIn("offline: no index file for widget", out)

    def test_offline_requires_index_dir(self):
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(age.main(["Cargo.lock", "--offline"]), 2)

    def test_index_io_errors_name_the_cache_file(self):
        fx = Fixture(self, {"widget": "1"}, [app_on("widget"), {"name": "widget", "version": "1.0.0"}],
                     {"widget": [entry("1.0.0")]})
        cached = fx.index / age.index_path("widget")
        read_text = Path.read_text

        def read(path, **kwargs):
            if path == cached:
                raise PermissionError("read denied")
            return read_text(path, **kwargs)

        with patch.object(Path, "read_text", read):
            code, out = fx.run()
        self.assertEqual(code, 2, out)
        self.assertIn(str(cached), out)
        self.assertIn("read denied", out)
        index = age.Index(fx.index, offline=False)
        self.addCleanup(index.close)
        with (patch.object(index, "_download", return_value="{}"),
              patch.object(os, "replace", side_effect=PermissionError("write denied")),
              self.assertRaises(age.CheckError) as error):
            index.versions("widget")
        self.assertIn(str(cached), str(error.exception))
        self.assertEqual(list(cached.parent.iterdir()), [cached])

    def test_unrepresentable_min_age_is_a_usage_error(self):
        fx = Fixture(self, {}, [app_on()], {})
        for days in ("nan", "inf", "1e300", "1000000"):
            with self.subTest(days=days):
                code, out = fx.run("--min-age-days", days)
                self.assertEqual(code, 2, out)
                self.assertIn("--min-age-days", out)

    def test_checksum_mismatch_and_missing_checksums_fail(self):
        fx = Fixture(
            self,
            {"widget": "1"},
            [app_on("widget"), {"name": "widget", "version": "1.2.3", "checksum": "f" * 64}],
            {"widget": [entry("1.2.3")]},
        )
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertIn("Cargo.lock checksum", out)

        missing_lock = Fixture(
            self,
            {"widget": "1"},
            [app_on("widget"), {"name": "widget", "version": "1.2.3", "checksum": False}],
            {"widget": [entry("1.2.3")]},
        )
        code, out = missing_lock.run()
        self.assertEqual(code, 1, out)
        self.assertIn("missing checksum in Cargo.lock", out)

        bad_index = entry("1.2.3")
        bad_index.pop("cksum")
        missing_cksum = Fixture(
            self,
            {"widget": "1"},
            [app_on("widget"), {"name": "widget", "version": "1.2.3"}],
            {"widget": [bad_index]},
        )
        code, out = missing_cksum.run()
        self.assertEqual(code, 1, out)
        self.assertIn("missing cksum in crates.io index", out)

    def test_crates_io_prefix_spoof_is_rejected(self):
        fx = Fixture(
            self,
            {},
            [app_on(), {"name": "spoof", "version": "0.1.0", "source": REGISTRY + ".evil"}],
            {},
        )
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertIn("spoof 0.1.0: unknown source", out)

    def test_unreviewed_local_path_dependency_is_rejected(self):
        fx = Fixture(
            self,
            {},
            [app_on(), {"name": "rogue-local", "version": "0.1.0", "source": None}],
            {},
        )
        code, out = fx.run()
        self.assertEqual(code, 1, out)
        self.assertIn("unreviewed local/path dependency", out)

    def test_repo_hygiene_reports_scan_io_error(self):
        hygiene = load_script("check-repo-hygiene.py")
        with (patch.object(hygiene.subprocess, "run", return_value=MagicMock(stdout=b"Cargo.toml\0")),
              patch.object(Path, "read_bytes", side_effect=PermissionError("read denied")),
              contextlib.redirect_stderr(io.StringIO()) as err):
            self.assertEqual(hygiene.main(), 2)
        self.assertIn("read denied", err.getvalue())

    def test_repo_hygiene_rejects_private_env_and_key_files(self):
        hygiene = load_script("check-repo-hygiene.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "notes.private.md").write_text("secret", encoding="utf-8")
            (root / ".env").write_text("TOKEN=1", encoding="utf-8")
            (root / ".env.example").write_text("TOKEN=", encoding="utf-8")
            (root / "cert.p12").write_bytes(b"der")
            (root / "leak.txt").write_text("-----BEGIN PRIVATE KEY-----\nabc\n", encoding="utf-8")
            (root / "pgp.asc").write_text("-----BEGIN PGP PRIVATE KEY BLOCK-----\nabc\n", encoding="utf-8")
            (root / "tests").mkdir()
            (root / "tests" / "leak.txt").write_text("-----BEGIN RSA PRIVATE KEY-----\nabc\n", encoding="utf-8")
            problems = hygiene.check_files(
                root,
                ["notes.private.md", ".env", ".env.example", "cert.p12", "leak.txt", "pgp.asc", "tests/leak.txt"],
            )
            self.assertEqual(len(problems), 6, problems)
            self.assertTrue(any("notes.private.md" in p for p in problems))
            self.assertTrue(any(".env:" in p for p in problems))
            self.assertTrue(any("cert.p12" in p for p in problems))
            self.assertTrue(any("leak.txt" in p for p in problems))
            self.assertTrue(any("pgp.asc" in p for p in problems))
            self.assertTrue(any("tests/leak.txt" in p for p in problems))
            # Oversized files must be flagged even if the path is PEM-allowlisted.
            allowlisted = root / "scripts/check-repo-hygiene.py"
            allowlisted.parent.mkdir(parents=True, exist_ok=True)
            allowlisted.write_bytes(b"x" * 64)
            (root / "big.txt").write_bytes(b"y" * 64)
            with patch.object(hygiene, "MAX_SCAN_BYTES", 32):
                oversized = hygiene.check_files(root, ["big.txt", "scripts/check-repo-hygiene.py"])
            self.assertEqual(len(oversized), 2, oversized)
            self.assertTrue(any("big.txt" in p and "scan limit" in p for p in oversized))
            self.assertTrue(any("scripts/check-repo-hygiene.py" in p and "scan limit" in p for p in oversized))

    def test_index_download_supports_proxy_env_and_redirects(self):
        idx = age.Index(None, offline=False)
        self.addCleanup(idx.close)
        expected_url = f"{age.INDEX.rstrip('/')}/wi/dg/widget"
        with patch.dict(os.environ, {"HTTPS_PROXY": "http://proxy.invalid:8080"}, clear=False):
            with patch.object(idx, "_download_via_urllib", return_value="{}") as via_urllib:
                self.assertEqual(idx._download("widget"), "{}")
                via_urllib.assert_called_once_with(expected_url, "widget")
        fake_response = MagicMock(status=302)
        fake_response.read.return_value = b""
        fake_response.getheader.return_value = None
        fake_conn = MagicMock()
        fake_conn.getresponse.return_value = fake_response
        clean_env = {k: v for k, v in os.environ.items()
                     if k not in ("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy")}
        with patch.dict(os.environ, clean_env, clear=True):
            with patch.object(idx, "_connection", return_value=fake_conn):
                with patch.object(idx, "_download_via_urllib", return_value="{}") as via_urllib:
                    self.assertEqual(idx._download("widget"), "{}")
                    via_urllib.assert_called_once_with(expected_url, "widget")


class RequirementTests(unittest.TestCase):
    def matches(self, req, version):
        return age.Requirement.parse(req).matches(age.Version.parse(version))

    def test_caret_rules(self):
        self.assertTrue(self.matches("1.2.3", "1.9.0"))
        self.assertFalse(self.matches("1.2.3", "1.2.2"))
        self.assertFalse(self.matches("1.2.3", "2.0.0"))
        self.assertTrue(self.matches("0.4.5", "0.4.9"))
        self.assertFalse(self.matches("0.4.5", "0.5.0"))
        self.assertTrue(self.matches("^0.0.3", "0.0.3"))
        self.assertFalse(self.matches("^0.0.3", "0.0.4"))
        self.assertTrue(self.matches("0", "0.9.9"))

    def test_tilde_wildcard_and_ranges(self):
        self.assertTrue(self.matches("~1.2.3", "1.2.9"))
        self.assertFalse(self.matches("~1.2.3", "1.3.0"))
        self.assertTrue(self.matches("1.*", "1.7.0"))
        self.assertFalse(self.matches("1.2.*", "1.3.0"))
        self.assertTrue(self.matches(">=1.2, <1.5", "1.4.9"))
        self.assertFalse(self.matches(">=1.2, <1.5", "1.5.0"))
        self.assertTrue(self.matches("<=1.2", "1.2.7"))
        self.assertTrue(self.matches("=1.2.3", "1.2.3"))
        self.assertFalse(self.matches("=1.2.3", "1.2.4"))
        self.assertTrue(self.matches("*", "3.0.0"))

    def test_prerelease_needs_matching_comparator(self):
        self.assertFalse(self.matches("1", "1.3.0-rc.1"))
        self.assertTrue(self.matches("^1.3.0-rc.1", "1.3.0-rc.2"))
        self.assertFalse(self.matches("^1.3.0-rc.1", "1.4.0-rc.1"))

    def test_semver_precedence(self):
        order = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0"]
        parsed = [age.Version.parse(v) for v in order]
        self.assertEqual(sorted(parsed, key=age.Version.key), parsed)


if __name__ == "__main__":
    unittest.main()
