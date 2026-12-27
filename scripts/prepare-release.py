#!/usr/bin/env python3
"""Automate BroScribe release preparation and release-tag verification.

Stdlib-only helper used by `.github/workflows/release.yml`,
`.github/workflows/tag-release.yml`, and local maintainer runs.

Subcommands:
  plan           Compute the next version and Keep a Changelog section without editing files.
  apply          Update Cargo.toml, Cargo.lock (workspace crates only), and CHANGELOG.md.
                 With --open-pr, commits on branch `release/vX.Y.Z`, pushes, and opens a PR via `gh`.
  check-tag      Verify whether HEAD on `main` is an untagged, ready release commit.
  tag            Verify `check-tag`, create annotated tag `vX.Y.Z`, and push it (local convenience).
  nightly-notes  Render automatic release notes for a nightly pre-release from `main`.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack
from dataclasses import dataclass
from datetime import datetime, timezone
import glob
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib

from ci_plan import verified_run

REPO = Path(__file__).resolve().parent.parent
DEFAULT_REPO_URL = "https://github.com/BroToolbox/BroScribe"
SEMVER_RE = re.compile(r"^([0-9]+)\.([0-9]+)\.([0-9]+)$")
TAG_RE = re.compile(r"^v([0-9]+)\.([0-9]+)\.([0-9]+)$")
CONVENTIONAL_RE = re.compile(
    r"^(?P<type>[a-zA-Z]+)(?:\((?P<scope>[^()\r\n]+)\))?(?P<breaking>!)?:\s*(?P<desc>.+)$"
)
PR_SUFFIX_RE = re.compile(r"\s*\(#([0-9]+)\)\s*$")
PR_REF_RE = re.compile(r"\(#([0-9]+)\)")
MERGE_SUBJECT_RE = re.compile(r"^Merge (?:pull request|branch|remote-tracking branch)\b", re.IGNORECASE)
RELEASE_PREP_RE = re.compile(r"^(?:chore\()?release(?:\))?[:(]\s*prepare\b", re.IGNORECASE)
CHANGELOG_SECTION_TEMPLATE = r"(?ms)^## \[{version}\][^\n]*\n(.*?)(?=^## \[|^\[(?:Unreleased|[0-9]+\.[0-9]+\.[0-9]+)\]:|\Z)"
DATED_HEADER_TEMPLATE = r"(?m)^## \[{version}\] - ([0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}})\s*$"

CANONICAL_SECTIONS = ("Added", "Changed", "Deprecated", "Removed", "Fixed", "Security")
RELEASE_NOTE_LOCALES = ("en", "pt-BR", "fr")
UNTRANSLATED_MARKER = "<!-- TODO: translate -->"
MAX_NIGHTLY_NOTES_BYTES = 32 * 1024
_NIGHTLY_TRUNCATION_NOTICE = "\n\n... (truncated; see full commit history on GitHub)\n"
_METADATA_MODULE = None


def _release_metadata():
    global _METADATA_MODULE
    if _METADATA_MODULE is None:
        spec = importlib.util.spec_from_file_location(
            "release_metadata",
            Path(__file__).with_name("release-metadata.py"),
        )
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        _METADATA_MODULE = module
    return _METADATA_MODULE


def localized_release_note_paths(version: Version) -> tuple[str, ...]:
    return tuple(f"release-notes/{version}/{locale}.md" for locale in RELEASE_NOTE_LOCALES)


def _extract_markdown_bullets(section_markdown: str) -> list[str]:
    """Extract top-level Markdown bullets, joining wrapped continuation lines."""
    bullets: list[str] = []
    current: list[str] | None = None
    for line in section_markdown.splitlines():
        if line.startswith(("- ", "* ")):
            if current is not None:
                bullets.append(" ".join(current))
            current = [line[2:].strip()]
        elif current is not None:
            stripped = line.strip()
            if not stripped or line.startswith("#") or stripped.startswith(("- ", "* ")):
                bullets.append(" ".join(current))
                current = None
            elif line[0].isspace():
                current.append(stripped)
            else:
                bullets.append(" ".join(current))
                current = None
    if current is not None:
        bullets.append(" ".join(current))
    return bullets


def _clean_highlight_line(raw: str) -> str:
    text = raw.strip()
    if text.startswith(("- ", "* ")):
        text = text[2:].strip()
    # Replace Markdown links [label](url) with plain label.
    text = re.sub(r"\[([^\]\n]+)\]\([^)\n]+\)", r"\1", text)
    # Remove **Scope:** bold prefixes, then unwrap remaining **bold** spans
    # (including **Bold.** lead-ins without a colon).
    text = re.sub(r"\*\*[^*\n]+:\*\*\s*", "", text)
    text = re.sub(r"\*\*([^*\n]+)\*\*", r"\1", text)
    # Remove [NBR] tags.
    text = re.sub(r"\[NBR\]\s*", "", text, flags=re.IGNORECASE)
    # Remove PR number references like `(#123)` or `#123`.
    text = re.sub(r"\s*\(#\d+\)", "", text)
    text = re.sub(r"#\d+", "", text)
    # Collapse whitespace and strip control chars.
    text = " ".join(text.split())
    text = "".join(ch for ch in text if ord(ch) >= 0x20 and not (0x7F <= ord(ch) <= 0x9F))
    text = text.strip(" -:;,")
    if len(text) > 140:
        cut = text[:137].rsplit(" ", 1)[0].rstrip(" ,;:-")
        text = (cut or text[:137]) + "..."
    while len(text.encode("utf-8")) > 512:
        text = text[:-4].rstrip(" ,;:-") + "..."
    return text


def scaffold_localized_release_notes(plan: ReleasePlan) -> dict[str, str]:
    """Generate starter files for `release-notes/<version>/{en,pt-BR,fr}.md`.

    Non-English starter copies derived from English highlights include an
    explicit `<!-- TODO: translate -->` marker so PR CI and tag readiness checks
    reject untranslated English copies until real translations are written.
    """
    highlights: list[str] = []
    for bullet in _extract_markdown_bullets(plan.section_markdown):
        cleaned = _clean_highlight_line(bullet)
        if cleaned and cleaned not in highlights:
            highlights.append(cleaned)
            if len(highlights) == 3:
                break

    if highlights:
        en_body = "\n".join(f"- {item}" for item in highlights) + "\n"
        starter_body = f"{en_body}\n{UNTRANSLATED_MARKER}\n"
        files = {
            "en": en_body,
            "pt-BR": starter_body,
            "fr": starter_body,
        }
    else:
        files = {
            "en": f"- Stability improvements and bug fixes for BroScribe {plan.next_version}.\n",
            "pt-BR": f"- Melhorias de estabilidade e correções no BroScribe {plan.next_version}.\n",
            "fr": f"- Améliorations de stabilité et corrections dans BroScribe {plan.next_version}.\n",
        }

    metadata = _release_metadata()
    for locale, content in files.items():
        metadata.parse_localized_release_note(
            content,
            label=f"{plan.next_version}/{locale}.md",
            allow_untranslated=(locale != "en"),
        )
    return files

INTERNAL_TYPES = frozenset({
    "ci",
    "docs",
    "doc",
    "test",
    "tests",
    "chore",
    "build",
    "style",
    "release",
})

INTERNAL_SCOPES = frozenset({
    "ci",
    "test",
    "tests",
    "docs",
    "doc",
    "build",
    "deps",
    "dep",
    "release",
    "scripts",
    "script",
    "repo",
    "workflow",
    "workflows",
    "github",
    "dev",
    "tooling",
})

SHIPPING_PREFIXES = ("crates/", "packaging/", "third_party/")

SCOPE_DISPLAY = {
    "mcp": "MCP",
    "ipc": "IPC",
    "cli": "CLI",
    "ui": "UI",
    "ux": "UX",
    "dsp": "DSP",
    "asr": "ASR",
    "llm": "LLM",
    "macos": "macOS",
    "linux": "Linux",
    "windows": "Windows",
    "oauth": "OAuth",
    "http": "HTTP",
    "api": "API",
    "app": "App",
}


@dataclass(frozen=True, order=True)
class Version:
    major: int
    minor: int
    patch: int

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"

    @classmethod
    def parse(cls, raw: str) -> "Version":
        cleaned = raw.strip()
        if cleaned.startswith("v"):
            cleaned = cleaned[1:]
        match = SEMVER_RE.fullmatch(cleaned)
        if not match:
            raise ValueError(f"Invalid version {raw!r}: expected MAJOR.MINOR.PATCH.")
        return cls(int(match.group(1)), int(match.group(2)), int(match.group(3)))

    def bump(self, kind: str) -> "Version":
        if kind == "major":
            return Version(self.major + 1, 0, 0)
        if kind == "minor":
            return Version(self.major, self.minor + 1, 0)
        if kind == "patch":
            return Version(self.major, self.minor, self.patch + 1)
        raise ValueError(f"Unsupported bump kind: {kind!r}")


@dataclass(frozen=True)
class CommitInfo:
    sha: str
    subject: str
    body: str
    files: tuple[str, ...]


@dataclass(frozen=True)
class ClassifiedCommit:
    commit: CommitInfo
    section: str | None
    bump_level: str | None  # "breaking", "minor", "patch", or None (internal)
    bullet: str | None
    pr_number: str | None
    reason: str


@dataclass(frozen=True)
class ReleasePlan:
    current_version: Version
    next_version: Version
    previous_tag: str | None
    release_date: str
    bump_source: str
    included: tuple[ClassifiedCommit, ...]
    skipped: tuple[ClassifiedCommit, ...]
    section_markdown: str
    updated_changelog: str


def run_git(repo: Path, args: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        check=check,
    )


def read_workspace_info(repo: Path) -> tuple[Version, list[str]]:
    """Return workspace version and sorted workspace crate names inheriting version.workspace."""
    cargo_toml = repo / "Cargo.toml"
    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    version_raw = data.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(version_raw, str):
        raise ValueError("Cargo.toml is missing [workspace.package].version.")
    version = Version.parse(version_raw)

    members = data.get("workspace", {}).get("members", [])
    excludes = set()
    for pattern in data.get("workspace", {}).get("exclude", []):
        for path in glob.glob(str(repo / pattern)):
            excludes.add(Path(path).resolve())

    workspace_crates: set[str] = set()
    for pattern in members:
        for member_dir in sorted(glob.glob(str(repo / pattern))):
            member_path = Path(member_dir).resolve()
            if member_path in excludes:
                continue
            manifest_path = member_path / "Cargo.toml"
            if not manifest_path.is_file():
                continue
            member_data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
            pkg = member_data.get("package", {})
            pkg_name = pkg.get("name")
            pkg_version = pkg.get("version")
            if isinstance(pkg_name, str) and isinstance(pkg_version, dict) and pkg_version.get("workspace") is True:
                workspace_crates.add(pkg_name)

    if not workspace_crates:
        raise ValueError("No workspace crates inheriting version.workspace = true were found.")
    return version, sorted(workspace_crates)


def parse_semver_tags(tag_names: list[str]) -> list[tuple[Version, str]]:
    parsed: list[tuple[Version, str]] = []
    for raw in tag_names:
        name = raw.strip()
        if name.startswith("refs/tags/"):
            name = name.removeprefix("refs/tags/")
        if name.endswith("^{}"):
            name = name[:-3]
        match = TAG_RE.fullmatch(name)
        if match:
            parsed.append((Version(int(match.group(1)), int(match.group(2)), int(match.group(3))), name))
    # Deduplicate (e.g. annotated tag + ^{} peel) and sort descending by Version.
    unique = {tag: ver for ver, tag in parsed}
    return sorted(((ver, tag) for tag, ver in unique.items()), reverse=True)


def list_reachable_semver_tags(repo: Path) -> list[tuple[Version, str]]:
    res = run_git(repo, ["tag", "--merged", "HEAD", "-l", "v*"])
    return parse_semver_tags(res.stdout.splitlines())


def list_all_local_semver_tags(repo: Path) -> list[tuple[Version, str]]:
    res = run_git(repo, ["tag", "-l", "v*"])
    return parse_semver_tags(res.stdout.splitlines())


def list_commits_since(repo: Path, since_tag: str | None) -> list[CommitInfo]:
    rev_range = f"{since_tag}..HEAD" if since_tag else "HEAD"
    # Use ASCII record/unit separators to unambiguously parse sha, subject, body, and changed files.
    res = run_git(
        repo,
        [
            "-c",
            "core.quotepath=false",
            "log",
            "--reverse",
            "--no-merges",
            "--name-only",
            "--format=\x1e%H\x1f%s\x1f%b\x1f",
            rev_range,
        ],
    )
    commits: list[CommitInfo] = []
    for raw_record in res.stdout.split("\x1e"):
        if not raw_record.strip():
            continue
        parts = raw_record.split("\x1f", 3)
        if len(parts) < 4:
            continue
        sha = parts[0].strip()
        subject = parts[1].strip()
        body = parts[2].strip()
        files = tuple(line.strip() for line in parts[3].splitlines() if line.strip())
        if sha and subject:
            commits.append(CommitInfo(sha=sha, subject=subject, body=body, files=files))
    return commits


def _format_scope(scope: str) -> str:
    cleaned = scope.strip()
    lower = cleaned.lower()
    if lower in SCOPE_DISPLAY:
        return SCOPE_DISPLAY[lower]
    return cleaned[:1].upper() + cleaned[1:]


def _format_description(desc: str, scope: str | None, pr_number: str | None) -> str:
    text = desc.strip()
    # Strip trailing PR reference before adding canonical formatting so we don't duplicate it.
    text = PR_SUFFIX_RE.sub("", text).strip()
    if text and text[0].islower():
        text = text[0].upper() + text[1:]
    if scope:
        prefix = f"**{_format_scope(scope)}:** "
        if not text.lower().startswith(scope.strip().lower() + ":"):
            text = prefix + text
    if pr_number:
        text = f"{text} (#{pr_number})"
    return f"- {text}"


def classify_commit(commit: CommitInfo, *, include_internal: bool = False) -> ClassifiedCommit:
    subject = commit.subject.strip()
    if MERGE_SUBJECT_RE.match(subject):
        return ClassifiedCommit(commit, None, None, None, None, "merge commit")
    if RELEASE_PREP_RE.match(subject):
        return ClassifiedCommit(commit, None, None, None, None, "release preparation commit")

    pr_match = PR_SUFFIX_RE.search(subject)
    pr_number = pr_match.group(1) if pr_match else None
    has_breaking_footer = bool(re.search(r"(?m)^BREAKING[ -]CHANGE:\s*\S+", commit.body))

    conv = CONVENTIONAL_RE.match(subject)
    if conv:
        ctype = conv.group("type").lower()
        scope = conv.group("scope").strip() if conv.group("scope") else None
        scope_tokens = [s.strip().lower() for s in re.split(r"[,/]", scope)] if scope else []
        is_breaking = bool(conv.group("breaking")) or has_breaking_footer
        desc = conv.group("desc").strip()

        is_internal_type = ctype in INTERNAL_TYPES
        is_internal_scope = bool(scope_tokens) and all(tok in INTERNAL_SCOPES for tok in scope_tokens)
        is_security = ctype in ("security", "sec") or any(tok in ("security", "sec") for tok in scope_tokens)

        if (is_internal_type or is_internal_scope) and not is_breaking and not is_security and not include_internal:
            reason = f"internal type '{ctype}'" if is_internal_type else f"internal scope '{scope}'"
            return ClassifiedCommit(commit, None, None, None, pr_number, reason)

        if is_security:
            section = "Security"
        elif ctype == "feat":
            section = "Added"
        elif ctype == "fix":
            section = "Fixed"
        else:
            section = "Changed"

        if is_breaking:
            bump_level = "breaking"
        elif ctype == "feat" and not is_internal_scope:
            bump_level = "minor"
        else:
            bump_level = "patch"

        bullet = _format_description(desc, scope, pr_number)
        return ClassifiedCommit(commit, section, bump_level, bullet, pr_number, f"conventional {ctype}")

    # Non-conventional commit (e.g. a GitHub PR squash title without `type:`).
    touches_shipping = any(path.startswith(SHIPPING_PREFIXES) for path in commit.files)
    if not touches_shipping and not has_breaking_footer and not include_internal:
        return ClassifiedCommit(commit, None, None, None, pr_number, "non-conventional non-shipping change")

    bump_level = "breaking" if has_breaking_footer else "patch"
    bullet = _format_description(subject, None, pr_number)
    return ClassifiedCommit(commit, "Changed", bump_level, bullet, pr_number, "shipping change")


def parse_unreleased_section(changelog_text: str) -> tuple[str, dict[str, list[str]], set[str]]:
    """Extract intro text, Keep-a-Changelog subsection bullets, and mentioned PR numbers from [Unreleased]."""
    pattern = re.compile(r"(?ms)^## \[Unreleased\]\s*\n(.*?)(?=^## \[|^\[(?:Unreleased|[0-9]+\.[0-9]+\.[0-9]+)\]:|\Z)")
    match = pattern.search(changelog_text)
    if not match:
        raise ValueError("CHANGELOG.md is missing a `## [Unreleased]` heading.")

    body = match.group(1).strip()
    if not body:
        return "", {}, set()

    mentioned_prs = set(PR_REF_RE.findall(body))
    sections: dict[str, list[str]] = {}
    intro_lines: list[str] = []
    current_heading: str | None = None
    current_entries: list[str] = []

    for line in body.splitlines():
        heading_match = re.match(r"^###\s+(.+?)\s*$", line)
        if heading_match:
            if current_heading is not None:
                sections.setdefault(current_heading, []).extend(current_entries)
            current_heading = heading_match.group(1)
            current_entries = []
            continue

        if current_heading is None:
            intro_lines.append(line)
        else:
            if line.startswith("- ") or line.startswith("* "):
                current_entries.append(line)
            elif current_entries and (line.startswith("  ") or line == ""):
                current_entries[-1] = current_entries[-1] + "\n" + line
            elif line.strip():
                if current_entries and current_entries[-1].endswith("\n"):
                    current_entries[-1] = current_entries[-1] + "\n" + line
                else:
                    current_entries.append(line)

    if current_heading is not None:
        sections.setdefault(current_heading, []).extend(current_entries)

    # Trim trailing blank lines inside multiline bullet entries.
    cleaned_sections = {
        heading: [entry.rstrip() for entry in entries if entry.strip()]
        for heading, entries in sections.items()
        if any(entry.strip() for entry in entries)
    }
    return "\n".join(intro_lines).strip(), cleaned_sections, mentioned_prs


def extract_repo_url(changelog_text: str) -> str:
    match = re.search(r"(?m)^\[Unreleased\]:\s*(https://github\.com/[^/\s]+/[^/\s]+)/compare/", changelog_text)
    if match:
        return match.group(1)
    return DEFAULT_REPO_URL


def render_release_section(
    version: Version,
    release_date: str,
    intro: str,
    existing_sections: dict[str, list[str]],
    included_commits: list[ClassifiedCommit],
    mentioned_prs: set[str],
) -> str:
    merged: dict[str, list[str]] = {k: list(v) for k, v in existing_sections.items()}

    for item in included_commits:
        if not item.section or not item.bullet:
            continue
        if item.pr_number and item.pr_number in mentioned_prs:
            continue
        merged.setdefault(item.section, []).append(item.bullet)

    lines: list[str] = [f"## [{version}] - {release_date}"]
    if intro:
        lines.extend(["", intro])

    ordered_headings = [h for h in CANONICAL_SECTIONS if merged.get(h)]
    extra_headings = [h for h in merged if h not in CANONICAL_SECTIONS and merged.get(h)]

    for heading in [*ordered_headings, *extra_headings]:
        entries = merged[heading]
        lines.extend(["", f"### {heading}", ""])
        lines.extend(entries)

    return "\n".join(lines).rstrip() + "\n"


def update_changelog_text(
    changelog_text: str,
    next_version: Version,
    previous_tag: str | None,
    section_markdown: str,
    repo_url: str | None = None,
) -> str:
    # Ensure version section doesn't already exist.
    if re.search(rf"(?m)^## \[{re.escape(str(next_version))}\]", changelog_text):
        raise ValueError(f"CHANGELOG.md already contains a ## [{next_version}] section.")

    unreleased_re = re.compile(r"(?ms)^## \[Unreleased\]\s*\n.*?(?=^## \[|^\[(?:Unreleased|[0-9]+\.[0-9]+\.[0-9]+)\]:|\Z)")
    match = unreleased_re.search(changelog_text)
    if not match:
        raise ValueError("CHANGELOG.md is missing a `## [Unreleased]` heading.")

    replacement = f"## [Unreleased]\n\n{section_markdown}\n"
    updated = changelog_text[: match.start()] + replacement + changelog_text[match.end() :]

    base_url = (repo_url or extract_repo_url(changelog_text)).rstrip("/")
    new_unreleased_link = f"[Unreleased]: {base_url}/compare/v{next_version}...HEAD"
    if previous_tag:
        new_version_link = f"[{next_version}]: {base_url}/compare/{previous_tag}...v{next_version}"
    else:
        new_version_link = f"[{next_version}]: {base_url}/releases/tag/v{next_version}"

    unreleased_link_re = re.compile(r"(?m)^\[Unreleased\]:\s*\S+\s*$")
    if unreleased_link_re.search(updated):
        updated = unreleased_link_re.sub(
            lambda _: f"{new_unreleased_link}\n{new_version_link}",
            updated,
            count=1,
        )
    else:
        updated = updated.rstrip() + f"\n\n{new_unreleased_link}\n{new_version_link}\n"

    # Normalize trailing newline.
    updated = updated.rstrip("\n") + "\n"
    return updated


def compute_next_version(
    current: Version,
    bump_arg: str,
    explicit_version: str | None,
    included: list[ClassifiedCommit],
    has_unreleased_notes: bool,
) -> tuple[Version, str]:
    if explicit_version:
        target = Version.parse(explicit_version)
        if target <= current:
            raise ValueError(
                f"Requested version {target} must be strictly greater than current version {current}."
            )
        return target, f"explicit ({target})"

    if bump_arg in ("major", "minor", "patch"):
        return current.bump(bump_arg), f"manual ({bump_arg})"

    if bump_arg != "auto":
        raise ValueError(f"Unsupported --bump value: {bump_arg!r}")

    levels = {item.bump_level for item in included if item.bump_level}
    if not levels and not has_unreleased_notes:
        raise ValueError(
            "No user-facing commits or [Unreleased] changelog entries were found since the last release. "
            "Pass --bump patch (or --version X.Y.Z / --include-internal) to force a release."
        )

    if "breaking" in levels:
        # Pre-1.0 safety: never jump 0.x.y -> 1.0.0 automatically without explicit --bump major / --version.
        if current.major == 0:
            return current.bump("minor"), "auto (breaking change on 0.x -> minor)"
        return current.bump("major"), "auto (breaking change -> major)"
    if "minor" in levels:
        return current.bump("minor"), "auto (feat -> minor)"
    return current.bump("patch"), "auto (fix/change -> patch)"


def build_release_plan(
    repo: Path,
    *,
    bump: str = "auto",
    explicit_version: str | None = None,
    release_date: str | None = None,
    repo_url: str | None = None,
    include_internal: bool = False,
) -> ReleasePlan:
    current_version, _ = read_workspace_info(repo)
    reachable_tags = list_reachable_semver_tags(repo)
    previous_tag_ver, previous_tag = reachable_tags[0] if reachable_tags else (None, None)

    if previous_tag_ver is not None and current_version > previous_tag_ver:
        raise ValueError(
            f"Cargo.toml version ({current_version}) is already ahead of the latest tag ({previous_tag}). "
            "Tag and release that version first before preparing a newer release."
        )

    all_semver_tags = list_all_local_semver_tags(repo)
    all_tags = {tag for _, tag in all_semver_tags}
    commits = list_commits_since(repo, previous_tag)
    classified = [classify_commit(c, include_internal=include_internal) for c in commits]
    included = [c for c in classified if c.section is not None]
    skipped = [c for c in classified if c.section is None]

    changelog_path = repo / "CHANGELOG.md"
    changelog_text = changelog_path.read_text(encoding="utf-8")
    intro, existing_sections, mentioned_prs = parse_unreleased_section(changelog_text)
    has_unreleased = bool(intro or existing_sections)

    next_version, bump_source = compute_next_version(
        current_version,
        bump,
        explicit_version,
        included,
        has_unreleased,
    )

    if f"v{next_version}" in all_tags:
        raise ValueError(f"Tag v{next_version} already exists in git.")
    if all_semver_tags and next_version <= all_semver_tags[0][0]:
        raise ValueError(
            f"Target version {next_version} does not exceed highest existing tag {all_semver_tags[0][1]}."
        )

    if not included and not has_unreleased:
        # Forced bump with no user-facing commits: include skipped commits if any, else placeholder.
        fallback_items = [
            ClassifiedCommit(
                c.commit,
                "Changed",
                "patch",
                _format_description(c.commit.subject, None, c.pr_number),
                c.pr_number,
                "forced release fallback",
            )
            for c in skipped
        ]
        if fallback_items:
            included = fallback_items
            skipped.clear()
        else:
            existing_sections = {"Changed": ["- Maintenance release."]}

    chosen_date = release_date or datetime.now(timezone.utc).strftime("%Y-%m-%d")
    if not re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", chosen_date):
        raise ValueError(f"Invalid --date {chosen_date!r}: expected YYYY-MM-DD.")

    section_md = render_release_section(
        next_version,
        chosen_date,
        intro,
        existing_sections,
        included,
        mentioned_prs,
    )
    updated_changelog = update_changelog_text(
        changelog_text,
        next_version,
        previous_tag,
        section_md,
        repo_url=repo_url,
    )

    # Confirm the generated CHANGELOG matches the exact regex enforced by release.yml.
    body = extract_changelog_section(updated_changelog, next_version)
    if not body:
        raise ValueError(f"Generated CHANGELOG.md section for {next_version} is empty.")

    return ReleasePlan(
        current_version=current_version,
        next_version=next_version,
        previous_tag=previous_tag,
        release_date=chosen_date,
        bump_source=bump_source,
        included=tuple(included),
        skipped=tuple(skipped),
        section_markdown=section_md,
        updated_changelog=updated_changelog,
    )


def extract_changelog_section(changelog_text: str, version: Version) -> str | None:
    pattern = CHANGELOG_SECTION_TEMPLATE.format(version=re.escape(str(version)))
    match = re.search(pattern, changelog_text)
    if not match:
        return None
    body = match.group(1).strip()
    visible = re.sub(r"(?m)^\[[^\]]+\]:[^\n]*$", "", body).strip()
    return body if visible else None


def has_dated_changelog_section(changelog_text: str, version: Version) -> tuple[bool, str | None]:
    header_re = re.compile(DATED_HEADER_TEMPLATE.format(version=re.escape(str(version))))
    header_match = header_re.search(changelog_text)
    if not header_match:
        return False, None
    body = extract_changelog_section(changelog_text, version)
    if not body:
        return False, header_match.group(1)
    return True, header_match.group(1)


def update_cargo_toml_text(cargo_toml_text: str, old_version: Version, new_version: Version) -> str:
    """Surgically update [workspace.package].version without disturbing comments or layout."""
    lines = cargo_toml_text.splitlines(keepends=True)
    in_workspace_pkg = False
    replaced = False
    out: list[str] = []

    for line in lines:
        stripped = line.strip()
        if stripped.startswith("["):
            in_workspace_pkg = stripped == "[workspace.package]"
        elif in_workspace_pkg and not replaced:
            m = re.match(r'^(\s*version\s*=\s*")([^"]+)(".*)$', line.rstrip("\r\n"))
            if m:
                if m.group(2) != str(old_version):
                    raise ValueError(
                        f"Expected [workspace.package].version == {old_version}, found {m.group(2)!r}."
                    )
                newline = "\r\n" if line.endswith("\r\n") else ("\n" if line.endswith("\n") else "")
                line = f"{m.group(1)}{new_version}{m.group(3)}{newline}"
                replaced = True
        out.append(line)

    if not replaced:
        raise ValueError("Could not find version = \"...\" under [workspace.package] in Cargo.toml.")

    result = "".join(out)
    parsed = tomllib.loads(result)
    actual = parsed.get("workspace", {}).get("package", {}).get("version")
    if actual != str(new_version):
        raise ValueError(f"Post-edit Cargo.toml verification failed: got {actual!r}, expected {new_version!r}.")
    return result


def update_cargo_lock_text(
    cargo_lock_text: str,
    workspace_crates: list[str],
    old_version: Version,
    new_version: Version,
) -> str:
    """Surgically update version lines for workspace member packages (without `source`) in Cargo.lock."""
    target_set = set(workspace_crates)
    # Fail closed if any dependencies entry embeds a versioned reference to a workspace crate.
    before_parsed = tomllib.loads(cargo_lock_text)
    for pkg in before_parsed.get("package", []):
        for dep in pkg.get("dependencies", []):
            dep_parts = dep.split()
            if len(dep_parts) >= 2 and dep_parts[0] in target_set:
                raise ValueError(
                    f"Cargo.lock has versioned workspace dependency {dep!r} in package {pkg.get('name')!r}; "
                    "run cargo update --workspace --offline instead."
                )

    lines = cargo_lock_text.splitlines(keepends=True)
    # Split into header + [[package]] blocks to ensure we only touch path packages with no `source`.
    blocks: list[list[str]] = []
    current_block: list[str] = []
    for line in lines:
        if line.strip() == "[[package]]":
            blocks.append(current_block)
            current_block = [line]
        else:
            current_block.append(line)
    blocks.append(current_block)

    updated_crates: set[str] = set()
    new_blocks: list[list[str]] = []
    for idx, block in enumerate(blocks):
        if idx == 0:
            new_blocks.append(block)
            continue

        block_text = "".join(block)
        name_m = re.search(r'(?m)^name\s*=\s*"([^"]+)"\s*$', block_text)
        has_source = bool(re.search(r"(?m)^source\s*=", block_text))
        if name_m and not has_source and name_m.group(1) in target_set:
            crate_name = name_m.group(1)
            replaced_in_block = False
            new_block: list[str] = []
            for line in block:
                if not replaced_in_block:
                    vm = re.match(r'^(\s*version\s*=\s*")([^"]+)(".*)$', line.rstrip("\r\n"))
                    if vm:
                        if vm.group(2) != str(old_version):
                            raise ValueError(
                                f"Cargo.lock crate {crate_name!r} has version {vm.group(2)!r}, expected {old_version!r}."
                            )
                        newline = "\r\n" if line.endswith("\r\n") else ("\n" if line.endswith("\n") else "")
                        line = f"{vm.group(1)}{new_version}{vm.group(3)}{newline}"
                        replaced_in_block = True
                new_block.append(line)
            if not replaced_in_block:
                raise ValueError(f"Cargo.lock crate {crate_name!r} is missing a version line.")
            updated_crates.add(crate_name)
            new_blocks.append(new_block)
        else:
            new_blocks.append(block)

    missing = sorted(target_set - updated_crates)
    if missing:
        raise ValueError(f"Workspace crates missing from Cargo.lock: {', '.join(missing)}")

    result = "".join("".join(b) for b in new_blocks)
    verify_cargo_lock_versions(result, workspace_crates, new_version)
    return result


def verify_cargo_lock_versions(cargo_lock_text: str, workspace_crates: list[str], expected_version: Version) -> None:
    parsed = tomllib.loads(cargo_lock_text)
    found: dict[str, str] = {}
    for pkg in parsed.get("package", []):
        if "source" not in pkg and pkg.get("name") in workspace_crates:
            found[pkg["name"]] = str(pkg.get("version", ""))
    missing = [name for name in workspace_crates if name not in found]
    if missing:
        raise ValueError(f"Cargo.lock is missing workspace crates: {', '.join(missing)}")
    mismatched = [f"{name}={ver}" for name, ver in sorted(found.items()) if ver != str(expected_version)]
    if mismatched:
        raise ValueError(
            f"Cargo.lock workspace crate versions do not match {expected_version}: {', '.join(mismatched)}"
        )


def format_plan_markdown(plan: ReleasePlan) -> str:
    lines = [
        f"## Release plan: BroScribe `v{plan.next_version}`",
        "",
        f"- **Current version:** `{plan.current_version}`"
        + (f" (tag `{plan.previous_tag}`)" if plan.previous_tag else " (no prior tag)"),
        f"- **Next version:** `{plan.next_version}` (`{plan.bump_source}`)",
        f"- **Date:** `{plan.release_date}`",
        f"- **User-facing commits included:** {len(plan.included)}",
        f"- **Internal commits filtered out:** {len(plan.skipped)}",
        "",
        "### Generated `CHANGELOG.md` entry",
        "",
        "```markdown",
        plan.section_markdown.rstrip(),
        "```",
    ]
    if plan.skipped:
        lines.extend(["", "<details>", "<summary>Filtered internal commits</summary>", ""])
        for item in plan.skipped:
            lines.append(f"- `{item.commit.sha[:8]}` {item.commit.subject} _({item.reason})_")
        lines.extend(["", "</details>"])
    return "\n".join(lines) + "\n"


def format_pr_body(plan: ReleasePlan) -> str:
    lines = [
        f"Prepares **BroScribe `v{plan.next_version}`** ({plan.bump_source}).",
        "",
        "### What changed in this PR",
        f"- Bumps `[workspace.package].version` in `Cargo.toml` from `{plan.current_version}` to `{plan.next_version}`.",
        "- Updates workspace crate versions in `Cargo.lock` (third-party dependencies untouched).",
        f"- Adds the dated `## [{plan.next_version}] - {plan.release_date}` section and compare links to `CHANGELOG.md`.",
        f"- Scaffolds localized updater release notes in `release-notes/{plan.next_version}/{{en,pt-BR,fr}}.md`.",
        "",
        "### Release notes preview (embedded in GitHub Release & in-app updater)",
        "",
        plan.section_markdown.rstrip(),
        "",
        "---",
        "",
        "**Before merging:** review `CHANGELOG.md` and translate `release-notes/"
        f"{plan.next_version}/{{pt-BR,fr}}.md` (removing `{UNTRANSLATED_MARKER}` — CI stays red until "
        "localized notes are translated and valid; they appear inside BroScribe's in-app updater). Once **BroScribe CI** is green and you "
        "**Squash and merge**, `Auto-tag release` automatically creates tag `v"
        f"{plan.next_version}` after push CI passes on `main` and triggers `.github/workflows/release.yml` to build, sign, notarize, and stage the draft release.",
    ]
    if plan.skipped:
        lines.extend(["", "<details>", "<summary>Filtered internal commits (not included in changelog)</summary>", ""])
        for item in plan.skipped:
            lines.append(f"- `{item.commit.sha[:8]}` {item.commit.subject} _({item.reason})_")
        lines.extend(["", "</details>"])
    return "\n".join(lines) + "\n"


def read_parent_workspace_version(repo: Path) -> Version | None:
    """Return HEAD~1's [workspace.package].version if HEAD~1 exists and has Cargo.toml."""
    res = run_git(repo, ["show", "HEAD~1:Cargo.toml"], check=False)
    if res.returncode != 0:
        # A shallow boundary hides HEAD~1, but the raw commit still names its parent.
        headers = run_git(repo, ["cat-file", "commit", "HEAD"]).stdout.partition("\n\n")[0]
        if not any(line.startswith("parent ") for line in headers.splitlines()):
            return None
        tree = run_git(repo, ["ls-tree", "--name-only", "HEAD~1", "--", "Cargo.toml"], check=False)
        if tree.returncode == 0 and not tree.stdout:
            return None  # The first commit adding Cargo.toml.
        raise ValueError("Cannot verify the parent Cargo.toml version. Fetch HEAD and its parent before checking.")
    data = tomllib.loads(res.stdout)
    raw = data.get("workspace", {}).get("package", {}).get("version")
    return Version.parse(raw) if isinstance(raw, str) else None


