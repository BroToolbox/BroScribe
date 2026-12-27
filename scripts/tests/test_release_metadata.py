"""Tests for the update manifest and envelope stages of scripts/release-metadata.py.

Bundles, archives, provenance records and signer outputs are synthetic; nothing
is signed, notarized, stored in a keychain or sent anywhere. Signatures are made
and verified by `broscribe update sign-manifest` (Rust, tested there); here they
are placeholders the envelope stage checks only for shape and agreement.
"""

from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
import zipfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

from support import load_script
from test_release_artifacts import DEV_ID, make_bundle, quiet, write_zip_entry

metadata = load_script("release-metadata.py")
verify = load_script("verify-macos-artifact.py")

NAME = "BroScribe-0.2.0-12-macos-arm64.zip"
URL = f"https://updates.example/stable/{NAME}"
NOW = datetime(2026, 11, 17, 10, 0, 0, 123456, tzinfo=timezone.utc)
SIGNING = {"authorities": [DEV_ID, "Developer ID Certification Authority"],
           "team_identifier": "SYNTH12345", "designated_requirement": "identifier x"}
# The fields of the updater's schema 2 manifest (crates/broscribe-updates/src/manifest.rs).
MANIFEST_FIELDS = {"format", "schema", "product", "channel", "version", "build", "published_at",
                   "expires_at", "artifacts"}
ARTIFACT_FIELDS = {"target", "app_id", "url", "size", "sha256", "archive", "root", "entries",
                   "installed_size"}
PUBLIC_A = "11" * 32
PUBLIC_B = "22" * 32


def zip_app(app: Path, artifact: Path, extra: tuple[tuple[str, bytes], ...] = ()) -> Path:
    with zipfile.ZipFile(artifact, "w", zipfile.ZIP_DEFLATED) as archive:
        write_zip_entry(archive, "BroScribe.app/", b"")
        for path in sorted(app.rglob("*")):
            if path.is_file():
                write_zip_entry(archive, (Path("BroScribe.app") / path.relative_to(app)).as_posix(),
                                path.read_bytes())
        for name, data in extra:
            write_zip_entry(archive, name, data)
    return artifact


def signer(public_key: str, label: str = "release-a") -> dict:
    return {"label": label, "key_id": hashlib.sha256(bytes.fromhex(public_key)).hexdigest()[:16],
            "public_key": public_key}


def signer_output(manifest_text: str, signers: list[dict]) -> dict:
    """The shape `broscribe --json update sign-manifest` prints."""
    envelope = {"format": "broscribe-update-envelope", "schema": 1, "manifest": manifest_text,
                "signatures": [{"key_id": s["key_id"], "ed25519": "ab" * 64} for s in signers]}
    return {"envelope": json.dumps(envelope), "signers": signers}


class ManifestTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.dist = self.root / "dist"
        self.dist.mkdir()
        self.app = make_bundle(self.root)
        self.artifact = zip_app(self.app, self.dist / NAME)

    def record(self, **changes) -> dict:
        record = metadata.provenance(self.artifact, self.app, SIGNING, "synthetic-id", "Accepted", self.dist)
        record.update(changes)
        return record

    def manifest(self, record=None, url=URL, channel="stable", days=30) -> dict:
        return metadata.release_manifest(self.artifact, record or self.record(), url, channel, days, NOW)

    def refused(self, message: str, **kwargs) -> None:
        with self.assertRaises(metadata.MetadataError) as caught:
            self.manifest(**kwargs)
        self.assertIn(message, str(caught.exception))

    def test_manifest_describes_the_stapled_artifact_in_the_updater_schema(self):
        manifest = self.manifest()
        self.assertEqual(set(manifest), MANIFEST_FIELDS)
        self.assertEqual(len(manifest["artifacts"]), 1)
        artifact = manifest["artifacts"][0]
        self.assertEqual(set(artifact), ARTIFACT_FIELDS)
        with zipfile.ZipFile(self.artifact) as archive:
            problems, entries, installed = verify.archive_layout(archive)
        self.assertEqual(problems, [])
        self.assertEqual(
            (manifest["format"], manifest["schema"], manifest["product"], manifest["channel"],
             manifest["version"], manifest["build"]),
            ("broscribe-release-manifest", 2, "BroScribe", "stable", "0.2.0", 12))
        self.assertEqual(manifest["published_at"], "2026-11-17T10:00:00Z")
        self.assertEqual(manifest["expires_at"], "2026-12-17T10:00:00Z")
        self.assertEqual(artifact, {
            "target": "aarch64-apple-darwin", "app_id": "org.broscribe.BroScribe", "url": URL,
            "size": self.artifact.stat().st_size,
            "sha256": hashlib.sha256(self.artifact.read_bytes()).hexdigest(),
            "archive": "zip", "root": "BroScribe.app", "entries": entries, "installed_size": installed})

    def test_cli_writes_the_manifest_from_the_provenance_file(self):
        provenance = self.dist / "record.provenance.json"
        provenance.write_text(json.dumps(self.record()))
        out = self.root / "manifest.json"
        code, err = quiet(metadata.main, ["manifest", "--artifact", str(self.artifact), "--provenance",
                                          str(provenance), "--url", URL, "--channel", "beta",
                                          "--expires-days", "7", "--out", str(out)])
        self.assertEqual(code, 0, err)
        raw = out.read_bytes()
        manifest = json.loads(raw)
        self.assertEqual(raw, json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode())
        self.assertEqual(manifest["channel"], "beta")
        published = datetime.fromisoformat(manifest["published_at"].replace("Z", "+00:00"))
        expires = datetime.fromisoformat(manifest["expires_at"].replace("Z", "+00:00"))
        self.assertEqual(expires - published, timedelta(days=7))

    def test_artifact_manifest_checks_all_expected_provenance_fields(self):
        record = self.record()
        provenance = self.artifact.with_suffix(".provenance.json")
        provenance.write_text(json.dumps(record))
        out = self.root / "manifest.json"
        args = ["manifest", "--artifact", str(self.artifact), "--provenance", str(provenance),
                "--url", URL, "--out", str(out)]
        for flag, mismatch in (("--expected-version", "0.3.0"), ("--expected-build", "13"),
                               ("--expected-commit", "0" * 40), ("--expected-cargo-lock", str(provenance))):
            with self.subTest(flag=flag):
                code, err = quiet(metadata.main, [*args, flag, mismatch])
                self.assertEqual(code, 1, err)
                self.assertFalse(out.exists())
        code, err = quiet(metadata.main, [*args, "--expected-version", record["version"],
                                          "--expected-build", str(record["build"]),
                                          "--expected-commit", record["git"]["commit"],
                                          "--expected-cargo-lock", str(self.root / "Cargo.lock")])
        self.assertEqual(code, 0, err)
        self.assertTrue(out.is_file())

    def test_parser_errors_are_reported(self):
        provenance = self.root / "broken.provenance.json"
        provenance.write_text("{not json")
        code, err = quiet(metadata.main, ["manifest", "--artifact", str(self.artifact), "--provenance",
                                          str(provenance), "--url", URL, "--channel", "stable",
                                          "--expires-days", "30", "--out", str(self.root / "m.json")])
        self.assertEqual(code, 1)
        self.assertIn("release-metadata manifest: Expecting property name", err)
        self.assertFalse((self.root / "m.json").exists())

    def test_only_a_notarized_stapled_developer_id_artifact_gets_a_manifest(self):
        record = self.record()
        self.refused("not notarized and stapled", record=record | {"notarization": {
            "submission_id": "synthetic-id", "status": "Accepted", "stapled": False}})
        self.refused("not notarized and stapled", record=record | {"notarization": {
            "submission_id": "synthetic-id", "status": "Invalid", "stapled": True}})
        self.refused("Developer ID", record=record | {"signing": {"authorities": ["Apple Development: X"]}})
        self.refused("not schema 1", record=record | {"schema": 2})

    def test_the_artifact_must_still_match_its_provenance(self):
        record = self.record()
        self.refused("describes", record=record | {"artifact": record["artifact"] | {"name": "Other.zip"}})
        self.refused("entry count", record=record | {"artifact": record["artifact"] | {"entries": 1}})
        with self.artifact.open("ab") as handle:
            handle.write(b"tampered")
        self.refused("size or SHA-256", record=record)

    def test_a_zip_the_updater_would_refuse_gets_no_manifest(self):
        for extra in (
            (("BroScribe.app/Contents/._Info.plist", b"x"),),
            (("Other.app/x", b"x"),),
        ):
            with self.subTest(extra=extra):
                zip_app(self.app, self.artifact, extra)
                with self.assertRaises(metadata.MetadataError):
                    self.manifest(record=self.record())

    def test_release_fields_follow_the_updater_rules(self):
        record = self.record()
        for url, message in (("http://updates.example/" + NAME, "https"),
                             ("https://user@updates.example/" + NAME, "credentials"),
                             (URL + "#x", "fragment"),
                             ("https://updates.example/other.zip", f"end in /{NAME}"),
                             ("https://updates.example/a b/" + NAME, "whitespace")):
            with self.subTest(url=url):
                self.refused(message, record=record, url=url)
        self.refused("channel", record=record, channel="Stable")
        self.refused("expire", record=record, days=0)
        self.refused("expire", record=record, days=366)
        self.refused("MAJOR.MINOR.PATCH", record=record | {"version": "0.02.0"})
        self.refused("positive integer", record=record | {"build": True})

    def test_release_notes_dir_populates_schema_2_i18n_and_english_fallback(self):
        notes_dir = self.root / "release-notes" / "0.2.0"
        notes_dir.mkdir(parents=True)
        (notes_dir / "en.md").write_text(
            "- Faster local transcription.\n"
            "- Cleaner meeting exports.\n\n"
            "BroScribe also improves reconnect stability.\n",
            encoding="utf-8",
        )
        (notes_dir / "pt-BR.md").write_text(
            "- Transcrição local mais rápida.\n"
            "- Exportações de reunião mais limpas.\n",
            encoding="utf-8",
        )
        (notes_dir / "fr.md").write_text(
            "* Transcription locale plus rapide.\n"
            "* Exports de réunion plus propres.\n",
            encoding="utf-8",
        )

        provenance = self.dist / "record.provenance.json"
        provenance.write_text(json.dumps(self.record()), encoding="utf-8")
        out = self.root / "manifest-i18n.json"
        code, err = quiet(metadata.main, [
            "manifest", "--artifact", str(self.artifact), "--provenance", str(provenance),
            "--url", URL, "--channel", "stable", "--expires-days", "30",
            "--release-notes-dir", str(notes_dir), "--out", str(out),
        ])
        self.assertEqual(code, 0, err)
        manifest = json.loads(out.read_bytes())
        self.assertEqual(manifest["schema"], 2)
        self.assertEqual(
            manifest["release_notes"],
            "- Faster local transcription.\n- Cleaner meeting exports.\n\nBroScribe also improves reconnect stability.",
        )
        self.assertEqual(set(manifest["release_notes_i18n"]), {"en", "pt-BR", "fr"})
        self.assertEqual(
            manifest["release_notes_i18n"]["en"]["highlights"],
            ["Faster local transcription.", "Cleaner meeting exports."],
        )
        self.assertEqual(
            manifest["release_notes_i18n"]["fr"]["highlights"],
            ["Transcription locale plus rapide.", "Exports de réunion plus propres."],
        )

        # Separate --release-notes-file overrides flat release_notes while keeping release_notes_i18n.
        custom_notes = self.root / "custom.md"
        custom_notes.write_text("Custom flat fallback notes.\n", encoding="utf-8")
        out2 = self.root / "manifest-i18n-custom.json"
        code, err = quiet(metadata.main, [
            "manifest", "--artifact", str(self.artifact), "--provenance", str(provenance),
            "--url", URL, "--channel", "stable", "--expires-days", "30",
            "--release-notes-dir", str(notes_dir), "--release-notes-file", str(custom_notes),
            "--out", str(out2),
        ])
        self.assertEqual(code, 0, err)
        manifest2 = json.loads(out2.read_bytes())
        self.assertEqual(manifest2["release_notes"], "Custom flat fallback notes.")
        self.assertEqual(set(manifest2["release_notes_i18n"]), {"en", "pt-BR", "fr"})

        # CLI release-notes validator accepts both --dir and --root.
        code, err = quiet(metadata.main, ["release-notes", "--dir", str(notes_dir)])
        self.assertEqual(code, 0, err)
        code, err = quiet(metadata.main, ["release-notes", "--root", str(self.root / "release-notes")])
        self.assertEqual(code, 0, err)

    def test_localized_release_notes_validator_rejects_invalid_files(self):
        bad_cases = [
            ("empty", "   \n"),
            ("zero highlights", "Plain paragraph with no leading bullet.\n"),
            ("four highlights", "- One\n- Two\n- Three\n- Four\n"),
            ("PR number", "- Faster startup (#123)\n"),
            ("bare PR number", "- Fixes #42\n"),
            ("NBR marker", "- [NBR] Smaller HTTP headers\n"),
            ("bold scope prefix", "- **UI:** Cleaner layout\n"),
            ("markdown link", "- Read the [guide](https://example.invalid/doc)\n"),
            ("control char", "- Bad\x00byte\n"),
            ("tab in highlight", "- Bad\ttab\n"),
            ("missing blank line before body", "- Highlight one\nExtra paragraph directly underneath.\n"),
            ("too long highlight", "- " + ("a" * 181) + "\n"),
            ("oversized body", "- Short highlight\n\n" + ("b" * (16 * 1024 + 1)) + "\n"),
            ("untranslated marker", "- Short highlight\n\n<!-- TODO: translate -->\n"),
        ]
        for label, content in bad_cases:
            with self.subTest(case=label):
                with self.assertRaises(metadata.MetadataError):
                    metadata.parse_localized_release_note(content, label=label)

        # Untranslated marker is accepted only when allow_untranslated=True.
        parsed_starter = metadata.parse_localized_release_note(
            "- Short highlight\n\n<!-- TODO: translate -->\n",
            label="starter",
            allow_untranslated=True,
        )
        self.assertEqual(parsed_starter["highlights"], ["Short highlight"])

        # Missing locale file fails closed.
        missing_dir = self.root / "release-notes-missing" / "0.2.0"
        missing_dir.mkdir(parents=True)
        (missing_dir / "en.md").write_text("- One\n", encoding="utf-8")
        (missing_dir / "pt-BR.md").write_text("- Um\n", encoding="utf-8")
        with self.assertRaises(metadata.MetadataError):
            metadata.load_localized_release_notes(missing_dir)

        # Stray file and case mismatch fail closed.
        stray_dir = self.root / "release-notes-stray" / "0.2.0"
        stray_dir.mkdir(parents=True)
        (stray_dir / "en.md").write_text("- One\n", encoding="utf-8")
        (stray_dir / "pt-BR.md").write_text("- Um\n", encoding="utf-8")
        (stray_dir / "fr.md").write_text("- Un\n", encoding="utf-8")
        (stray_dir / "extra.md").write_text("- Extra\n", encoding="utf-8")
        with self.assertRaisesRegex(metadata.MetadataError, "unexpected: extra.md"):
            metadata.load_localized_release_notes(stray_dir)

        case_dir = self.root / "release-notes-case" / "0.2.0"
        case_dir.mkdir(parents=True)
        (case_dir / "en.md").write_text("- One\n", encoding="utf-8")
        (case_dir / "pt-br.md").write_text("- Um\n", encoding="utf-8")
        (case_dir / "fr.md").write_text("- Un\n", encoding="utf-8")
        with self.assertRaises(metadata.MetadataError):
            metadata.load_localized_release_notes(case_dir)

        # Symlinked notes_dir fails closed.
        real_dir = self.root / "release-notes-real" / "0.2.0"
        real_dir.mkdir(parents=True)
        (real_dir / "en.md").write_text("- One\n", encoding="utf-8")
        (real_dir / "pt-BR.md").write_text("- Um\n", encoding="utf-8")
        (real_dir / "fr.md").write_text("- Un\n", encoding="utf-8")
        symlink_dir = self.root / "release-notes-link"
        symlink_dir.symlink_to(real_dir)
        with self.assertRaisesRegex(metadata.MetadataError, "symlink"):
            metadata.load_localized_release_notes(symlink_dir)

        # Existing symlinked release-notes root fails closed everywhere.
        root_link = self.root / "release-notes-root-link"
        root_link.symlink_to(self.root / "release-notes-real")
        with self.assertRaisesRegex(metadata.MetadataError, "symlink"):
            metadata.validate_release_notes_root(root_link)
        with self.assertRaisesRegex(metadata.MetadataError, "symlink"):
            metadata.load_localized_release_notes(root_link / "0.2.0")

        # Dangling symlinked release-notes root fails closed even without --require-version.
        dangling_root = self.root / "release-notes-dangling-root"
        dangling_root.symlink_to(self.root / "does-not-exist")
        with self.assertRaisesRegex(metadata.MetadataError, "symlink"):
            metadata.validate_release_notes_root(dangling_root)
        with self.assertRaisesRegex(metadata.MetadataError, "symlink"):
            metadata.load_localized_release_notes(dangling_root / "0.2.0")

        # --require-version fails if the version directory or root is missing.
        with self.assertRaisesRegex(metadata.MetadataError, "missing required"):
            metadata.validate_release_notes_root(self.root / "no-such-root", require_version="0.7.0")
        with self.assertRaisesRegex(metadata.MetadataError, "missing required"):
            metadata.validate_release_notes_root(self.root / "release-notes-real", require_version="0.7.0")
        self.assertEqual(
            metadata.validate_release_notes_root(self.root / "release-notes-real", require_version="0.2.0"),
            ["0.2.0"],
        )

    def test_bcp47_locale_tag_validation_matches_rust_rules(self):
        for valid in [
            "en",
            "pt-BR",
            "fr",
            "fil",
            "es-419",
            "zh-Hans",
            "zh-Hant-TW",
            "zh-Hans-419",
            "sr-Cyrl-RS",
        ]:
            with self.subTest(valid=valid):
                cleaned = metadata.validate_release_notes_i18n(
                    {valid: {"highlights": ["One"], "body": "- One"}}
                )
                self.assertIn(valid, cleaned)

        for invalid in [
            "",
            "e",
            "engl",
            "EN",
            "en-",
            "-en",
            "en_US",
            "en/US",
            "en--US",
            "en-x",
            "en-1",
            "en-12",
            "en-1234",
            "en-us",
            "en-US-US",
            "zh-hans",
            "zh-HANS",
            "zh-Hans-Hant",
            "zh-TW-Hans",
            "en-US-x-priv",
            "en-123456789",
        ]:
            with self.subTest(invalid=invalid):
                with self.assertRaises(metadata.MetadataError):
                    metadata.validate_release_notes_i18n(
                        {invalid: {"highlights": ["One"], "body": "- One"}}
                    )


class EnvelopeTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.text = json.dumps({"format": "broscribe-release-manifest", "build": 12}, indent=2) + "\n"

    def refused(self, signed, message: str, trusted=(PUBLIC_A,)) -> None:
        with self.assertRaises(metadata.MetadataError) as caught:
            metadata.release_envelope(signed, self.text, list(trusted))
        self.assertIn(message, str(caught.exception))

    def test_the_signed_envelope_is_written_exactly(self):
        signed = signer_output(self.text, [signer(PUBLIC_A)])
        manifest, signed_path, out = self.root / "m.json", self.root / "signed.json", self.root / "e.json"
        manifest.write_bytes(self.text.encode())
        signed_path.write_text(json.dumps(signed, indent=2))
        code, err = quiet(metadata.main, ["envelope", "--manifest", str(manifest), "--signed", str(signed_path),
                                          "--trusted-key", PUBLIC_B, "--trusted-key", PUBLIC_A,
                                          "--out", str(out)])
        self.assertEqual(code, 0, err)
        self.assertEqual(out.read_bytes(), signed["envelope"].encode())

    def test_unsigned_or_tampered_envelopes_are_refused(self):
        signed = signer_output(self.text, [signer(PUBLIC_A)])
        envelope = json.loads(signed["envelope"])
        self.refused(signed | {"envelope": json.dumps(envelope | {"signatures": []})}, "unsigned")
        self.refused(signed | {"envelope": json.dumps(envelope | {"manifest": self.text.rstrip()})},
                     "carry this manifest exactly")
        self.refused(signed_output_with(envelope, ed25519="AB" * 64, signers=signed["signers"]), "128 hex")
        self.refused(signed | {"envelope": json.dumps(envelope | {"extra": 1})}, "exactly format")
        self.refused(signed | {"envelope": "{"}, "envelope: Expecting property name")

    def test_signers_must_match_the_signatures_and_include_a_pinned_key(self):
        self.refused(signer_output(self.text, [signer(PUBLIC_B)]), "pins", trusted=(PUBLIC_A,))
        self.refused(signer_output(self.text, [signer(PUBLIC_A)]), "--trusted-key", trusted=())
        self.refused(signer_output(self.text, [signer(PUBLIC_A)]), "64 lowercase", trusted=("AB" * 32,))
        signed = signer_output(self.text, [signer(PUBLIC_A)])
        self.refused(signed | {"signers": [signer(PUBLIC_A) | {"key_id": "0" * 16}]}, "matching key ID")
        self.refused(signed | {"signers": [signer(PUBLIC_A), signer(PUBLIC_B, "release-b")]}, "differ")
        self.refused({"envelope": signed["envelope"]}, "{envelope, signers}")
        overlap = signer_output(self.text, [signer(PUBLIC_B, "new"), signer(PUBLIC_A, "old")])
        self.assertEqual(metadata.release_envelope(overlap, self.text, [PUBLIC_A]), overlap["envelope"])

    def test_a_failed_signing_run_is_reported_and_writes_nothing(self):
        manifest, signed_path, out = self.root / "m.json", self.root / "signed.json", self.root / "e.json"
        manifest.write_bytes(self.text.encode())
        signed_path.write_text(json.dumps({"error": {
            "code": "update_signing_key_invalid",
            "message": "the secret store entry for release key release-a is not a release key"}}))
        code, err = quiet(metadata.main, ["envelope", "--manifest", str(manifest), "--signed", str(signed_path),
                                          "--trusted-key", PUBLIC_A, "--out", str(out)])
        self.assertEqual(code, 1)
        self.assertIn("signing failed: update_signing_key_invalid", err)
        self.assertFalse(out.exists())


def signed_output_with(envelope: dict, ed25519: str, signers: list[dict]) -> dict:
    changed = envelope | {"signatures": [s | {"ed25519": ed25519} for s in envelope["signatures"]]}
    return {"envelope": json.dumps(changed), "signers": signers}


if __name__ == "__main__":
    unittest.main()
