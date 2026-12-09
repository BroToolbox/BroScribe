#!/usr/bin/env python3
"""Verify tracked repository files obey BroScribe's privacy and secret rules (AGENTS.md).

Scans `git ls-files` (tracked files only, fast and offline) for:
  - files matching `*.private.*`, `.env`, `.env.*` (except `.env.example`)
  - signing/credential archives (`.p12`, `.pfx`, `.p8`, `.key`, `.keystore`)
  - PEM private-key headers inside tracked text files (outside test fixtures)

Exit status: 0 clean, 1 violation found, 2 git/IO error.
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
FORBIDDEN_SUFFIXES = frozenset({".p12", ".pfx", ".p8", ".key", ".keystore"})
PRIVATE_KEY_HEADER = re.compile(
    rb"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----"
)
# Synthetic unit-test fixtures may mention key headers in test strings.
FIXTURE_PATH_PARTS = ("/tests/", "tests/", "scripts/tests/")


def check_files(repo: Path, paths: list[str]) -> list[str]:
    problems: list[str] = []
    for rel in paths:
        lower = rel.lower()
        name = Path(rel).name.lower()
        suffix = Path(rel).suffix.lower()
        if ".private." in lower:
            problems.append(f"{rel}: tracked *.private.* file is forbidden")
            continue
        if name == ".env" or (name.startswith(".env.") and name != ".env.example"):
            problems.append(f"{rel}: tracked environment secret file is forbidden")
            continue
        if suffix in FORBIDDEN_SUFFIXES:
            problems.append(f"{rel}: tracked credential/key file ({suffix}) is forbidden")
            continue
        full = repo / rel
        if not full.is_file() or any(part in rel for part in FIXTURE_PATH_PARTS):
            continue
        if full.stat().st_size > 2 * 1024 * 1024:
            continue
        data = full.read_bytes()
        if PRIVATE_KEY_HEADER.search(data) and rel != "scripts/check-repo-hygiene.py":
            problems.append(f"{rel}: contains a PEM private key header")
    return problems


def main() -> int:
    try:
        out = subprocess.run(
            ["git", "ls-files", "-z"],
            cwd=REPO,
            check=True,
            capture_output=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"check-repo-hygiene: {error}", file=sys.stderr)
        return 2
    paths = [entry.decode("utf-8", errors="surrogateescape") for entry in out.split(b"\0") if entry]
    problems = check_files(REPO, paths)
    if problems:
        for problem in problems:
            print(f"check-repo-hygiene: {problem}", file=sys.stderr)
        return 1
    print(f"ok: {len(paths)} tracked files checked")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