def check_tag_readiness(
    repo: Path,
    *,
    tag_names: list[str] | None = None,
    releases_data: object | None = None,
    require_bump_from_parent: bool = False,
) -> dict[str, object]:
    """Determine whether the current checkout is ready to be tagged as vX.Y.Z."""
    version, workspace_crates = read_workspace_info(repo)
    tag_name = f"v{version}"

    parent_version = read_parent_workspace_version(repo) if require_bump_from_parent else None
    bumped_from_parent = parent_version is None or version > parent_version
    if require_bump_from_parent and not bumped_from_parent:
        return {
            "should_tag": False,
            "bumped": False,
            "version": str(version),
            "tag": tag_name,
            "reason": f"HEAD did not bump Cargo.toml version (still {version}).",
        }

    # Verify Cargo.lock matches Cargo.toml.
    try:
        verify_cargo_lock_versions(
            (repo / "Cargo.lock").read_text(encoding="utf-8"),
            workspace_crates,
            version,
        )
    except ValueError as err:
        return {
            "should_tag": False,
            "bumped": bumped_from_parent,
            "version": str(version),
            "tag": tag_name,
            "reason": str(err),
        }

    # Require a dated, non-empty ## [X.Y.Z] - YYYY-MM-DD section in CHANGELOG.md.
    changelog_text = (repo / "CHANGELOG.md").read_text(encoding="utf-8")
    is_dated, release_date = has_dated_changelog_section(changelog_text, version)
    if not is_dated:
        return {
            "should_tag": False,
            "bumped": bumped_from_parent,
            "version": str(version),
            "tag": tag_name,
            "reason": f"CHANGELOG.md has no populated dated `## [{version}] - YYYY-MM-DD` section.",
        }

    if tag_names is None:
        parsed_tags = list_all_local_semver_tags(repo)
    else:
        parsed_tags = parse_semver_tags(tag_names)

    existing_tag_names = {t for _, t in parsed_tags}
    if tag_name in existing_tag_names:
        return {
            "should_tag": False,
            "bumped": bumped_from_parent,
            "version": str(version),
            "tag": tag_name,
            "reason": f"Tag {tag_name} already exists.",
        }

    if parsed_tags:
        highest_ver, highest_tag = parsed_tags[0]
        if version <= highest_ver:
            return {
                "should_tag": False,
                "bumped": bumped_from_parent,
                "version": str(version),
                "tag": tag_name,
                "reason": f"Workspace version {version} does not exceed highest existing tag {highest_tag}.",
            }

    if releases_data is not None:
        releases: list[dict] = []
        if isinstance(releases_data, list):
            for entry in releases_data:
                if isinstance(entry, list):
                    releases.extend(r for r in entry if isinstance(r, dict))
                elif isinstance(entry, dict):
                    releases.append(entry)
        for rel in releases:
            if not rel.get("draft") and rel.get("tag_name") == tag_name:
                return {
                    "should_tag": False,
                    "bumped": bumped_from_parent,
                    "version": str(version),
                    "tag": tag_name,
                    "reason": f"Published GitHub Release {tag_name} already exists.",
                }

    # Require valid localized release notes in release-notes/<version>/{en,pt-BR,fr}.md.
    metadata = _release_metadata()
    try:
        metadata.load_localized_release_notes(repo / "release-notes" / str(version))
    except (metadata.MetadataError, OSError, UnicodeDecodeError) as err:
        return {
            "should_tag": False,
            "bumped": bumped_from_parent,
            "version": str(version),
            "tag": tag_name,
            "reason": f"Localized release notes invalid for {version}: {err}",
        }

    return {
        "should_tag": True,
        "bumped": bumped_from_parent,
        "version": str(version),
        "tag": tag_name,
        "release_date": release_date,
        "reason": f"Ready to create annotated tag {tag_name}.",
    }


