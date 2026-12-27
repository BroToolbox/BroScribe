#!/usr/bin/env python3
"""Release metadata for verified BroScribe artifacts.

Subcommands (all offline; none reads credentials):

  icon --out DIR.iconset
      Copy BroScribe's app icon (the mascot's tile, rendered from the design
      system into crates/broscribe-app/assets/brand/AppIcon.iconset) as the
      PNG sizes `iconutil -c icns` expects.

  build-info --out FILE --version V --build N --target T --git-commit C
             --git-dirty true|false --rustc S --cargo S --cargo-lock FILE
             --sherpa-archive A --sherpa-sha256 H --profile P --copyright S
      Validate and write Contents/Resources/build-info.json. N, the
      CFBundleVersion, is an integer from 1 to 999999999 (at most 9 digits).

  notary-log --in RAW.json --out SANITIZED.json [--redact TEXT ...]
      Keep only the diagnostic fields of an Apple notarization log and redact
      the given strings (builder paths, user names) and e-mail addresses.

  provenance --artifact ZIP --app APP --signing-json FILE --submission-id ID
             --notary-status S [--dist-dir DIR]
             [--disk-image DMG --disk-image-json FILE]
      Write <artifact-stem>.provenance.json and <artifact>.sha256 beside the
      artifact, refusing a build number that does not increase over another
      commit's provenance already in the dist folder. With --disk-image, the
      record also describes the signed, notarized and stapled <stem>.dmg
      (`disk_image`: name, size, SHA-256, format, signer and notarization, as
      reported by scripts/package-macos-dmg.sh in FILE). The ZIP fields are
      unchanged and the DMG never enters an update manifest.

  assets --tag vMAJOR.MINOR.PATCH|nightly [--version MAJOR.MINOR.PATCH] [--envelope] FILE ...
      Check that FILEs (packages/<label…>/<name>, plus broscribe-update.json
      with --envelope) are exactly one release's assets: three files for each
      of the four packages, and the DMG and its .sha256 for a notarized macOS
      package (none for an ad-hoc preview). 12 or 14 assets, 13 or 15 with
      the envelope. `--tag nightly` requires `--version`.

  manifest --artifact ZIP --provenance FILE --url URL --channel C
           --expires-days N [--release-notes-dir DIR] --out FILE
      Write the updater's release manifest (schema 2, unsigned) for a
      notarized, stapled artifact whose provenance it re-checks: size,
      SHA-256, updater archive layout, entry count and installed size.

  manifest --packages DIR --tag vMAJOR.MINOR.PATCH|nightly
           [--channel stable|nightly] [--expected-version MAJOR.MINOR.PATCH]
           [--expires-days N] [--release-notes-dir DIR] --out FILE
      Write one combined manifest (schema 2) for the four verified GitHub
      release packages. Ad-hoc macOS previews are omitted. `--channel nightly`
      requires `--tag nightly` and `--expected-version`. Expiry defaults to
      90 days.

  release-notes --dir DIR | --root DIR
      Validate localized release notes (`en.md`, `pt-BR.md`, `fr.md`) in DIR
      (or every version directory under ROOT).

  envelope --manifest FILE --signed FILE --trusted-key HEX [...] --out FILE
      Check the output of `broscribe --json update sign-manifest` (which
      signs with keys from the platform secret store and verifies the
      envelope before printing it) against the manifest and the public keys
      clients pin, then write the envelope exactly as signed.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import plistlib
import re
import struct
import sys
import tarfile
import zipfile
from datetime import datetime, timedelta, timezone
from pathlib import Path


class MetadataError(Exception):
    pass


# ------------------------------------------------------------------- icon

ICONSET = {
    "icon_16x16.png": 16, "icon_16x16@2x.png": 32,
    "icon_32x32.png": 32, "icon_32x32@2x.png": 64,
    "icon_128x128.png": 128, "icon_128x128@2x.png": 256,
    "icon_256x256.png": 256, "icon_256x256@2x.png": 512,
    "icon_512x512.png": 512, "icon_512x512@2x.png": 1024,
}
# The mascot's app-icon tile on Apple's icon grid, rendered from the design
# system's source by `cargo run -p broscribe-app --example render_brand`.
ICON_SOURCE = Path(__file__).resolve().parent.parent / "crates" / "broscribe-app" / "assets" / "brand" / "AppIcon.iconset"


def png_size(data: bytes) -> tuple[int, int]:
    """Width and height of an RGBA PNG; refuses anything else."""
    if data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise MetadataError("not a PNG")
    width, height, depth, colour = struct.unpack(">IIBB", data[16:26])
    if (depth, colour) != (8, 6):
        raise MetadataError("the icon must be 8-bit RGBA")
    return width, height


def write_iconset(out: Path, source: Path = ICON_SOURCE) -> None:
    """Copy the committed icon PNGs into `out`, checking every size
    `iconutil -c icns` expects is there at its pixel size."""
    if out.suffix != ".iconset":
        raise MetadataError("the icon folder must end in .iconset (iconutil requires it)")
    images = {}
    for name, size in ICONSET.items():
        path = source / name
        try:
            data = path.read_bytes()
        except OSError:
            raise MetadataError(f"{name} is missing from {source.name}; run the render_brand example") from None
        if png_size(data) != (size, size):
            raise MetadataError(f"{name} is not {size}x{size} pixels")
        images[name] = data
    out.mkdir(parents=True, exist_ok=True)
    for name, data in images.items():
        (out / name).write_bytes(data)


# ------------------------------------------------------------- build info

VERSION = re.compile(r"\d+\.\d+\.\d+")
COMMIT = re.compile(r"[0-9a-f]{40}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def build_info(args) -> dict:
    if not VERSION.fullmatch(args.version):
        raise MetadataError(f"marketing version must be MAJOR.MINOR.PATCH, got {args.version!r}")
    if not re.fullmatch(r"[1-9][0-9]{0,8}", args.build):
        raise MetadataError(f"build number must be an integer from 1 to 999999999 (at most 9 digits), got {args.build!r}")
    if not COMMIT.fullmatch(args.git_commit):
        raise MetadataError(f"git commit must be a full SHA-1, got {args.git_commit!r}")
    if args.git_dirty not in ("true", "false"):
        raise MetadataError("--git-dirty must be true or false")
    if not re.fullmatch(r"[0-9a-f]{64}", args.sherpa_sha256):
        raise MetadataError("--sherpa-sha256 must be a SHA-256")
    if not args.copyright.startswith("Copyright "):
        raise MetadataError("copyright line must start with 'Copyright '")
    return {
        "schema": 1,
        "product": "BroScribe",
        "version": args.version,
        "build": int(args.build),
        "target": args.target,
        "profile": args.profile,
        "git": {"commit": args.git_commit, "dirty": args.git_dirty == "true"},
        "toolchain": {"rustc": args.rustc, "cargo": args.cargo},
        "cargo_lock_sha256": sha256_file(args.cargo_lock),
        "sherpa_onnx": {"archive": args.sherpa_archive, "sha256": args.sherpa_sha256},
        "copyright": args.copyright,
    }


# ------------------------------------------------------------ notary log

NOTARY_FIELDS = ("jobId", "status", "statusSummary", "statusCode", "archiveFilename", "uploadDate", "sha256")
ISSUE_FIELDS = ("severity", "code", "path", "message", "docUrl", "architecture")
EMAIL = re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")


def sanitize_notary_log(raw: dict, redact: list[str]) -> dict:
    secrets = sorted({r for r in redact if r and len(r) >= 3}, key=len, reverse=True)

    def clean(value):
        if isinstance(value, str):
            for secret in secrets:
                value = value.replace(secret, "<redacted>")
            return EMAIL.sub("<redacted-email>", value)
        if isinstance(value, (int, float, bool)) or value is None:
            return value
        return clean(json.dumps(value, sort_keys=True))

    out = {key: clean(raw[key]) for key in NOTARY_FIELDS if key in raw}
    issues = raw.get("issues") or []
    out["issues"] = [{key: clean(issue[key]) for key in ISSUE_FIELDS if key in issue}
                     for issue in issues if isinstance(issue, dict)]
    return out


# ------------------------------------------------------------- provenance


def archive_counts(artifact: Path) -> dict:
    """The updater manifest's `entries` (every ZIP entry, folders included) and
    `installed_size` (file sizes plus symlink target lengths)."""
    with zipfile.ZipFile(artifact) as archive:
        infos = archive.infolist()
    return {"entries": len(infos), "installed_size": sum(i.file_size for i in infos if not i.is_dir())}


def read_plist(path: Path) -> dict:
    with path.open("rb") as handle:
        return plistlib.load(handle)


def provenance(artifact: Path, app: Path, signing: dict, submission_id: str, notary_status: str,
               dist_dir: Path) -> dict:
    if notary_status != "Accepted":
        raise MetadataError(f"notarization status is {notary_status!r}, not Accepted")
    info = read_plist(app / "Contents" / "Info.plist")
    build = json.loads((app / "Contents" / "Resources" / "build-info.json").read_text())
    inventory_path = app / "Contents" / "Resources" / "third-party-inventory.json"
    inventory = json.loads(inventory_path.read_text())
    if str(build["build"]) != info.get("CFBundleVersion") or build["version"] != info.get("CFBundleShortVersionString"):
        raise MetadataError("Info.plist version/build disagree with build-info.json")
    if build["git"]["dirty"]:
        raise MetadataError("refusing provenance for a build from a modified working tree")
    if not inventory.get("complete"):
        raise MetadataError("refusing provenance: the third-party licence inventory is incomplete")
    for other in sorted(dist_dir.glob("*.provenance.json")):
        previous = json.loads(other.read_text())
        if previous.get("git", {}).get("commit") != build["git"]["commit"] and previous.get("build", 0) >= build["build"]:
            raise MetadataError(f"build number {build['build']} does not increase over {other.name} "
                                f"(build {previous.get('build')})")
    return {
        "schema": 1,
        "artifact": {"name": artifact.name, "sha256": sha256_file(artifact), "size": artifact.stat().st_size,
                     **archive_counts(artifact)},
        "product": build["product"],
        "version": build["version"],
        "build": build["build"],
        "target": build["target"],
        "bundle_identifier": info.get("CFBundleIdentifier"),
        "git": build["git"],
        "toolchain": build["toolchain"],
        "cargo_lock_sha256": build["cargo_lock_sha256"],
        "sherpa_onnx": build["sherpa_onnx"],
        "third_party_inventory_sha256": sha256_file(inventory_path),
        "signing": {key: signing[key] for key in ("authorities", "team_identifier", "designated_requirement")},
        "notarization": {"submission_id": submission_id, "status": notary_status, "stapled": True},
    }


# The one disk image format: UDIF lzfse-compressed (macOS 10.11+, below the
# app's 14.2 minimum) holding an APFS volume.
DISK_IMAGE_FORMAT = "ULFO"
DISK_IMAGE_FILESYSTEM = "APFS"


def disk_image_problems(image, app_signing, team: str | None = None) -> list[str]:
    """What is wrong with a disk image's signer, notarization and format
    fields: the report scripts/package-macos-dmg.sh writes, or the provenance
    `disk_image` read back by verify-macos-artifact.py. A non-empty team equal
    to the app's (and to `team` when given), a Developer ID Application
    authority, an Accepted and stapled notarization with a submission id, and
    ULFO with APFS."""
    if not isinstance(image, dict):
        return ["the disk image record is not a JSON object"]
    signing = image.get("signing") if isinstance(image.get("signing"), dict) else {}
    notarization = image.get("notarization") if isinstance(image.get("notarization"), dict) else {}
    app_team = app_signing.get("team_identifier") if isinstance(app_signing, dict) else None
    problems = []
    authorities = signing.get("authorities")
    if not isinstance(authorities, list) or not any(
            isinstance(a, str) and a.startswith("Developer ID Application:") for a in authorities):
        problems.append("the disk image is not signed by a Developer ID Application")
    image_team = signing.get("team_identifier")
    if not isinstance(image_team, str) or not image_team:
        problems.append("the disk image has no signing team")
    elif image_team != app_team:
        problems.append("the disk image and the app are signed by different teams")
    elif team is not None and image_team != team:
        problems.append(f"the disk image is signed by team {image_team}, not {team}")
    if notarization.get("status") != "Accepted" or notarization.get("stapled") is not True:
        problems.append("the disk image is not notarized and stapled")
    submission = notarization.get("submission_id")
    if not isinstance(submission, str) or not submission:
        problems.append("the disk image has no notarization submission id")
    if (image.get("format"), image.get("filesystem")) != (DISK_IMAGE_FORMAT, DISK_IMAGE_FILESYSTEM):
        problems.append(f"the disk image must be {DISK_IMAGE_FORMAT} with {DISK_IMAGE_FILESYSTEM}")
    return problems


def disk_image_record(dmg: Path, artifact: Path, report: dict, app_signing: dict) -> dict:
    """The provenance `disk_image` for a signed, notarized and stapled DMG,
    from the report scripts/package-macos-dmg.sh writes after stapling."""
    expected = artifact.name.removesuffix(".zip") + ".dmg"
    if dmg.name != expected:
        raise MetadataError(f"the disk image must be named {expected}, not {dmg.name}")
    if not isinstance(report, dict):
        raise MetadataError("the disk image report is not a JSON object")
    problems = disk_image_problems(report, app_signing)
    if problems:
        raise MetadataError(problems[0])
    signing, notarization = report["signing"], report["notarization"]
    authorities, submission = signing["authorities"], notarization["submission_id"]
    return {
        "name": dmg.name, "sha256": sha256_file(dmg), "size": dmg.stat().st_size,
        "format": DISK_IMAGE_FORMAT, "filesystem": DISK_IMAGE_FILESYSTEM,
        "signing": {"authorities": authorities, "team_identifier": signing["team_identifier"]},
        "notarization": {"submission_id": submission, "status": "Accepted", "stapled": True},
    }


def write_provenance(args) -> None:
    signing = json.loads(args.signing_json.read_text())
    if not any(a.startswith("Developer ID Application:") for a in signing.get("authorities", [])):
        raise MetadataError("signing authority is not Developer ID Application")
    if (args.disk_image is None) != (args.disk_image_json is None):
        raise MetadataError("--disk-image and --disk-image-json go together")
    record = provenance(args.artifact, args.app, signing, args.submission_id, args.notary_status, args.dist_dir)
    if args.disk_image is not None:
        record["disk_image"] = disk_image_record(args.disk_image, args.artifact,
                                                 json.loads(args.disk_image_json.read_text()), signing)
    stem = args.artifact.name.removesuffix(".zip")
    (args.dist_dir / f"{stem}.provenance.json").write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
    (args.dist_dir / f"{args.artifact.name}.sha256").write_text(f"{record['artifact']['sha256']}  {args.artifact.name}\n")


# -------------------------------------------------------- update manifest

MANIFEST_FORMAT = "broscribe-release-manifest"
ENVELOPE_FORMAT = "broscribe-update-envelope"
# The updater's version rule: MAJOR.MINOR.PATCH, no leading zeros, nothing else.
RELEASE_VERSION = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
CHANNEL = re.compile(r"[a-z0-9-]{1,32}")
TARGET = re.compile(r"[A-Za-z0-9_-]{1,64}")
LOWER_HEX = re.compile(r"[0-9a-f]*")
MAX_EXPIRY_DAYS = 365
RELEASE_NOTE_LOCALES = ("en", "pt-BR", "fr")
MAX_RELEASE_NOTE_LOCALES = 16
MAX_RELEASE_NOTE_HIGHLIGHTS = 3
MAX_RELEASE_NOTE_HIGHLIGHT_CHARS = 180
MAX_RELEASE_NOTE_HIGHLIGHT_BYTES = 512
MAX_RELEASE_NOTE_BODY_BYTES = 16 * 1024
MAX_RELEASE_NOTES_TOTAL_BYTES = 64 * 1024
LOCALE_TAG_RE = re.compile(r"[a-z]{2,3}(?:-[A-Z][a-z]{3})?(?:-(?:[A-Z]{2}|[0-9]{3}))?")
PR_NUMBER_RE = re.compile(r"#\d+")
NBR_TAG_RE = re.compile(r"\[NBR\]", re.IGNORECASE)
BOLD_SCOPE_PREFIX_RE = re.compile(r"\*\*[^*\n]+:\*\*")
MARKDOWN_LINK_RE = re.compile(r"\[[^\]\n]+\]\([^)\n]+\)")
UNTRANSLATED_MARKER = "<!-- TODO: translate -->"
UNTRANSLATED_MARKER_RE = re.compile(r"<!--\s*TODO:\s*translate\b.*?-->", re.IGNORECASE | re.DOTALL)


def _has_disallowed_control(text: str, *, allow_multiline: bool) -> bool:
    for ch in text:
        code = ord(ch)
        if code < 0x20:
            if allow_multiline and ch in ("\n", "\t"):
                continue
            return True
        if 0x7F <= code <= 0x9F:
            return True
    return False


def parse_localized_release_note(
    text: str,
    *,
    label: str = "release notes",
    allow_untranslated: bool = False,
) -> dict:
    """Parse and validate one localized release notes Markdown file.

    Format: 1 to 3 leading highlight bullets (`- ` or `* `), optionally followed
    by a blank line and extra plain UTF-8 paragraphs for Settings > Updates.
    """
    if not isinstance(text, str):
        raise MetadataError(f"{label}: release notes must be UTF-8 text")
    normalized = text.replace("\r\n", "\n")
    if _has_disallowed_control(normalized, allow_multiline=True):
        raise MetadataError(f"{label}: contains disallowed control characters")
    body = normalized.strip()
    if not body:
        raise MetadataError(f"{label}: release notes file is empty")
    if len(body.encode("utf-8")) > MAX_RELEASE_NOTE_BODY_BYTES:
        raise MetadataError(f"{label}: release notes exceed {MAX_RELEASE_NOTE_BODY_BYTES} bytes")
    if not allow_untranslated and UNTRANSLATED_MARKER_RE.search(body):
        raise MetadataError(
            f"{label}: contains untranslated placeholder marker ({UNTRANSLATED_MARKER}); "
            "translate and remove the marker before releasing"
        )
    if PR_NUMBER_RE.search(body):
        raise MetadataError(f"{label}: PR numbers (#123) are not allowed in localized release notes")
    if NBR_TAG_RE.search(body):
        raise MetadataError(f"{label}: [NBR] markers are not allowed in localized release notes")
    if BOLD_SCOPE_PREFIX_RE.search(body):
        raise MetadataError(f"{label}: **Scope:** prefixes are not allowed in localized release notes")
    if MARKDOWN_LINK_RE.search(body):
        raise MetadataError(f"{label}: Markdown links [text](url) are not allowed in localized release notes")

    lines = body.split("\n")
    highlights: list[str] = []
    idx = 0
    while idx < len(lines) and (lines[idx].startswith("- ") or lines[idx].startswith("* ")):
        bullet = lines[idx][2:].strip()
        if not bullet:
            raise MetadataError(f"{label}: highlight bullet {idx + 1} is empty")
        if _has_disallowed_control(bullet, allow_multiline=False):
            raise MetadataError(f"{label}: highlight bullet {idx + 1} contains control characters")
        if len(bullet) > MAX_RELEASE_NOTE_HIGHLIGHT_CHARS or len(bullet.encode("utf-8")) > MAX_RELEASE_NOTE_HIGHLIGHT_BYTES:
            raise MetadataError(
                f"{label}: highlight bullet {idx + 1} exceeds {MAX_RELEASE_NOTE_HIGHLIGHT_CHARS} chars"
            )
        highlights.append(bullet)
        idx += 1

    if not highlights:
        raise MetadataError(
            f"{label}: must start with 1-{MAX_RELEASE_NOTE_HIGHLIGHTS} highlight bullets ('- ' or '* ')"
        )
    if len(highlights) > MAX_RELEASE_NOTE_HIGHLIGHTS:
        raise MetadataError(
            f"{label}: at most {MAX_RELEASE_NOTE_HIGHLIGHTS} highlight bullets are allowed (got {len(highlights)})"
        )
    if idx < len(lines) and lines[idx].strip() != "":
        raise MetadataError(
            f"{label}: separate the leading highlight bullets from extra body text with a blank line"
        )
    return {"highlights": highlights, "body": body}


def load_localized_release_notes(
    notes_dir: Path,
    *,
    allow_untranslated: bool = False,
) -> tuple[dict[str, dict], str]:
    """Validate `en.md`, `pt-BR.md`, and `fr.md` inside `notes_dir` and return
    `(release_notes_i18n, english_body)`."""
    if notes_dir.parent.is_symlink() or notes_dir.is_symlink() or not notes_dir.is_dir():
        raise MetadataError(f"localized release notes directory does not exist or is a symlink: {notes_dir}")
    expected_names = {f"{locale}.md" for locale in RELEASE_NOTE_LOCALES}
    actual_names = {p.name for p in notes_dir.iterdir() if not p.name.startswith(".")}
    if actual_names != expected_names:
        missing = sorted(expected_names - actual_names)
        unexpected = sorted(actual_names - expected_names)
        details: list[str] = []
        if missing:
            details.append("missing: " + ", ".join(missing))
        if unexpected:
            details.append("unexpected: " + ", ".join(unexpected))
        raise MetadataError(
            f"localized release notes directory {notes_dir} must contain exactly "
            f"{', '.join(sorted(expected_names))} ({'; '.join(details)})"
        )
    i18n: dict[str, dict] = {}
    for locale in RELEASE_NOTE_LOCALES:
        path = notes_dir / f"{locale}.md"
        if path.is_symlink() or not path.is_file():
            raise MetadataError(f"missing required localized release notes file: {path}")
        text = path.read_text(encoding="utf-8")
        i18n[locale] = parse_localized_release_note(
            text,
            label=f"{notes_dir.name}/{locale}.md",
            allow_untranslated=allow_untranslated,
        )
    validate_release_notes_i18n(i18n, english_fallback=i18n["en"]["body"])
    return i18n, i18n["en"]["body"]


def validate_release_notes_i18n(i18n: object, *, english_fallback: str | None = None) -> dict[str, dict]:
    """Validate an in-memory `release_notes_i18n` mapping against manifest bounds."""
    if not isinstance(i18n, dict) or not 1 <= len(i18n) <= MAX_RELEASE_NOTE_LOCALES:
        raise MetadataError("release_notes_i18n must be a non-empty mapping with at most 16 locales")
    total_bytes = len(english_fallback.encode("utf-8")) if isinstance(english_fallback, str) else 0
    cleaned: dict[str, dict] = {}
    for locale, entry in i18n.items():
        if not isinstance(locale, str) or len(locale) > 35 or not LOCALE_TAG_RE.fullmatch(locale):
            raise MetadataError(f"invalid release_notes_i18n locale tag {locale!r}")
        if not isinstance(entry, dict) or set(entry) != {"highlights", "body"}:
            raise MetadataError(f"release_notes_i18n[{locale!r}] must contain only highlights and body")
        highlights = entry["highlights"]
        body = entry["body"]
        if not isinstance(highlights, list) or not 1 <= len(highlights) <= MAX_RELEASE_NOTE_HIGHLIGHTS:
            raise MetadataError(
                f"release_notes_i18n[{locale!r}] must contain 1-{MAX_RELEASE_NOTE_HIGHLIGHTS} highlights"
            )
        for item in highlights:
            if (not isinstance(item, str) or not item.strip()
                    or len(item.encode("utf-8")) > MAX_RELEASE_NOTE_HIGHLIGHT_BYTES
                    or _has_disallowed_control(item, allow_multiline=False)):
                raise MetadataError(f"release_notes_i18n[{locale!r}] contains an invalid highlight")
            total_bytes += len(item.encode("utf-8"))
        if (not isinstance(body, str) or not body.strip()
                or len(body.encode("utf-8")) > MAX_RELEASE_NOTE_BODY_BYTES
                or _has_disallowed_control(body, allow_multiline=True)):
            raise MetadataError(f"release_notes_i18n[{locale!r}] contains an invalid body")
        total_bytes += len(locale.encode("utf-8")) + len(body.encode("utf-8"))
        cleaned[locale] = {"highlights": list(highlights), "body": body}
    if total_bytes > MAX_RELEASE_NOTES_TOTAL_BYTES:
        raise MetadataError(f"release notes exceed {MAX_RELEASE_NOTES_TOTAL_BYTES} bytes total")
    return cleaned


def validate_release_notes_root(root: Path, *, require_version: str | None = None) -> list[str]:
    """Validate every `<version>` directory under `root` (e.g. `release-notes/`)."""
    if require_version is not None and not RELEASE_VERSION.fullmatch(require_version):
        raise MetadataError(f"required release-notes version {require_version!r} is not MAJOR.MINOR.PATCH")
    if root.is_symlink():
        raise MetadataError(f"{root} is a symlink")
    if not root.exists():
        if require_version is not None:
            raise MetadataError(f"missing required localized release notes directory: {root / require_version}")
        return []
    if not root.is_dir():
        raise MetadataError(f"{root} is not a directory")
    validated: list[str] = []
    for entry in sorted(root.iterdir()):
        if entry.name.startswith("."):
            continue
        if entry.is_symlink() or not entry.is_dir() or not RELEASE_VERSION.fullmatch(entry.name):
            raise MetadataError(f"unexpected entry under {root}: {entry.name}")
        load_localized_release_notes(entry)
        validated.append(entry.name)
    if require_version is not None and require_version not in validated:
        raise MetadataError(f"missing required localized release notes directory: {root / require_version}")
    return validated


def load_sibling(file_name: str):
    """scripts/<file_name> (hyphenated) as a module, imported once."""
    module_name = file_name.removesuffix(".py").replace("-", "_")
    if module_name not in sys.modules:
        spec = importlib.util.spec_from_file_location(module_name, Path(__file__).with_name(file_name))
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        sys.modules[module_name] = module
    return sys.modules[module_name]


def is_hex(value, length: int) -> bool:
    return isinstance(value, str) and len(value) == length and LOWER_HEX.fullmatch(value) is not None


def check_artifact_url(url: str, artifact_name: str) -> None:
    """The updater's URL rule (plain https, no credentials or fragment), and the
    URL must name the artifact's own file."""
    if len(url) > 2048 or any(c.isspace() or ord(c) < 0x20 or 0x7F <= ord(c) <= 0x9F for c in url):
        raise MetadataError("the artifact URL is too long or has whitespace or control characters")
    if not url.startswith("https://"):
        raise MetadataError("the artifact URL must be https")
    if "#" in url:
        raise MetadataError("the artifact URL must not have a fragment")
    rest = url[len("https://"):]
    authority = re.split(r"[/?]", rest, maxsplit=1)[0]
    if not authority or authority.startswith(":") or "@" in authority or "\\" in authority:
        raise MetadataError("the artifact URL needs a host and no credentials")
    path = rest[len(authority):].split("?", 1)[0]
    if path.rsplit("/", 1)[-1] != artifact_name:
        raise MetadataError(f"the artifact URL must end in /{artifact_name}")


