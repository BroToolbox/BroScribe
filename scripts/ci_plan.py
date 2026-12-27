"""Select CI work from Git trees and verify completed GitHub Actions jobs."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess

MAC = "macOS arm64 (clippy, tests)"
WINDOWS = "Windows x86-64 MSVC (clippy and tests)"
PR_NATIVE = {f"{platform} ({suite})" for platform in ("macOS arm64", "Windows x86-64 MSVC")
             for suite in ("unit", "integration")}
WINDOWS_RELEASE = "Windows x86-64 MSVC (release build)"
COMMON = {
    "Lock age, script tests and formatting",
    "Linux arm64 container (no Metal, build, tests)",
    "Linux x64 container (no Metal, build, tests)",
    "BroScribe CI",
}
EDITORIAL = {
    b"AGENTS.md", b"CHANGELOG.md", b"CONTRIBUTING.md", b"README.md", b"SECURITY.md",
    b"docs/acceptance.md", b"docs/install.md", b"docs/release.md",
    b".github/pull_request_template.md", b".coderabbit.yaml",
}


def api(slug: str, endpoint: str):
    result = subprocess.run(
        ["gh", "api", f"repos/{slug}/{endpoint}"], check=True, capture_output=True, timeout=15,
    )
    return json.loads(result.stdout)


def verified_run(slug: str, sha: str, *, pr: int | None = None, tree: str = "") -> int | None:
    """Require a single green run with every expected job, including both Linux legs."""
    runs = api(slug, f"actions/workflows/ci.yml/runs?head_sha={sha}&status=success&per_page=20")
    if pr is not None:
        # GitHub indexes PR runs by head SHA, but CI checks out the synthetic merge.
        # Its tree, recorded by the native jobs, must match the actual squash exactly.
        suffix = f" [PR {pr} tree {tree}]"
        required = COMMON | {name + suffix for name in PR_NATIVE}
    else:
        required = COMMON | {MAC, WINDOWS, WINDOWS_RELEASE}
    for run in runs["workflow_runs"]:
        if not (run["path"] == ".github/workflows/ci.yml" and run["head_sha"] == sha
                and run["head_repository"]["full_name"].casefold() == slug.casefold() and run["status"] == "completed"
                and run["conclusion"] == "success"):
            continue
        if pr is not None:
            if run["event"] != "pull_request":
                continue
        elif run["event"] not in ("push", "workflow_dispatch") or run["head_branch"] != "main":
            continue
        run_id = int(run["id"])
        # The default 'latest' filter includes successful jobs retained across reruns.
        jobs = api(slug, f"actions/runs/{run_id}/jobs?per_page=100")
        if jobs["total_count"] != len(jobs["jobs"]):
            continue
        expected = dict.fromkeys(required, "success")
        if pr is not None:
            expected[WINDOWS_RELEASE] = "skipped"
        actual = {job["name"]: job["conclusion"] for job in jobs["jobs"]}
        if len(actual) == len(jobs["jobs"]) and actual == expected:
            return run_id
    return None


def reusable_path(path: bytes) -> bool:
    # Dependency/cache inputs, packaging, Windows-specific and unknown changes get
    # a fresh release link. A version bump always changes the root Cargo.toml.
    return (path in EDITORIAL or path == b"docs/design.md"
            or (path.startswith(b"crates/") and path.endswith(b".rs")
                and not path.endswith(b"/build.rs") and b"windows" not in path)
            or path in (b"crates/broscribe-app/locales/en-US.json",
                        b"crates/broscribe-app/locales/fr-FR.json",
                        b"crates/broscribe-app/locales/pt-BR.json"))


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args])


def plan(event: str, base: str, sha: str, tree: str) -> str:
    if event not in ("pull_request", "push") or not re.fullmatch(r"[0-9a-f]{40}", base):
        return "full"
    diff = git("diff", "--no-renames", "--name-only", "-z", base, sha, "--")
    if not diff:
        return "full"
    paths = set(diff.removesuffix(b"\0").split(b"\0"))
    if event == "push":
        # Refresh long native tests, shipping links and caches on the first push
        # of each UTC day. Only consider a single, ordinary squash for reuse.
        if git("show", "-s", "--format=%P", sha).strip() != base.encode():
            return "full"
        if int(git("show", "-s", "--format=%ct", sha)) // 86400 != (
            int(git("show", "-s", "--format=%ct", base)) // 86400
        ):
            return "full"
    if paths <= EDITORIAL:
        return "docs"
    # The MCP router test compiles docs/design.md into the CLI test binary.
    if paths <= EDITORIAL | {b"docs/design.md"}:
        return "linux"
    if event == "pull_request" or not all(map(reusable_path, paths)):
        return "full"
    slug = os.environ["GITHUB_REPOSITORY"]
    pulls = api(slug, f"commits/{sha}/pulls")
    if len(pulls) != 1:
        return "full"
    pr = pulls[0]
    if (pr["merged_at"] and pr["merge_commit_sha"] == sha and pr["base"]["ref"] == "main"
            and pr["base"]["sha"] == base and pr["head"]["repo"]["full_name"] == slug):
        run = verified_run(slug, pr["head"]["sha"], pr=pr["number"], tree=tree)
        if run:
            print(f"Same tree tested in PR #{pr['number']} by {os.environ['GITHUB_SERVER_URL']}/{slug}/actions/runs/{run}")
            return "reuse"
    return "full"


if __name__ == "__main__":
    sha = os.environ["GITHUB_SHA"]
    tree = git("rev-parse", f"{sha}^{{tree}}").decode().strip()
    try:
        selected = plan(os.environ["GITHUB_EVENT_NAME"], os.environ.get("BASE_SHA", ""), sha, tree)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"::warning::Could not prove CI coverage ({type(error).__name__}). Running all jobs.")
        selected = "full"
    print(f"CI plan for tree {tree}: {selected}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(f"plan={selected}", file=output)
        print(f"tree={tree}", file=output)