def write_github_outputs(path: Path, values: dict[str, str]) -> None:
    with path.open("a", encoding="utf-8") as fh:
        for key, value in values.items():
            if "\n" in value or "\r" in value:
                raise ValueError(f"Multiline GitHub output value not supported for {key!r}.")
            fh.write(f"{key}={value}\n")


def apply_release_plan(repo: Path, plan: ReleasePlan, *, verify_cargo: bool = False) -> None:
    _, workspace_crates = read_workspace_info(repo)

    cargo_toml_path = repo / "Cargo.toml"
    cargo_lock_path = repo / "Cargo.lock"
    changelog_path = repo / "CHANGELOG.md"
    notes_root = repo / "release-notes"
    notes_dir = notes_root / str(plan.next_version)
    old_cargo_toml = cargo_toml_path.read_bytes()
    old_cargo_lock = cargo_lock_path.read_bytes()
    old_changelog = changelog_path.read_bytes()

    new_cargo_toml = update_cargo_toml_text(
        old_cargo_toml.decode("utf-8"),
        plan.current_version,
        plan.next_version,
    )
    new_cargo_lock = update_cargo_lock_text(
        old_cargo_lock.decode("utf-8"),
        workspace_crates,
        plan.current_version,
        plan.next_version,
    )
    metadata = _release_metadata()
    if notes_root.is_symlink():
        raise ValueError(f"Release notes root directory must not be a symlink: {notes_root}")
    if notes_root.exists() and not notes_root.is_dir():
        raise ValueError(f"Expected a directory at {notes_root}")
    if notes_dir.is_symlink():
        raise ValueError(f"Release notes directory must not be a symlink: {notes_dir}")
    if notes_dir.exists() and not notes_dir.is_dir():
        raise ValueError(f"Expected a directory at {notes_dir}")
    scaffold_notes = scaffold_localized_release_notes(plan)
    notes_to_write: dict[Path, str] = {}
    for locale, content in scaffold_notes.items():
        path = notes_dir / f"{locale}.md"
        if path.is_symlink():
            raise ValueError(f"Release notes file must not be a symlink: {path}")
        if path.exists():
            if not path.is_file():
                raise ValueError(f"Expected a file at {path}")
            existing_text = path.read_text(encoding="utf-8")
            try:
                metadata.parse_localized_release_note(
                    existing_text,
                    label=f"{plan.next_version}/{locale}.md",
                    allow_untranslated=(locale != "en"),
                )
            except metadata.MetadataError as err:
                raise ValueError(f"Existing localized release notes file is invalid: {err}") from None
            continue
        notes_to_write[path] = content

    with ExitStack() as rollback:
        for path, original, content in (
            (cargo_toml_path, old_cargo_toml, new_cargo_toml),
            (cargo_lock_path, old_cargo_lock, new_cargo_lock),
            (changelog_path, old_changelog, plan.updated_changelog),
        ):
            # Opening for writing truncates the file, even if the write later fails.
            with path.open("w", encoding="utf-8", newline="") as stream:
                rollback.callback(path.write_bytes, original)
                stream.write(content)
        if notes_to_write:
            for directory in (notes_root, notes_dir):
                if not directory.exists():
                    directory.mkdir()
                    rollback.callback(directory.rmdir)
            for path, content in notes_to_write.items():
                with path.open("x", encoding="utf-8") as stream:
                    rollback.callback(path.unlink, missing_ok=True)
                    stream.write(content)

        if verify_cargo:
            subprocess.run(
                ["cargo", "metadata", "--locked", "--format-version", "1"],
                cwd=repo,
                check=True,
                stdout=subprocess.DEVNULL,
            )
        rollback.pop_all()