def rfc3339(moment: datetime) -> str:
    return moment.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def macos_update_artifact(artifact: Path, record: dict, url: str) -> dict:
    """An updater artifact for a notarized and stapled macOS package."""
    if not isinstance(record, dict) or record.get("schema") != 1:
        raise MetadataError("the provenance is not schema 1")
    notarization = record.get("notarization") or {}
    if notarization.get("status") != "Accepted" or notarization.get("stapled") is not True:
        raise MetadataError("refusing a manifest for an artifact that is not notarized and stapled")
    authorities = (record.get("signing") or {}).get("authorities") or []
    if not any(isinstance(a, str) and a.startswith("Developer ID Application:") for a in authorities):
        raise MetadataError("refusing a manifest for an artifact not signed by a Developer ID Application")
    recorded = record.get("artifact") or {}
    if recorded.get("name") != artifact.name:
        raise MetadataError(f"the provenance describes {recorded.get('name')!r}, not {artifact.name!r}")
    size, digest = artifact.stat().st_size, sha256_file(artifact)
    if (recorded.get("size"), recorded.get("sha256")) != (size, digest):
        raise MetadataError("the artifact's size or SHA-256 differs from its provenance")
    with zipfile.ZipFile(artifact) as archive:
        problems, entries, installed = load_sibling("verify-macos-artifact.py").archive_layout(archive)
    if problems:
        raise MetadataError("the artifact is not an updater archive: " + "; ".join(problems))
    if (recorded.get("entries"), recorded.get("installed_size")) != (entries, installed):
        raise MetadataError("the artifact's entry count or installed size differs from its provenance")
    return {
        "target": record["target"], "app_id": record["bundle_identifier"], "url": url,
        "size": size, "sha256": digest, "archive": "zip", "root": "BroScribe.app",
        "entries": entries, "installed_size": installed,
    }


