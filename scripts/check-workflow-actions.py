#!/usr/bin/env python3
"""Verify GitHub workflow actions obey BroScribe's supply-chain rules (AGENTS.md, docs/design.md §13).

Scans YAML files under `.github/workflows/` (and `.github/actions/` if present) and
requires every `uses:` directive to:
  - reference an official GitHub-authored action under `actions/*` (no third-party, local, or docker:// actions)
  - specify a version tag (`@vX` or `@vX.Y.Z`) or a full 40-character lowercase commit SHA
  - use normal block-style YAML (no flow-mapping/sequence, explicit-key, alias/anchor/tag, or escaped-key smuggling)

Because BroScribe keeps CI scripts free of third-party Python packages, this checker
inspects every line (without skipping comments, block scalars, or flow state) so
multiline quoted scalars, list-prefix scalars, and flow collections cannot desync it.

Exit status: 0 clean, 1 violation found, 2 usage/IO error.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent

FORBIDDEN_LINE_BREAKS = ("\x85", "\u2028", "\u2029")
USES_KEY = re.compile(
    r"^[ \t]*(?:-[ \t]+)*(?:uses|['\"]uses['\"])[ \t]*:(?P<rest>.*)$"
)
ANY_USES_TOKEN = re.compile(r"(?<![A-Za-z0-9_-])(?:uses|['\"]uses['\"])[ \t]*:")
EXPLICIT_KEY = re.compile(r"(?:^|[ \t,{\[])\?(?:[ \t]|$)")
ALIAS_KEY = re.compile(r"(?:^|[ \t,{\[])\*[A-Za-z0-9_-]+[ \t]*:(?:[ \t]|$)")
DECORATED_KEY = re.compile(
    r"^[ \t]*(?:-[ \t]+)*(?:&[A-Za-z0-9_-]+|!\S+)[ \t]+(?:[^:\n]*:|uses\b)"
)
ESCAPED_QUOTED_KEY = re.compile(r"\"[^\"\n]*\\[^\"\n]*\"[ \t]*:")
VALID_USES_REST = re.compile(
    r"^[ \t]*"
    r"(?P<quote>['\"]?)"
    r"actions/(?P<path>[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*)"
    r"@(?P<ref>v[0-9]+(?:\.[0-9]+\.[0-9]+)?|[0-9a-f]{40})"
    r"(?P=quote)"
    r"(?:[ \t]+#.*)?[ \t]*$"
)


def check_workflow_text(rel_path: str, text: str) -> list[str]:
    problems: list[str] = []
    if "\x00" in text:
        return [f"{rel_path}: contains NUL byte"]
    for ch in FORBIDDEN_LINE_BREAKS:
        if ch in text:
            return [f"{rel_path}: contains forbidden Unicode line separator U+{ord(ch):04X}"]

    normalized = text.replace("\r\n", "\n").replace("\r", "\n")

    for lineno, raw_line in enumerate(normalized.split("\n"), start=1):
        if not raw_line.strip(" \t"):
            continue

        if EXPLICIT_KEY.search(raw_line) or ALIAS_KEY.search(raw_line) or DECORATED_KEY.match(raw_line):
            problems.append(
                f"{rel_path}:{lineno}: explicit (`?`), anchored (`&`), aliased (`*`), or tagged (`!`) "
                "YAML keys are forbidden in workflow files"
            )
            continue
        if ESCAPED_QUOTED_KEY.search(raw_line):
            problems.append(
                f"{rel_path}:{lineno}: backslash-escaped quoted YAML keys are forbidden in workflow files"
            )
            continue

        match = USES_KEY.match(raw_line)
        if match:
            rest = match.group("rest")
            valid = VALID_USES_REST.match(rest)
            if not valid:
                problems.append(
                    f"{rel_path}:{lineno}: invalid `uses:` ({rest.strip()!r}); "
                    "only official `actions/<name>@vX` / `@vX.Y.Z` (or 40-char SHA) is allowed"
                )
            else:
                segments = valid.group("path").split("/")
                if any(seg in ("", ".", "..") for seg in segments):
                    problems.append(
                        f"{rel_path}:{lineno}: invalid path segment in `uses:` ({rest.strip()!r})"
                    )
        elif ANY_USES_TOKEN.search(raw_line):
            problems.append(
                f"{rel_path}:{lineno}: inline or flow-style `uses:` is forbidden; "
                "use block-style `uses: actions/<name>@vX`"
            )

    return problems


def workflow_files(root: Path) -> list[Path]:
    files: list[Path] = []
    workflows_dir = root / ".github" / "workflows"
    if workflows_dir.is_dir():
        for path in sorted(workflows_dir.rglob("*")):
            if path.is_file() and path.suffix.lower() in (".yml", ".yaml"):
                files.append(path)
    actions_dir = root / ".github" / "actions"
    if actions_dir.is_dir():
        for path in sorted(actions_dir.rglob("*")):
            if path.is_file() and path.suffix.lower() in (".yml", ".yaml"):
                files.append(path)
    return files


def check_repo(root: Path, *, io_errors: list[str] | None = None) -> tuple[int, list[str]]:
    files = workflow_files(root)
    problems: list[str] = []
    if io_errors is None:
        io_errors = problems
    workflows_dir = root / ".github" / "workflows"
    if not any(path.parent == workflows_dir for path in files):
        problems.append(f"{workflows_dir}: no workflow YAML files found")
    for path in files:
        rel = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except OSError as error:
            io_errors.append(f"{rel}: unable to read workflow file ({error})")
            continue
        except UnicodeDecodeError as error:
            problems.append(f"{rel}: unable to read UTF-8 workflow file ({error})")
            continue
        problems.extend(check_workflow_text(rel, text))
    return len(files), problems


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) > 1:
        print("usage: check-workflow-actions.py [repo-root]", file=sys.stderr)
        return 2
    io_errors: list[str] = []
    try:
        root = Path(args[0]).resolve() if args else REPO
        count, problems = check_repo(root, io_errors=io_errors)
    except OSError as error:
        print(f"check-workflow-actions: {error}", file=sys.stderr)
        return 2
    if problems or io_errors:
        for problem in problems + io_errors:
            print(f"check-workflow-actions: {problem}", file=sys.stderr)
        return 2 if io_errors else 1
    print(f"ok: {count} workflow files checked")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