def open_local_pr(repo: Path, plan: ReleasePlan, *, base: str = "main", force: bool = False) -> str:
    """Create branch release/vX.Y.Z, commit, push, and open or update a PR using the local `gh` CLI."""
    note_paths = localized_release_note_paths(plan.next_version)
    metadata = _release_metadata()
    try:
        metadata.load_localized_release_notes(
            repo / "release-notes" / str(plan.next_version),
            allow_untranslated=True,
        )
    except (metadata.MetadataError, OSError, UnicodeDecodeError) as err:
        raise ValueError(f"Localized release notes invalid: {err}") from None

    status = run_git(repo, ["status", "--porcelain", "--untracked-files=all"]).stdout.splitlines()
    allowed = {"Cargo.toml", "Cargo.lock", "CHANGELOG.md", *note_paths}
    dirty = [line[3:].strip() for line in status if line.strip()]
    unexpected = [p for p in dirty if p not in allowed]
    if unexpected:
        raise ValueError(f"Refusing --open-pr with unrelated working-tree changes: {', '.join(unexpected)}")

    publish_age_script = repo / "scripts" / "check-publish-age.py"
    if publish_age_script.is_file():
        subprocess.run(
            [sys.executable, str(publish_age_script), "Cargo.lock"],
            cwd=repo,
            stdout=sys.stderr,
            check=True,
        )

    branch = f"release/v{plan.next_version}"
    if force:
        run_git(repo, ["checkout", "-B", branch])
    else:
        run_git(repo, ["checkout", "-b", branch])

    run_git(repo, ["add", "Cargo.toml", "Cargo.lock", "CHANGELOG.md", *note_paths])
    run_git(repo, ["commit", "-m", f"release: prepare BroScribe {plan.next_version}"])
    push_args = ["push", "-u", "origin", branch]
    if force:
        push_args.insert(1, "--force-with-lease")
    run_git(repo, push_args)

    pr_body = format_pr_body(plan)
    title = f"release: prepare BroScribe {plan.next_version}"
    existing = subprocess.run(
        [
            "gh",
            "pr",
            "list",
            "--state",
            "open",
            "--base",
            base,
            "--head",
            branch,
            "--json",
            "number,isCrossRepository",
            "--jq",
            "[.[] | select(.isCrossRepository == false)][0].number // empty",
        ],
        cwd=repo,
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    ).stdout.strip()
    if existing:
        subprocess.run(
            ["gh", "pr", "edit", existing, "--title", title, "--body-file", "-"],
            cwd=repo,
            input=pr_body,
            text=True,
            encoding="utf-8",
            capture_output=True,
            check=True,
        )
        return subprocess.run(
            ["gh", "pr", "view", existing, "--json", "url", "--jq", ".url"],
            cwd=repo,
            text=True,
            encoding="utf-8",
            capture_output=True,
            check=True,
        ).stdout.strip()

    res = subprocess.run(
        ["gh", "pr", "create", "--base", base, "--head", branch, "--title", title, "--body-file", "-"],
        cwd=repo,
        input=pr_body,
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    )
    return res.stdout.strip()