def manifest_document(record: dict, artifacts: list[dict], channel: str, expires_days: int,
                      now: datetime, release_notes: str | None = None,
                      release_notes_i18n: dict[str, dict] | None = None) -> dict:
    version, build = record.get("version"), record.get("build")
    if not isinstance(version, str) or not RELEASE_VERSION.fullmatch(version):
        raise MetadataError(f"version {version!r} is not MAJOR.MINOR.PATCH")
    if type(build) is not int or build <= 0:
        raise MetadataError(f"build {build!r} is not a positive integer")
    product = record.get("product")
    if not isinstance(product, str) or not 0 < len(product) <= 64:
        raise MetadataError("the provenance has no product")
    for entry in artifacts:
        if not isinstance(entry["target"], str) or not TARGET.fullmatch(entry["target"]):
            raise MetadataError("the provenance has an invalid target")
        if not isinstance(entry["app_id"], str) or not 0 < len(entry["app_id"]) <= 255:
            raise MetadataError("the provenance has no bundle identifier")
    if not CHANNEL.fullmatch(channel):
        raise MetadataError("the channel must be 1-32 lowercase letters, digits or '-'")
    if not 1 <= expires_days <= MAX_EXPIRY_DAYS:
        raise MetadataError(f"the manifest must expire within 1-{MAX_EXPIRY_DAYS} days")
    published = now.replace(microsecond=0)
    doc = {
        "format": MANIFEST_FORMAT, "schema": 2, "product": product, "channel": channel,
        "version": version, "build": build, "published_at": rfc3339(published),
        "expires_at": rfc3339(published + timedelta(days=expires_days)), "artifacts": artifacts,
    }
    if release_notes:
        doc["release_notes"] = release_notes
    if release_notes_i18n is not None:
        doc["release_notes_i18n"] = validate_release_notes_i18n(
            release_notes_i18n, english_fallback=release_notes
        )
    return doc


