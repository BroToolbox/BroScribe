"""Tests for scripts/third-party-notices.py with synthetic cargo metadata."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import tempfile
import unittest
from unittest import mock
from pathlib import Path

from support import REPO, load_script

notices = load_script("third-party-notices.py")

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
APACHE = (REPO / "LICENSE").read_text(encoding="utf-8")
MIT_TEXT = ("MIT License\n\nCopyright (c) 2026 Synthetic Author\n\nPermission is hereby granted, free of charge, "
            "to any person obtaining a copy of this software.\n")


class Workspace:
    def __init__(self, test: unittest.TestCase):
        self._tmp = tempfile.TemporaryDirectory()
        test.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.packages: list[dict] = []
        self.nodes: dict[str, dict] = {}
        self.members: list[str] = []
        for name in notices.SHIPPED_PACKAGES:
            self.member(name)
        self.policy = self.root / "policy.toml"
        self.policy.write_text((REPO / "scripts" / "third-party-licenses.toml").read_text(encoding="utf-8"), encoding="utf-8")
        self.native = self.root / "NATIVE_LICENSES.toml"
        self.native.write_text("", encoding="utf-8")

    def _add(self, name: str, version: str, source, license_expr, files: dict, proc_macro=False) -> str:
        pid = f"{name} {version} ({source or 'path'})"
        directory = self.root / "src" / f"{name}-{version}"
        directory.mkdir(parents=True)
        (directory / "Cargo.toml").write_text("", encoding="utf-8")
        for relative, text in files.items():
            path = directory / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(text.encode("utf-8"))
        self.packages.append({
            "id": pid, "name": name, "version": version, "source": source, "license": license_expr,
            "manifest_path": str(directory / "Cargo.toml"),
            "targets": [{"kind": ["proc-macro" if proc_macro else "lib"]}],
        })
        self.nodes[pid] = {"id": pid, "deps": []}
        return pid

    def member(self, name: str) -> str:
        pid = self._add(name, "0.1.0", None, "Apache-2.0", {})
        self.members.append(pid)
        return pid

    def crate(self, name: str, license_expr, files=None, version="1.0.0", proc_macro=False) -> str:
        return self._add(name, version, REGISTRY, license_expr, files or {}, proc_macro)

    def depend(self, parent: str, child: str, kind=None) -> None:
        self.nodes[parent]["deps"].append({"pkg": child, "dep_kinds": [{"kind": kind, "target": None}]})

    @property
    def app(self) -> str:
        return self.members[0]

    def metadata(self) -> dict:
        return {"packages": self.packages, "workspace_members": self.members,
                "resolve": {"nodes": list(self.nodes.values())}}

    def generate(self, allow_incomplete=False, lib_dir=None):
        out = self.root / "out"
        code, messages = notices.generate(self.metadata(), "aarch64-apple-darwin", out,
                                          notices.Policy.load(self.policy), self.native, lib_dir,
                                          allow_incomplete, APACHE)
        return code, messages, out


class ExpressionTests(unittest.TestCase):
    def test_or_and_with_and_legacy_slash(self):
        self.assertEqual(notices.parse_expression("MIT OR Apache-2.0"), [("MIT",), ("Apache-2.0",)])
        self.assertEqual(notices.parse_expression("MIT/Apache-2.0"), [("MIT",), ("Apache-2.0",)])
        self.assertEqual(notices.parse_expression("(MIT OR Apache-2.0) AND Unicode-3.0"),
                         [("MIT", "Unicode-3.0"), ("Apache-2.0", "Unicode-3.0")])
        self.assertEqual(notices.parse_expression("Apache-2.0 WITH LLVM-exception OR MIT"),
                         [("Apache-2.0 WITH LLVM-exception",), ("MIT",)])

    def test_malformed_expressions_are_rejected(self):
        for bad in ("", "MIT OR", "(MIT", "MIT WITH", "AND MIT"):
            with self.assertRaises(ValueError, msg=bad):
                notices.parse_expression(bad)


class GenerateTests(unittest.TestCase):
    def test_local_third_party_dependency_keeps_its_notices_without_builder_paths(self):
        ws = Workspace(self)
        patched = ws._add("patched-ui", "1.0.0", None, "MIT", {"LICENSE": MIT_TEXT})
        ws.depend(ws.app, patched)
        code, messages, out = ws.generate()
        self.assertEqual((code, messages), (0, []))
        inventory = json.loads((out / "third-party-inventory.json").read_text(encoding="utf-8"))
        entry = next(p for p in inventory["packages"] if p["name"] == "patched-ui")
        self.assertEqual(entry["license"], "MIT")
        self.assertTrue(entry["source"], "a local dependency still needs source attribution")
        text = (out / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        self.assertIn("patched-ui", text)
        self.assertIn("Copyright (c) 2026 Synthetic Author", text)
        self.assertNotIn(str(ws.root), text + json.dumps(inventory))

    def test_only_linked_crates_ship_and_texts_are_resolved(self):
        ws = Workspace(self)
        dual = ws.crate("dual", "MIT OR Apache-2.0")
        mit = ws.crate("mitcrate", "MIT", {"LICENSE": MIT_TEXT, "NOTICE": "Synthetic notice\n"})
        macro = ws.crate("macro", "MIT", proc_macro=True)
        build = ws.crate("buildonly", "GPL-3.0-only")
        dev = ws.crate("devonly", "GPL-3.0-only")
        ws.depend(ws.app, dual)
        ws.depend(dual, mit)
        ws.depend(dual, macro)
        ws.depend(ws.app, build, kind="build")
        ws.depend(ws.app, dev, kind="dev")
        code, messages, out = ws.generate()
        self.assertEqual((code, messages), (0, []))
        inventory = json.loads((out / "third-party-inventory.json").read_text(encoding="utf-8"))
        self.assertTrue(inventory["complete"])
        names = [p["name"] for p in inventory["packages"]]
        self.assertEqual(names, ["dual", "mitcrate"])
        self.assertEqual(inventory["build_time_only"][0]["name"], "macro")
        dual_entry = inventory["packages"][0]
        self.assertEqual(dual_entry["license"], "Apache-2.0")
        self.assertTrue(dual_entry["standard_apache_text"])
        text = (out / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        self.assertIn("Synthetic notice", text)
        self.assertIn("Copyright (c) 2026 Synthetic Author", text)
        self.assertNotIn(str(ws.root), text + json.dumps(inventory))
        self.assertNotIn("INCOMPLETE", text)

    def test_disallowed_licence_fails_even_when_incomplete_is_allowed(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("copyleft", "GPL-3.0-only", {"COPYING": "GNU GENERAL PUBLIC LICENSE\n"}))
        code, messages, out = ws.generate(allow_incomplete=True)
        self.assertEqual(code, 1)
        self.assertIn("not allowed", messages[0])
        self.assertFalse((out / "THIRD_PARTY_NOTICES.txt").exists())

    def test_missing_licence_metadata_fails(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("nolicence", None, {"LICENSE": MIT_TEXT}))
        code, messages, _ = ws.generate(allow_incomplete=True)
        self.assertEqual(code, 1)
        self.assertIn("no SPDX licence", messages[0])

    def test_missing_text_is_unresolved_and_only_local_builds_may_continue(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("bare", "MIT"))
        code, messages, out = ws.generate()
        self.assertEqual(code, 1)
        self.assertIn("ships no licence text for MIT", messages[0])
        code, _, out = ws.generate(allow_incomplete=True)
        self.assertEqual(code, 0)
        inventory = json.loads((out / "third-party-inventory.json").read_text(encoding="utf-8"))
        self.assertFalse(inventory["complete"])
        self.assertIn("INCOMPLETE", (out / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8"))

    def test_vendored_licence_deep_in_a_crate_does_not_cover_the_crate(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("vendoring", "MIT", {"vendor/lib/LICENSE": MIT_TEXT}))
        code, messages, _ = ws.generate()
        self.assertEqual(code, 1)
        self.assertIn("ships no licence text", messages[0])

    def test_a_blank_licence_file_does_not_cover_a_linked_crate(self):
        for text in ("", " \t\n"):
            with self.subTest(text=text):
                ws = Workspace(self)
                ws.depend(ws.app, ws.crate("blank", "MIT", {"LICENSE": text}))
                code, messages, _ = ws.generate()
                self.assertEqual(code, 1)
                self.assertIn("ships no licence text for MIT", messages[0])

    def test_reviewed_override_is_pinned_to_file_hash(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("fileonly", None, {"LICENSE": MIT_TEXT}))
        digest = hashlib.sha256(MIT_TEXT.encode()).hexdigest()
        base = ws.policy.read_text(encoding="utf-8")
        ws.policy.write_text(
            base + f'\n[[override]]\nname = "fileonly"\nversion = "1.0.0"\nlicense = "MIT"\n'
            f'file = "LICENSE"\nsha256 = "{digest}"\nevidence = "synthetic"\n',
            encoding="utf-8",
        )
        self.assertEqual(ws.generate()[0], 0)
        ws.policy.write_text(
            base + '\n[[override]]\nname = "fileonly"\nversion = "1.0.0"\nlicense = "MIT"\n'
            f'file = "LICENSE"\nsha256 = "{"0" * 64}"\nevidence = "synthetic"\n',
            encoding="utf-8",
        )
        code, messages, _ = ws.generate()
        self.assertEqual(code, 1)
        self.assertIn("review it again", messages[0])

    def test_reviewed_text_entry_resolves_a_crate_without_text(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("bare", "MIT"))
        (ws.root / "licenses").mkdir()
        (ws.root / "licenses" / "bare.txt").write_bytes(MIT_TEXT.encode("utf-8"))
        digest = hashlib.sha256(MIT_TEXT.encode()).hexdigest()
        ws.policy.write_text(
            ws.policy.read_text(encoding="utf-8") + f'\n[[text]]\nname = "bare"\nversion = "1.0.0"\n'
            f'license = "MIT"\nfile = "licenses/bare.txt"\nsha256 = "{digest}"\n',
            encoding="utf-8",
        )
        code, messages, _ = ws.generate()
        self.assertEqual((code, messages), (0, []))

    def test_target_specific_text_for_a_second_version(self):
        ws = Workspace(self)
        ws.depend(ws.app, ws.crate("font", "MIT", {"LICENSE": MIT_TEXT}))
        linux = "aarch64-unknown-linux-gnu"
        review = ws.root / "font.txt"
        review.write_bytes(MIT_TEXT.encode())
        digest = hashlib.sha256(review.read_bytes()).hexdigest()
        with ws.policy.open("a", encoding="utf-8") as policy:
            policy.write(f'\n[[text]]\nname = "font"\nversion = "0.9.0"\nrequired_on = ["{linux}"]\n'
                         f'license = "MIT"\nfile = "{review.name}"\nsha256 = "{digest}"\n')

        def generate_linux():
            return notices.generate(ws.metadata(), linux, ws.root / "linux", notices.Policy.load(ws.policy),
                                    ws.native, None, False, APACHE)

        self.assertEqual(ws.generate()[:2], (0, []))
        code, messages = generate_linux()
        self.assertEqual(code, 1)
        self.assertIn("stale reviewed", messages[0])
        ws.depend(ws.app, ws.crate("font", "MIT", version="0.9.0"))
        self.assertEqual(generate_linux(), (0, []))
        review.write_text("changed", encoding="utf-8")
        self.assertEqual(generate_linux()[0], 1)
        self.assertEqual(ws.generate()[0], 1)

    def test_linked_native_libraries_need_reviewed_entries(self):
        ws = Workspace(self)
        sys_crate = ws.crate("sherpa-onnx-sys", "Apache-2.0", {
            "LICENSE": APACHE,
            "build.rs": 'const SHERPA_ONNX_STATIC_LIBS: &[&str] = &[\n    "alpha",\n    "beta",\n];\n',
        })
        ws.depend(ws.app, sys_crate)
        # A stray fonts/ folder beside NATIVE_LICENSES.toml is unrelated to the native libraries.
        (ws.root / "fonts").mkdir()
        (ws.root / "fonts/stray.ttf").write_bytes(b"font")
        text = "Synthetic native licence\n"
        (ws.root / "licenses").mkdir()
        (ws.root / "licenses" / "alpha.txt").write_bytes(text.encode("utf-8"))
        digest = hashlib.sha256(text.encode()).hexdigest()
        ws.native.write_text(
            '[[component]]\nlibrary = "alpha"\nlicense = "MIT"\nevidence = "synthetic"\n'
            'verified_archives = ["synthetic-osx.tar.bz2"]\n'
            f'texts = [{{ file = "licenses/alpha.txt", sha256 = "{digest}" }}]\n',
            encoding="utf-8",
        )
        code, messages, _ = ws.generate(allow_incomplete=True)
        self.assertEqual(code, 1)
        self.assertIn("native beta: linked native library has no entry", messages[0])

        ws.native.write_text(
            ws.native.read_text(encoding="utf-8") + '\n[[component]]\nlibrary = "beta"\nlicense = ""\ntexts = []\n',
            encoding="utf-8",
        )
        lib_dir = ws.root / "native"
        lib_dir.mkdir()
        for name in ("alpha", "beta"):
            (lib_dir / f"lib{name}.a").write_bytes(b"synthetic archive")
        with self.assertRaises(notices.InputError):
            ws.generate(allow_incomplete=True, lib_dir=lib_dir)  # no .verified marker
        (lib_dir / ".verified").write_text("version=0\narchive=synthetic-osx.tar.bz2\nsha256=00\n", encoding="utf-8")
        code, messages, out = ws.generate(allow_incomplete=True, lib_dir=lib_dir)
        self.assertEqual(code, 0)
        self.assertIn("native beta: native licence not reviewed", messages[0])
        inventory = json.loads((out / "third-party-inventory.json").read_text(encoding="utf-8"))
        self.assertEqual([n["status"] for n in inventory["native"]], ["ok", "missing-text"])
        self.assertEqual(inventory["native"][0]["archive"], "synthetic-osx.tar.bz2")
        self.assertEqual(inventory["native"][0]["sha256"], hashlib.sha256(b"synthetic archive").hexdigest())
        self.assertIn("Synthetic native licence", (out / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8"))

        # A review of another target's archive does not cover this one.
        (lib_dir / ".verified").write_text("version=0\narchive=synthetic-linux.tar.bz2\nsha256=00\n", encoding="utf-8")
        code, messages, out = ws.generate(allow_incomplete=True, lib_dir=lib_dir)
        self.assertEqual(code, 0)
        self.assertIn("native alpha: native licence reviewed only for ['synthetic-osx.tar.bz2']", messages[0])

    def test_repository_native_review_is_complete_for_the_pinned_macos_archive(self):
        import tomllib
        manifest = REPO / "third_party" / "sherpa-onnx" / "NATIVE_LICENSES.toml"
        policy = notices.Policy.load(REPO / "scripts" / "third-party-licenses.toml")
        libraries = [c["library"] for c in tomllib.loads(manifest.read_text(encoding="utf-8"))["component"]]
        with tempfile.TemporaryDirectory() as tmp:
            lib_dir = Path(tmp)
            for library in libraries:
                (lib_dir / f"lib{library}.a").write_bytes(b"synthetic")
            (lib_dir / ".verified").write_text(
                "version=2.0.1\narchive=sherpa-onnx-v2.0.1-osx-arm64-static-lib.tar.bz2\nsha256=00\n",
                encoding="utf-8",
            )
            records = notices.native_components(libraries, manifest, lib_dir, "aarch64-apple-darwin", policy)
        self.assertEqual({r["library"]: r["status"] for r in records}, dict.fromkeys(libraries, "ok"))

    def test_embedded_files_ship_with_their_pinned_licence_texts(self):
        ws = Workspace(self)
        assets = ws.root / "assets"
        (assets / "fonts").mkdir(parents=True)
        font = b"synthetic font bytes"
        licence = "Copyright 2026 Synthetic Foundry\n\nSIL Open Font License, Version 1.1 (synthetic)\n"
        (assets / "fonts" / "Synthetic-Regular.ttf").write_bytes(font)
        (assets / "fonts" / "OFL.txt").write_bytes(licence.encode("utf-8"))
        manifest = assets / "ASSET_LICENSES.toml"

        def write(licence_id="OFL-1.1", font_sha=hashlib.sha256(font).hexdigest()):
            manifest.write_text(
                '[[asset]]\nfile = "fonts/Synthetic-Regular.ttf"\n'
                f'sha256 = "{font_sha}"\nproject = "Synthetic Sans 1.0"\nlicense = "{licence_id}"\n'
                'source = "https://example.invalid/synthetic-sans"\n'
                f'texts = [{{ file = "fonts/OFL.txt", sha256 = "{hashlib.sha256(licence.encode()).hexdigest()}" }}]\n',
                encoding="utf-8",
            )

        write()
        out = ws.root / "out"
        code, messages = notices.generate(ws.metadata(), "aarch64-apple-darwin", out,
                                          notices.Policy.load(ws.policy), ws.native, None, False, APACHE,
                                          manifest)
        self.assertEqual((code, messages), (0, []))
        text = (out / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        self.assertIn("Synthetic-Regular.ttf (embedded file): OFL-1.1", text)
        self.assertIn("SIL Open Font License, Version 1.1 (synthetic)", text)
        inventory = json.loads((out / "third-party-inventory.json").read_text(encoding="utf-8"))
        self.assertEqual([(a["file"], a["status"]) for a in inventory["embedded"]],
                         [("fonts/Synthetic-Regular.ttf", "ok")])

        # A changed file and a licence the policy does not allow both fail.
        for kwargs, detail in (({"font_sha": "0" * 64}, "is missing or changed"),
                               ({"licence_id": "GPL-3.0-only"}, "is not allowed by the policy")):
            write(**kwargs)
            code, messages = notices.generate(ws.metadata(), "aarch64-apple-darwin", out,
                                              notices.Policy.load(ws.policy), ws.native, None, True, APACHE,
                                              manifest)
            self.assertEqual(code, 1)
            self.assertIn(detail, messages[0])

    def test_repository_embedded_fonts_are_reviewed_and_allowed(self):
        policy = notices.Policy.load(REPO / "scripts" / "third-party-licenses.toml")
        records = notices.embedded_assets(notices.ASSET_MANIFEST, policy)
        self.assertEqual({r["file"]: r["status"] for r in records}, {
            "fonts/Inter-Regular.ttf": "ok", "fonts/Inter-Medium.ttf": "ok", "fonts/Inter-SemiBold.ttf": "ok",
            "fonts/Manrope-SemiBold.ttf": "ok", "fonts/Manrope-Bold.ttf": "ok"})

    def test_repository_crate_text_entries_are_pinned_and_present(self):
        policy = notices.Policy.load(REPO / "scripts" / "third-party-licenses.toml")
        for (name, version), entries in policy.texts.items():
            for entry in entries:
                with self.subTest(crate=f"{name} {version}", file=entry["file"]):
                    data = (policy.root / entry["file"]).read_bytes()
                    self.assertEqual(hashlib.sha256(data).hexdigest(), entry["sha256"])
                    self.assertTrue(entry.get("evidence"))

    def test_repository_native_manifest_covers_every_pinned_linked_library(self):
        manifest = REPO / "third_party" / "sherpa-onnx" / "NATIVE_LICENSES.toml"
        import tomllib
        libraries = {c["library"] for c in tomllib.loads(manifest.read_text(encoding="utf-8"))["component"]}
        self.assertEqual(libraries, {
            "sherpa-onnx-c-api", "sherpa-onnx-core", "kaldi-decoder-core", "sherpa-onnx-kaldifst-core",
            "sherpa-onnx-fstfar", "sherpa-onnx-fst", "kaldi-native-fbank-core", "kissfft-float",
            "onnxruntime", "ssentencepiece_core", "utf8proc"})

    def test_cli_reports_bad_metadata_as_input_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            metadata = Path(tmp) / "metadata.json"
            metadata.write_text("{not json", encoding="utf-8")
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                code = notices.main(["--target", "aarch64-apple-darwin", "--out-dir", tmp,
                                     "--metadata", str(metadata)])
            self.assertEqual(code, 2)

    def test_spdx_sbom_output_and_stale_reviewed_text_rejection(self):
        ws = Workspace(self)
        alpha = ws.crate("alpha", "MIT/Apache-2.0", {"LICENSE": MIT_TEXT}, version="1.0.0")
        ws.depend(ws.app, alpha)
        with tempfile.TemporaryDirectory() as out_dir:
            out = Path(out_dir)
            sbom_path = out / "broscribe.spdx.json"
            code, messages = notices.generate(
                ws.metadata(), "aarch64-apple-darwin", out,
                notices.Policy.load(ws.policy), ws.native, None, True, APACHE,
                sbom_spdx=sbom_path,
            )
            self.assertEqual(code, 0, messages)
            sbom = json.loads(sbom_path.read_text(encoding="utf-8"))
            self.assertEqual(sbom["spdxVersion"], "SPDX-2.3")
            alpha_pkg = next(p for p in sbom["packages"] if p["name"] == "alpha" and p["versionInfo"] == "1.0.0")
            self.assertEqual(alpha_pkg["licenseDeclared"], "MIT OR Apache-2.0")
            # Add a stale [[text]] entry for alpha 0.9.0 when only alpha 1.0.0 is present.
            review = ws.root / "alpha.txt"
            review.write_bytes(MIT_TEXT.encode("utf-8"))
            sha = hashlib.sha256(MIT_TEXT.encode("utf-8")).hexdigest()
            ws.policy.write_text(
                ws.policy.read_text(encoding="utf-8")
                + f'\n[[text]]\nname = "alpha"\nversion = "0.9.0"\nlicense = "MIT"\n'
                  f'file = "{review.name}"\nsha256 = "{sha}"\nevidence = "stale"\n',
                encoding="utf-8",
            )
            code, messages = notices.generate(
                ws.metadata(), "aarch64-apple-darwin", out,
                notices.Policy.load(ws.policy), ws.native, None, True, APACHE,
            )
            self.assertEqual(code, 1)
            self.assertTrue(any("stale reviewed [[text]]" in m for m in messages), messages)

    def test_spdx_sbom_emits_extracted_licensing_infos_for_license_refs(self):
        inventory = {
            "target": "x86_64-unknown-linux-gnu",
            "packages": [
                {
                    "name": "gpui",
                    "version": "0.3.0",
                    "source_url": "path+gpui@0.3.0",
                    "license": "Apache-2.0",
                    "declared_license": "Apache-2.0",
                },
                {
                    "name": "serde",
                    "version": "1.0.228",
                    "source_url": "https://crates.io/crates/serde/1.0.228",
                    "license": "MIT",
                    "declared_license": "MIT OR Apache-2.0",
                },
            ],
            "native": [{
                "library": "libutf8proc.a",
                "project": "utf8proc",
                "source": "https://example.invalid/utf8proc",
                "license": "MIT AND LicenseRef-utf8proc-Unicode-data",
                "sha256": "a" * 64,
            }],
            "embedded": [{
                "file": "fonts/Inter-Regular.ttf",
                "project": "Inter",
                "source": "https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip (SHA-256 0000), extras/ttf/Inter-Regular.ttf",
                "license": "OFL-1.1",
                "sha256": "b" * 64,
            }],
        }
        sbom = notices.render_spdx_sbom(
            inventory, "0.4.0",
            extracted_licenses={"LicenseRef-utf8proc-Unicode-data": "Unicode Data Files License text"},
        )
        by_name = {pkg["name"]: pkg for pkg in sbom["packages"]}
        self.assertEqual(by_name["gpui"]["downloadLocation"], "NOASSERTION")
        self.assertEqual(by_name["serde"]["downloadLocation"], "https://crates.io/crates/serde/1.0.228")
        self.assertEqual(by_name["fonts/Inter-Regular.ttf"]["downloadLocation"], "NOASSERTION")
        self.assertIn("Inter-4.1.zip", by_name["fonts/Inter-Regular.ttf"]["comment"])
        infos = sbom.get("hasExtractedLicensingInfos", [])
        self.assertEqual(len(infos), 1)
        self.assertEqual(infos[0]["licenseId"], "LicenseRef-utf8proc-Unicode-data")
        self.assertIn("Unicode Data Files License text", infos[0]["extractedText"])

    def test_shipped_text_files_prunes_skip_dirs_and_preserves_sorted_discovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = {
                "LICENSE": MIT_TEXT,
                "NOTICE": "Synthetic notice\n",
                "licenses/extra.txt": "Extra licence text\n",
                "licenses/ignored.rs": "// code file inside licenses dir\n",
                "src/lib.rs": "pub fn f() {}\n",
                "src/license.rs": "// code suffix ignored\n",
                "vendor/sub/COPYING": "Vendored copying\n",
                ".git/LICENSE": "Ignored git dir\n",
                "target/debug/LICENSE": "Ignored target dir\n",
                ".github/NOTICE": "Ignored github dir\n",
            }
            for rel, content in files.items():
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
            visited_dirs: list[str] = []
            real_walk = notices.os.walk

            def tracking_walk(top, *args, **kwargs):
                for current, dirnames, filenames in real_walk(top, *args, **kwargs):
                    visited_dirs.append(Path(current).relative_to(root).as_posix())
                    yield current, dirnames, filenames

            with mock.patch.object(notices.os, "walk", side_effect=tracking_walk):
                found = notices.shipped_text_files(root)
            expected = [
                path.relative_to(root).as_posix()
                for path in sorted(
                    root / rel
                    for rel in ("LICENSE", "NOTICE", "licenses/extra.txt", "vendor/sub/COPYING")
                )
            ]
            self.assertEqual([item.relative for item in found], expected)
            for skipped in notices.SKIP_DIRS:
                self.assertFalse(
                    any(d == skipped or d.startswith(skipped + "/") for d in visited_dirs),
                    f"os.walk descended into skipped dir {skipped}: {visited_dirs}",
                )


if __name__ == "__main__":
    unittest.main()