def cmd_plan(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    plan = build_release_plan(
        repo,
        bump=args.bump,
        explicit_version=args.version or None,
        release_date=args.date or None,
        repo_url=args.repo_url or None,
        include_internal=args.include_internal,
    )
    payload = {
        "current_version": str(plan.current_version),
        "next_version": str(plan.next_version),
        "tag": f"v{plan.next_version}",
        "branch": f"release/v{plan.next_version}",
        "previous_tag": plan.previous_tag,
        "release_date": plan.release_date,
        "bump_source": plan.bump_source,
        "included_count": len(plan.included),
        "skipped_count": len(plan.skipped),
        "section_markdown": plan.section_markdown,
    }
    if args.github_output:
        write_github_outputs(
            Path(args.github_output),
            {
                "current_version": str(plan.current_version),
                "version": str(plan.next_version),
                "tag": f"v{plan.next_version}",
                "branch": f"release/v{plan.next_version}",
                "previous_tag": plan.previous_tag or "",
                "release_date": plan.release_date,
                "bump_source": plan.bump_source,
            },
        )
    if args.markdown_summary:
        Path(args.markdown_summary).write_text(format_plan_markdown(plan), encoding="utf-8")
    if args.json:
        print(json.dumps(payload, indent=2))
    else:
        print(format_plan_markdown(plan), end="")
    return 0


def cmd_apply(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    if args.open_pr:
        dirty = run_git(repo, ["status", "--porcelain"]).stdout.strip()
        if dirty:
            raise ValueError("Working tree must be clean before running `apply --open-pr`.")
        has_origin = run_git(repo, ["remote", "get-url", "origin"], check=False).returncode == 0
        if has_origin:
            run_git(repo, ["fetch", "--quiet", "origin", args.base])
            on_base = run_git(repo, ["merge-base", "--is-ancestor", "HEAD", f"origin/{args.base}"], check=False)
            if on_base.returncode != 0:
                raise ValueError(
                    f"Refusing --open-pr from unmerged commits: HEAD is not on origin/{args.base}. "
                    f"Check out {args.base} first."
                )

    plan = build_release_plan(
        repo,
        bump=args.bump,
        explicit_version=args.version or None,
        release_date=args.date or None,
        repo_url=args.repo_url or None,
        include_internal=args.include_internal,
    )
    if args.open_pr and not args.force:
        branch = f"release/v{plan.next_version}"
        exists = run_git(repo, ["show-ref", "--verify", "--quiet", f"refs/heads/{branch}"], check=False)
        if exists.returncode == 0:
            raise ValueError(
                f"Local branch {branch} already exists; pass --force to reset it before modifying files."
            )
    apply_release_plan(repo, plan, verify_cargo=args.verify_cargo)

    if args.pr_body_out:
        Path(args.pr_body_out).write_text(format_pr_body(plan), encoding="utf-8")
    if args.markdown_summary:
        Path(args.markdown_summary).write_text(format_plan_markdown(plan), encoding="utf-8")

    pr_url = None
    if args.open_pr:
        pr_url = open_local_pr(repo, plan, base=args.base, force=args.force)

    result = {
        "current_version": str(plan.current_version),
        "version": str(plan.next_version),
        "tag": f"v{plan.next_version}",
        "branch": f"release/v{plan.next_version}",
        "bump_source": plan.bump_source,
        "pr_url": pr_url,
    }
    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print(f"Prepared BroScribe {plan.next_version} ({plan.bump_source}).")
        if pr_url:
            print(f"Opened PR: {pr_url}")
    return 0


def cmd_check_tag(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    tag_names: list[str] | None = None
    if args.tags_file:
        lines = Path(args.tags_file).read_text(encoding="utf-8").splitlines()
        tag_names = []
        for line in lines:
            parts = line.strip().split()
            if not parts:
                continue
            # Accepts either `git ls-remote --tags` (`<sha>\trefs/tags/v...`) or plain tag names.
            tag_names.append(parts[-1])

    releases_data = None
    if args.releases_json:
        releases_data = json.loads(Path(args.releases_json).read_text(encoding="utf-8"))

    status = check_tag_readiness(
        repo,
        tag_names=tag_names,
        releases_data=releases_data,
        require_bump_from_parent=args.require_bump_from_parent,
    )
    if status["should_tag"] and args.require_full_ci:
        _verify_github_ci_passed(args.require_full_ci, run_git(repo, ["rev-parse", "HEAD"]).stdout.strip())
    if args.github_output:
        write_github_outputs(
            Path(args.github_output),
            {
                "should_tag": "true" if status["should_tag"] else "false",
                "bumped": "true" if status.get("bumped") else "false",
                "version": str(status["version"]),
                "tag": str(status["tag"]),
                "reason": str(status["reason"]),
            },
        )
    if args.json:
        print(json.dumps(status, indent=2))
    else:
        print(f"should_tag={status['should_tag']} tag={status['tag']} ({status['reason']})")
    if args.fail_on_invalid_bump and status.get("bumped") and not status["should_tag"]:
        # Still allow clean no-op when the tag already exists (e.g. rerun after successful tag).
        if not str(status["reason"]).startswith("Tag "):
            print(f"prepare-release: refusing bumped commit: {status['reason']}", file=sys.stderr)
            return 1
    return 0


def _parse_github_slug(remote_url: str) -> str | None:
    """Return `owner/repo` when `remote_url` points to github.com, else None."""
    cleaned = remote_url.strip()
    m = re.match(r"^(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([^/\s]+/[^/\s]+?)(?:\.git)?/?$", cleaned)
    return m.group(1) if m else None


def _verify_github_ci_passed(slug: str, sha: str) -> None:
    if not verified_run(slug, sha):
        raise ValueError(
            f"Refusing to tag {sha} without a complete CI run. Run the ci workflow on main "
            "with all native jobs, including the Windows release build."
        )


def cmd_tag(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    dirty = run_git(repo, ["status", "--porcelain"]).stdout.strip()
    if dirty:
        raise ValueError("Working tree must be clean before creating a release tag.")

    # Refuse to tag an unmerged feature branch: require HEAD on origin/main (or local main if no origin).
    origin_url_res = run_git(repo, ["remote", "get-url", "origin"], check=False)
    has_origin = origin_url_res.returncode == 0
    origin_url = origin_url_res.stdout.strip() if has_origin else ""
    if has_origin:
        run_git(repo, ["fetch", "--quiet", "origin", "main"])
        on_main = run_git(repo, ["merge-base", "--is-ancestor", "HEAD", "origin/main"], check=False)
        if on_main.returncode != 0:
            raise ValueError("Refusing to tag: HEAD is not on origin/main. Merge the release PR first.")
        remote_tags_out = run_git(repo, ["ls-remote", "--tags", "origin"]).stdout.splitlines()
        tag_names: list[str] | None = [line.split()[-1] for line in remote_tags_out if line.strip()]
    else:
        branch = run_git(repo, ["rev-parse", "--abbrev-ref", "HEAD"]).stdout.strip()
        if branch != "main":
            raise ValueError(f"Refusing to tag from branch {branch!r}: switch to 'main' first.")
        tag_names = None

    status = check_tag_readiness(repo, tag_names=tag_names)
    if not status["should_tag"]:
        raise ValueError(f"Refusing to tag: {status['reason']}")

    tag = str(status["tag"])
    version = str(status["version"])
    head_sha = run_git(repo, ["rev-parse", "HEAD"]).stdout.strip()
    if not args.no_push:
        slug = _parse_github_slug(origin_url)
        if not slug:
            raise ValueError("Tag publication requires a GitHub origin with a verifiable CI run.")
        push_urls = run_git(repo, ["remote", "get-url", "--push", "--all", "origin"]).stdout.splitlines()
        if len(push_urls) != 1 or (_parse_github_slug(push_urls[0]) or "").casefold() != slug.casefold():
            raise ValueError("Tag publication requires a single push destination matching the GitHub origin.")
        _verify_github_ci_passed(slug, head_sha)
    local_tag_ref = f"refs/tags/{tag}"
    existing_local = run_git(repo, ["rev-parse", "--verify", "--quiet", local_tag_ref], check=False)
    if existing_local.returncode == 0:
        tag_type = run_git(repo, ["cat-file", "-t", local_tag_ref]).stdout.strip()
        tag_commit = run_git(repo, ["rev-parse", f"{local_tag_ref}^{{commit}}"]).stdout.strip()
        if tag_type != "tag" or tag_commit != head_sha:
            raise ValueError(
                f"Local tag {tag} already exists and does not match an annotated tag on HEAD ({head_sha})."
            )
    else:
        run_git(repo, ["tag", "-a", tag, "-m", f"BroScribe {version}", head_sha])
    if not args.no_push:
        run_git(repo, ["push", "origin", local_tag_ref])

    if args.json:
        print(json.dumps({**status, "pushed": not args.no_push}, indent=2))
    else:
        action = "Created and pushed" if not args.no_push else "Created local"
        print(f"{action} annotated tag {tag}.")
    return 0


def _cap_nightly_notes(text: str, max_bytes: int = MAX_NIGHTLY_NOTES_BYTES) -> str:
    """Cap nightly notes to `max_bytes` UTF-8 bytes so signing never hits manifest limits."""
    encoded = text.encode("utf-8")
    if len(encoded) <= max_bytes:
        return text
    notice = _NIGHTLY_TRUNCATION_NOTICE
    budget = max_bytes - len(notice.encode("utf-8"))
    if budget <= 0:
        return encoded[:max_bytes].decode("utf-8", errors="ignore")
    kept: list[str] = []
    used = 0
    for line in text.splitlines():
        line_bytes = len(line.encode("utf-8"))
        sep = 1 if kept else 0
        if used + sep + line_bytes > budget:
            break
        kept.append(line)
        used += sep + line_bytes
    if not kept:
        return encoded[:budget].decode("utf-8", errors="ignore").rstrip() + notice
    while kept and (not kept[-1].strip() or kept[-1].startswith("### ")):
        kept.pop()
    return "\n".join(kept).rstrip() + notice


def render_nightly_notes(
    repo: Path,
    *,
    commit_sha: str | None = None,
    build_number: int | None = None,
    release_date: str | None = None,
    include_internal: bool = False,
) -> str:
    """Render user-facing release notes for a rolling nightly pre-release from `main`."""
    version, _ = read_workspace_info(repo)
    reachable_tags = list_reachable_semver_tags(repo)
    previous_tag = reachable_tags[0][1] if reachable_tags else None
    sha = (commit_sha or run_git(repo, ["rev-parse", "HEAD"]).stdout.strip()).strip()
    short_sha = sha[:8] if sha else "unknown"
    chosen_date = release_date or datetime.now(timezone.utc).strftime("%Y-%m-%d")

    commits = list_commits_since(repo, previous_tag)
    classified = [classify_commit(c, include_internal=include_internal) for c in commits]
    included = [c for c in classified if c.section is not None]

    changelog_path = repo / "CHANGELOG.md"
    intro, existing_sections, mentioned_prs = ("", {}, set())
    if changelog_path.is_file():
        intro, existing_sections, mentioned_prs = parse_unreleased_section(
            changelog_path.read_text(encoding="utf-8")
        )

    header_parts = [f"version {version}", f"commit {short_sha}", chosen_date]
    if build_number is not None:
        header = f"Nightly build {build_number} ({', '.join(header_parts)})."
    else:
        header = f"Nightly pre-release ({', '.join(header_parts)})."

    lines: list[str] = [header]
    if previous_tag:
        lines.extend(["", f"Changes since {previous_tag}:"])

    if intro:
        lines.extend(["", intro])

    merged: dict[str, list[str]] = {k: list(v) for k, v in existing_sections.items()}
    for item in included:
        if not item.section or not item.bullet:
            continue
        if item.pr_number and item.pr_number in mentioned_prs:
            continue
        merged.setdefault(item.section, []).append(item.bullet)

    ordered_headings = [h for h in CANONICAL_SECTIONS if merged.get(h)]
    extra_headings = [h for h in merged if h not in CANONICAL_SECTIONS and merged.get(h)]

    if ordered_headings or extra_headings:
        for heading in [*ordered_headings, *extra_headings]:
            lines.extend(["", f"### {heading}", ""])
            lines.extend(merged[heading])
    elif not intro:
        fallback = (
            f"No user-facing changes recorded since `{previous_tag}`."
            if previous_tag
            else "Early pre-release build from `main`."
        )
        lines.extend(["", fallback])

    return _cap_nightly_notes("\n".join(lines).rstrip() + "\n")


def cmd_nightly_notes(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    notes = render_nightly_notes(
        repo,
        commit_sha=args.commit or None,
        build_number=args.build if args.build else None,
        release_date=args.date or None,
        include_internal=args.include_internal,
    )
    if args.out:
        Path(args.out).write_text(notes, encoding="utf-8")
    else:
        print(notes, end="")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Automate BroScribe release preparation and tagging.")
    sub = parser.add_subparsers(dest="command", required=True)

    def add_plan_flags(p: argparse.ArgumentParser) -> None:
        p.add_argument("--repo", default=str(REPO), help="Path to repository root.")
        p.add_argument(
            "--bump",
            choices=("auto", "patch", "minor", "major"),
            default="auto",
            help="SemVer bump strategy (default: auto).",
        )
        p.add_argument("--version", default="", help="Explicit target version X.Y.Z (overrides --bump).")
        p.add_argument("--date", default="", help="Release date YYYY-MM-DD (default: today UTC).")
        p.add_argument("--repo-url", default="", help="GitHub repository URL for CHANGELOG compare links.")
        p.add_argument(
            "--include-internal",
            action="store_true",
            help="Include internal ci/docs/test/chore commits in the generated changelog.",
        )
        p.add_argument("--markdown-summary", default="", help="Write a Markdown summary to this file.")
        p.add_argument("--json", action="store_true", help="Print machine-readable JSON.")

    p_plan = sub.add_parser("plan", help="Preview the next version and generated changelog without editing files.")
    add_plan_flags(p_plan)
    p_plan.add_argument("--github-output", default="", help="Append key=value outputs to GITHUB_OUTPUT.")
    p_plan.set_defaults(func=cmd_plan)

    p_apply = sub.add_parser("apply", help="Update Cargo.toml, Cargo.lock, and CHANGELOG.md.")
    add_plan_flags(p_apply)
    p_apply.add_argument("--pr-body-out", default="", help="Write the rendered PR body to this file.")
    p_apply.add_argument(
        "--verify-cargo",
        action="store_true",
        help="Run `cargo metadata --locked --format-version 1` for the full dependency graph (may download crates).",
    )
    p_apply.add_argument("--open-pr", action="store_true", help="Create branch, commit, push, and open PR via gh.")
    p_apply.add_argument("--base", default="main", help="Base branch for --open-pr (default: main).")
    p_apply.add_argument("--force", action="store_true", help="Reset existing local/remote release branch.")
    p_apply.set_defaults(func=cmd_apply)

    p_check = sub.add_parser("check-tag", help="Check whether HEAD is an untagged, ready release commit.")
    p_check.add_argument("--repo", default=str(REPO), help="Path to repository root.")
    p_check.add_argument("--require-full-ci", metavar="OWNER/REPO",
                         help="Before approving a tag, verify the full main CI run for HEAD on GitHub.")
    p_check.add_argument("--tags-file", default="", help="File listing remote tags (plain or git ls-remote format).")
    p_check.add_argument("--releases-json", default="", help="File with GitHub Releases JSON response.")
    p_check.add_argument(
        "--require-bump-from-parent",
        action="store_true",
        help="Require HEAD's Cargo.toml version to strictly exceed HEAD~1's version.",
    )
    p_check.add_argument(
        "--fail-on-invalid-bump",
        action="store_true",
        help="Exit 1 when HEAD bumped Cargo.toml version but failed release-tag readiness checks.",
    )
    p_check.add_argument("--github-output", default="", help="Append key=value outputs to GITHUB_OUTPUT.")
    p_check.add_argument("--json", action="store_true", help="Print machine-readable JSON.")
    p_check.set_defaults(func=cmd_check_tag)

    p_tag = sub.add_parser("tag", help="Create and push annotated tag vX.Y.Z locally if HEAD is ready.")
    p_tag.add_argument("--repo", default=str(REPO), help="Path to repository root.")
    p_tag.add_argument("--no-push", action="store_true", help="Create the annotated tag locally without pushing.")
    p_tag.add_argument("--json", action="store_true", help="Print machine-readable JSON.")
    p_tag.set_defaults(func=cmd_tag)

    p_nightly = sub.add_parser("nightly-notes", help="Render automatic release notes for a nightly pre-release.")
    p_nightly.add_argument("--repo", default=str(REPO), help="Path to repository root.")
    p_nightly.add_argument("--commit", default="", help="Commit SHA to cite (default: HEAD).")
    p_nightly.add_argument("--build", type=int, default=0, help="Build number to cite.")
    p_nightly.add_argument("--date", default="", help="Build date YYYY-MM-DD (default: today UTC).")
    p_nightly.add_argument("--include-internal", action="store_true", help="Include internal commits.")
    p_nightly.add_argument("--out", default="", help="Write Markdown notes to this file instead of stdout.")
    p_nightly.set_defaults(func=cmd_nightly_notes)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except (ValueError, OSError, subprocess.CalledProcessError) as err:
        print(f"prepare-release: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