def release_manifest(artifact: Path, record: dict, url: str, channel: str, expires_days: int,
                     now: datetime, release_notes: str | None = None,
                     release_notes_i18n: dict[str, dict] | None = None) -> dict:
    check_artifact_url(url, artifact.name)
    return manifest_document(record, [macos_update_artifact(artifact, record, url)], channel, expires_days, now,
                             release_notes=release_notes, release_notes_i18n=release_notes_i18n)


MACOS_TEAM = "3CHB92P2NM"
RELEASE_ASSETS = "https://github.com/BroToolbox/BroScribe/releases/download"
DESKTOP_TARGETS = {
    "linux-x86_64": ("x86_64-unknown-linux-gnu", "tar.gz"),
    "linux-aarch64": ("aarch64-unknown-linux-gnu", "tar.gz"),
    "windows-x64": ("x86_64-pc-windows-msvc", "zip"),
}


ENVELOPE_ASSET = "broscribe-update.json"


def _resolve_release_version(tag: str, channel: str, version: str | None, *, assets: bool = False) -> str:
    if channel == "stable":
        if not tag.startswith("v") or not RELEASE_VERSION.fullmatch(tag[1:]):
            if assets:
                raise MetadataError("expected a vMAJOR.MINOR.PATCH release")
            raise MetadataError("the GitHub release tag must be vMAJOR.MINOR.PATCH")
        if version is not None and version != tag[1:]:
            label = "version" if assets else "expected version"
            raise MetadataError(f"{label} {version} disagrees with release tag {tag}")
        return tag[1:]
    if channel == "nightly":
        if tag != "nightly":
            raise MetadataError("nightly packages require --tag nightly")
        if version is None or not RELEASE_VERSION.fullmatch(version):
            if assets:
                raise MetadataError("a nightly release requires --version MAJOR.MINOR.PATCH")
            raise MetadataError("nightly packages require --expected-version MAJOR.MINOR.PATCH")
        return version
    raise MetadataError("--packages supports only the stable and nightly channels")


def release_layout(tag: str, assets: list[str], envelope: bool | None = None, *,
                   version: str | None = None) -> dict[str, tuple[str, ...]]:
    """The packages of one release from its flat asset names: {package folder:
    asset names}. Each of the four packages must have its archive, `.sha256`
    and `.provenance.json` (a missing one is refused); a notarized macOS package (`macos-arm64`) also has
    exactly its `.dmg` and `.dmg.sha256`, an ad-hoc preview
    (`macos-arm64-adhoc`) never a disk image. All share one build, and nothing
    else is allowed except `broscribe-update.json` (required when `envelope`
    is True, refused when False, optional when None)."""
    channel = "nightly" if tag == "nightly" else "stable"
    release_ver = _resolve_release_version(tag, channel, version, assets=True)
    if len(set(assets)) != len(assets):
        raise MetadataError("release contains duplicate asset names")
    names = set(assets)
    if envelope is True and ENVELOPE_ASSET not in names:
        raise MetadataError(f"the release has no {ENVELOPE_ASSET}")
    if envelope is False and ENVELOPE_ASSET in names:
        raise MetadataError(f"unexpected {ENVELOPE_ASSET} in an unsigned release")
    prefix = f"BroScribe-{release_ver}-"
    packages, builds = {}, set()
    for label, (_, archive) in {"macos-arm64": ("aarch64-apple-darwin", "zip"), **DESKTOP_TARGETS}.items():
        candidates = []
        for name in assets:
            if not name.startswith(prefix):
                continue
            build, _, suffix = name[len(prefix):].partition("-")
            if build.isascii() and build.isdecimal() and not build.startswith("0"):
                if suffix == f"{label}.{archive}":
                    candidates.append((label, name, build))
                elif label == "macos-arm64" and suffix == f"{label}-adhoc.{archive}":
                    candidates.append((label + "-adhoc", name, build))
        if len(candidates) != 1:
            raise MetadataError(f"expected exactly one {label} release archive")
        folder, name, build = candidates[0]
        builds.add(build)
        stem = name.removesuffix(f".{archive}")
        files = (name, name + ".sha256", stem + ".provenance.json")
        if folder == "macos-arm64":
            disk_image = (stem + ".dmg", stem + ".dmg.sha256")
            present = [image for image in disk_image if image in names]
            if len(present) != 2:
                raise MetadataError(f"the notarized macOS package needs both {disk_image[0]} and "
                                    f"{disk_image[1]}" + (f"; only {present[0]} is present" if present else ""))
            files += disk_image
        packages[folder] = files
    if any(name.endswith((".dmg", ".dmg.sha256")) for name in names) and "macos-arm64-adhoc" in packages:
        raise MetadataError("an ad-hoc macOS preview never has a disk image")
    if len(builds) != 1:
        raise MetadataError("the four packages must have the same build number")
    expected = {name for files in packages.values() for name in files}
    missing = sorted(expected - names)
    if missing:
        raise MetadataError("missing release assets: " + ", ".join(missing))
    stray = sorted(names - expected - {ENVELOPE_ASSET})
    if stray:
        raise MetadataError("unexpected release assets: " + ", ".join(stray))
    return packages


def check_draft_assets(tag: str, files: list[Path], envelope: bool, *, version: str | None = None) -> list[str]:
    """The draft job's gate: `files` are packages/<artifact folder>/<asset>
    (and broscribe-update.json when `envelope`) and form exactly one release
    (release_layout). Each asset sits in its own package's folder, and the
    macOS folder's signing status agrees with its assets. Returns the names."""
    names = [path.name for path in files]
    layout = release_layout(tag, names, envelope, version=version)
    folders = {}
    for path in files:
        if path.name == ENVELOPE_ASSET:
            continue
        package = next(folder for folder, assets in layout.items() if path.name in assets)
        folders.setdefault(package, set()).add(path.parent.name)
    for package, parents in folders.items():
        label = package.removesuffix("-adhoc")
        if len(parents) != 1:
            raise MetadataError(f"the {label} package is split across artifact folders")
        parent = next(iter(parents))
        if parent != label and not parent.startswith(label + "-"):
            raise MetadataError(f"{parent} does not hold the {label} package")
        if label == "macos-arm64" and parent != ("macos-arm64-adhoc" if package.endswith("-adhoc")
                                                 else "macos-arm64-notarized"):
            raise MetadataError(f"{parent} disagrees with its macOS assets ({package})")
        if label == "windows-x64" and parent not in (
                "windows-x64-unsigned", "windows-x64-authenticode-untimestamped",
                "windows-x64-authenticode-timestamped"):
            raise MetadataError(f"{parent} is not a recognized Windows signing folder")
    return names


def check_expected_identity(record: dict, expected_commit: str | None, expected_build: int | None,
                            expected_cargo_lock_sha256: str | None) -> None:
    if expected_commit is not None:
        git = record.get("git")
        commit = git.get("commit") if isinstance(git, dict) else None
        if commit != expected_commit:
            raise MetadataError(f"release provenance is for commit {commit}, expected {expected_commit}")
    if expected_build is not None and record["build"] != expected_build:
        raise MetadataError(f"release provenance is for build {record['build']}, expected {expected_build}")
    if expected_cargo_lock_sha256 is not None and record.get("cargo_lock_sha256") != expected_cargo_lock_sha256:
        raise MetadataError("release provenance disagrees with the checked-out Cargo.lock SHA-256")


def combined_manifest(packages: Path, tag: str, now: datetime, expires_days: int = 90, *,
                      allow_legacy_layout: bool = False, release_notes: str | None = None,
                      release_notes_i18n: dict[str, dict] | None = None,
                      expected_commit: str | None = None,
                      expected_build: int | None = None,
                      expected_cargo_lock_sha256: str | None = None,
                      channel: str = "stable",
                      expected_version: str | None = None) -> dict:
    """Build the release feed from the four separately verified CI packages."""
    release_ver = _resolve_release_version(tag, channel, expected_version)
    artifacts, records = [], []
    for label in ("macos-arm64", *DESKTOP_TARGETS):
        folders = [path for path in packages.iterdir()
                   if path.name == label or path.name.startswith(label + "-")]
        if len(folders) != 1 or not folders[0].is_dir():
            raise MetadataError(f"expected exactly one verified {label} package")
        folder = folders[0]
        mac = label == "macos-arm64"
        target, archive = ("aarch64-apple-darwin", "zip") if mac else DESKTOP_TARGETS[label]
        candidates = list(folder.glob(f"*.{archive}"))
        if len(candidates) != 1:
            raise MetadataError(f"expected exactly one {label} {archive} archive")
        artifact = candidates[0]
        record = json.loads(artifact.with_name(artifact.name.removesuffix(f".{archive}")
                                               + ".provenance.json").read_bytes())
        build = record.get("build")
        if (record.get("schema"), record.get("product"), record.get("version"), record.get("target")) != (
                1, "BroScribe", release_ver, target) or type(build) is not int or build <= 0:
            raise MetadataError(f"{artifact.name} provenance disagrees with the release identity")
        git = record.get("git")
        if not isinstance(git, dict) or git.get("dirty") is not False or not is_hex(git.get("commit"), 40):
            raise MetadataError(f"{artifact.name} does not identify a clean release commit")
        records.append(record)
        adhoc = mac and folder.name == "macos-arm64-adhoc"
        expected = f"BroScribe-{release_ver}-{build}-{label}" + ("-adhoc" if adhoc else "") + f".{archive}"
        if artifact.name != expected:
            raise MetadataError(f"expected release asset {expected}")
        url = f"{RELEASE_ASSETS}/{tag}/{artifact.name}"
        if mac:
            mac_verifier = load_sibling("verify-macos-artifact.py")
            problems = mac_verifier.check_checksum(artifact, None)
            if problems:
                raise MetadataError("; ".join(problems))
            entry = record.get("artifact")
            if (not isinstance(entry, dict)
                    or entry.get("name") != artifact.name
                    or entry.get("size") != artifact.stat().st_size
                    or not is_hex(entry.get("sha256"), 64)
                    or sha256_file(artifact) != entry["sha256"]):
                raise MetadataError(f"{artifact.name} disagrees with provenance artifact metadata")
            with zipfile.ZipFile(artifact) as zip_handle:
                try:
                    embedded = json.loads(zip_handle.read("BroScribe.app/Contents/Resources/build-info.json"))
                except (KeyError, ValueError) as error:
                    raise MetadataError(f"{artifact.name} is missing a valid embedded build-info.json: {error}") from None
            if (embedded.get("version") != record.get("version")
                    or embedded.get("build") != record.get("build")
                    or embedded.get("target") != record.get("target")
                    or embedded.get("git") != record.get("git")
                    or embedded.get("cargo_lock_sha256") != record.get("cargo_lock_sha256")):
                raise MetadataError(f"{artifact.name} embedded build-info.json disagrees with provenance")
            if adhoc:
                continue  # The verified preview is useful as a manual download only.
            dmg = artifact.with_suffix(".dmg")
            if not dmg.is_file():
                raise MetadataError(f"notarized macOS package is missing {dmg.name}")
            dmg_problems = mac_verifier.check_checksum(dmg, None)
            if dmg_problems:
                raise MetadataError("; ".join(dmg_problems))
            disk_image = record.get("disk_image")
            if not isinstance(disk_image, dict):
                raise MetadataError(f"{artifact.name} provenance is missing disk_image metadata")
            if (disk_image.get("name") != dmg.name
                    or disk_image.get("size") != dmg.stat().st_size
                    or not is_hex(disk_image.get("sha256"), 64)
                    or sha256_file(dmg) != disk_image["sha256"]):
                raise MetadataError(f"{dmg.name} disagrees with provenance disk_image")
            signing = record.get("signing")
            if not isinstance(signing, dict):
                raise MetadataError(f"{artifact.name} provenance is missing signing metadata")
            if signing.get("team_identifier") != MACOS_TEAM:
                raise MetadataError("the macOS artifact is signed by a different team than the updater pins")
            dmg_meta_problems = disk_image_problems(disk_image, signing, MACOS_TEAM)
            if dmg_meta_problems:
                raise MetadataError("; ".join(dmg_meta_problems))
            artifacts.append(macos_update_artifact(artifact, record, url))
            continue
        if label == "windows-x64" and folder.name.startswith("windows-x64-"):
            expected_status = folder.name.removeprefix("windows-x64-")
            actual_status = record.get("signing", {}).get("status") if isinstance(record.get("signing"), dict) else None
            if actual_status != expected_status:
                raise MetadataError(
                    f"{folder.name} disagrees with Windows provenance signing status ({actual_status})"
                )
        verifier = load_sibling("verify-desktop-artifact.py")
        verifier.verify(artifact, allow_legacy_layout=allow_legacy_layout)
        entry = record["artifact"]
        artifacts.append({
            "target": target, "app_id": record["product"], "url": url,
            "size": entry["size"], "sha256": entry["sha256"], "archive": archive,
            "root": verifier.ROOT.rstrip("/"), "entries": entry["entries"],
            "installed_size": entry["installed_size"],
        })
    first = records[0]
    identity = lambda record: (record["build"], record["git"]["commit"], record["cargo_lock_sha256"])
    if any(identity(record) != identity(first) for record in records[1:]):
        raise MetadataError("verified packages are from different builds, commits or lockfiles")
    check_expected_identity(first, expected_commit, expected_build, expected_cargo_lock_sha256)
    return manifest_document(first, artifacts, channel, expires_days, now,
                             release_notes=release_notes, release_notes_i18n=release_notes_i18n)


def write_manifest(args) -> None:
    now = datetime.now(timezone.utc)
    notes_file = getattr(args, "release_notes_file", None)
    if notes_file is not None:
        notes = notes_file.read_text(encoding="utf-8").strip() or None
    else:
        notes = getattr(args, "release_notes", None) or None
    notes_dir = getattr(args, "release_notes_dir", None)
    notes_i18n: dict[str, dict] | None = None
    if notes_dir is not None:
        notes_i18n, english_notes = load_localized_release_notes(notes_dir)
        if notes is None:
            notes = english_notes
    expected_lock = sha256_file(args.expected_cargo_lock) if getattr(args, "expected_cargo_lock", None) else None
    expected_commit = getattr(args, "expected_commit", None)
    expected_build = getattr(args, "expected_build", None)
    expected_version = getattr(args, "expected_version", None)
    if args.packages is not None:
        if args.tag is None or args.provenance is not None or args.url is not None or args.channel not in ("stable", "nightly"):
            raise MetadataError("--packages requires --tag and the stable or nightly channel")
        manifest = combined_manifest(
            args.packages, args.tag, now, args.expires_days,
            release_notes=notes,
            release_notes_i18n=notes_i18n,
            expected_commit=expected_commit,
            expected_build=expected_build,
            expected_cargo_lock_sha256=expected_lock,
            channel=args.channel,
            expected_version=expected_version,
        )
    else:
        if args.provenance is None or args.url is None or args.tag is not None:
            raise MetadataError("--artifact requires --provenance and --url")
        record = json.loads(args.provenance.read_text(encoding="utf-8"))
        manifest = release_manifest(args.artifact, record, args.url, args.channel, args.expires_days, now,
                                    release_notes=notes, release_notes_i18n=notes_i18n)
        if expected_version is not None and record["version"] != expected_version:
            raise MetadataError(f"release provenance is for version {record['version']}, expected {expected_version}")
        check_expected_identity(record, expected_commit, expected_build, expected_lock)
    args.out.write_bytes(json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode())


def key_id(public_key: str) -> str:
    """The updater's key ID: the first 8 bytes of the SHA-256 of the raw key."""
    return hashlib.sha256(bytes.fromhex(public_key)).hexdigest()[:16]


def release_envelope(signed, manifest_text: str, trusted_keys: list[str]) -> str:
    """The envelope text from `broscribe --json update sign-manifest` output,
    once it carries `manifest_text` exactly, every signature is reported with
    its signer's public key and at least one signer is a key clients pin."""
    if not trusted_keys:
        raise MetadataError("name at least one public key the updater pins (--trusted-key)")
    if not all(is_hex(key, 64) for key in trusted_keys):
        raise MetadataError("a trusted key is not 64 lowercase hex digits")
    if not isinstance(signed, dict) or set(signed) != {"envelope", "signers"} \
            or not isinstance(signed["envelope"], str):
        raise MetadataError("the signer output is not {envelope, signers}")
    text = signed["envelope"]
    try:
        envelope = json.loads(text)
    except json.JSONDecodeError as error:
        raise MetadataError(f"envelope: {error}") from error
    if not isinstance(envelope, dict) or set(envelope) != {"format", "schema", "manifest", "signatures"}:
        raise MetadataError("the envelope does not have exactly format, schema, manifest and signatures")
    if envelope["format"] != ENVELOPE_FORMAT or type(envelope["schema"]) is not int or envelope["schema"] != 1:
        raise MetadataError("not a schema 1 BroScribe update envelope")
    if envelope["manifest"] != manifest_text:
        raise MetadataError("the envelope does not carry this manifest exactly")
    signatures = envelope["signatures"]
    if not isinstance(signatures, list) or not signatures:
        raise MetadataError("the envelope is unsigned")
    for signature in signatures:
        if not isinstance(signature, dict) or set(signature) != {"key_id", "ed25519"} \
                or not is_hex(signature["key_id"], 16) or not is_hex(signature["ed25519"], 128):
            raise MetadataError("an envelope signature is not {key_id: 16 hex, ed25519: 128 hex}")
    signers = signed["signers"]
    if not isinstance(signers, list):
        raise MetadataError("the signer output lists no signers")
    for signer in signers:
        if not isinstance(signer, dict) or set(signer) != {"label", "key_id", "public_key"} \
                or not is_hex(signer["public_key"], 64) or signer["key_id"] != key_id(signer["public_key"]):
            raise MetadataError("a reported signer is not {label, key_id, public_key} with a matching key ID")
    if [s["key_id"] for s in signatures] != [s["key_id"] for s in signers]:
        raise MetadataError("the envelope's signatures and the reported signers differ")
    if not any(signer["public_key"] in trusted_keys for signer in signers):
        raise MetadataError("no signature is by a key the updater pins; installations would refuse the release")
    return text


def write_envelope(args) -> None:
    signed = json.loads(args.signed.read_bytes().decode("utf-8"))
    if isinstance(signed, dict) and set(signed) == {"error"} and isinstance(signed["error"], dict):
        raise MetadataError(f"signing failed: {signed['error'].get('code')}: {signed['error'].get('message')}")
    text = release_envelope(signed, args.manifest.read_bytes().decode("utf-8"), args.trusted_key)
    args.out.write_bytes(text.encode("utf-8"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)

    icon = sub.add_parser("icon")
    icon.add_argument("--out", type=Path, required=True)

    info = sub.add_parser("build-info")
    info.add_argument("--out", type=Path, required=True)
    for flag in ("version", "build", "target", "git-commit", "git-dirty", "rustc", "cargo",
                 "sherpa-archive", "sherpa-sha256", "profile", "copyright"):
        info.add_argument(f"--{flag}", required=True)
    info.add_argument("--cargo-lock", type=Path, required=True)

    log = sub.add_parser("notary-log")
    log.add_argument("--in", dest="input", type=Path, required=True)
    log.add_argument("--out", type=Path, required=True)
    log.add_argument("--redact", action="append", default=[])

    prov = sub.add_parser("provenance")
    prov.add_argument("--artifact", type=Path, required=True)
    prov.add_argument("--app", type=Path, required=True)
    prov.add_argument("--signing-json", type=Path, required=True)
    prov.add_argument("--submission-id", required=True)
    prov.add_argument("--notary-status", required=True)
    prov.add_argument("--dist-dir", type=Path)
    prov.add_argument("--disk-image", type=Path)
    prov.add_argument("--disk-image-json", type=Path)

    assets = sub.add_parser("assets")
    assets.add_argument("--tag", required=True)
    assets.add_argument("--version")
    assets.add_argument("--envelope", action="store_true")
    assets.add_argument("files", type=Path, nargs="+")

    manifest = sub.add_parser("manifest")
    source = manifest.add_mutually_exclusive_group(required=True)
    source.add_argument("--artifact", type=Path)
    source.add_argument("--packages", type=Path)
    manifest.add_argument("--tag")
    manifest.add_argument("--provenance", type=Path)
    manifest.add_argument("--url")
    manifest.add_argument("--channel", default="stable")
    manifest.add_argument("--expires-days", type=int, default=90)
    notes_group = manifest.add_mutually_exclusive_group()
    notes_group.add_argument("--release-notes")
    notes_group.add_argument("--release-notes-file", type=Path)
    manifest.add_argument("--release-notes-dir", type=Path)
    manifest.add_argument("--expected-version")
    manifest.add_argument("--expected-commit")
    manifest.add_argument("--expected-build", type=int)
    manifest.add_argument("--expected-cargo-lock", type=Path)
    manifest.add_argument("--out", type=Path, required=True)

    rel_notes = sub.add_parser("release-notes")
    rel_notes_src = rel_notes.add_mutually_exclusive_group(required=True)
    rel_notes_src.add_argument("--dir", type=Path)
    rel_notes_src.add_argument("--root", type=Path)
    rel_notes.add_argument(
        "--allow-untranslated",
        action="store_true",
        help="Allow untranslated scaffold markers (for release-PR scaffolding only; requires --dir).",
    )
    rel_notes.add_argument(
        "--require-version",
        help="Require localized release notes for this MAJOR.MINOR.PATCH version under --root.",
    )

    envelope = sub.add_parser("envelope")
    envelope.add_argument("--manifest", type=Path, required=True)
    envelope.add_argument("--signed", type=Path, required=True)
    envelope.add_argument("--trusted-key", action="append", default=[])
    envelope.add_argument("--out", type=Path, required=True)

    args = parser.parse_args(argv)
    try:
        if args.command == "icon":
            write_iconset(args.out)
        elif args.command == "build-info":
            args.out.write_text(json.dumps(build_info(args), indent=2, sort_keys=True) + "\n")
        elif args.command == "notary-log":
            try:
                raw = json.loads(args.input.read_text())
            except json.JSONDecodeError:
                raw = {"statusSummary": "notarization log was not JSON; see notarytool output"}
            args.out.write_text(json.dumps(sanitize_notary_log(raw, args.redact), indent=2, sort_keys=True) + "\n")
            args.out.chmod(0o600)
        elif args.command == "provenance":
            args.dist_dir = args.dist_dir or args.artifact.parent
            write_provenance(args)
        elif args.command == "assets":
            names = check_draft_assets(args.tag, args.files, args.envelope, version=args.version)
            print(f"{len(names)} release assets: " + ", ".join(sorted(names)))
        elif args.command == "manifest":
            write_manifest(args)
        elif args.command == "release-notes":
            if args.dir is not None:
                if args.require_version is not None:
                    raise MetadataError("--require-version only applies with --root")
                i18n, _ = load_localized_release_notes(
                    args.dir,
                    allow_untranslated=args.allow_untranslated,
                )
                print(f"ok: validated {len(i18n)} locales in {args.dir}")
            else:
                if args.allow_untranslated:
                    raise MetadataError("--allow-untranslated only applies with --dir")
                versions = validate_release_notes_root(args.root, require_version=args.require_version)
                print(f"ok: validated {len(versions)} release-notes version(s)")
        else:
            write_envelope(args)
    except (MetadataError, OSError, ValueError, EOFError, KeyError, AttributeError, TypeError,
            plistlib.InvalidFileException, zipfile.BadZipFile, tarfile.TarError, struct.error) as error:
        print(f"release-metadata {args.command}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
