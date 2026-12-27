"""Compare the release asset list with local packages, sidecars and the update envelope."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def digest(path: Path) -> str:
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


def downloaded_digest(tag: str, name: str) -> str:
    with tempfile.TemporaryDirectory() as tmp:
        for attempt in (1, 2, 3):
            try:
                subprocess.run(
                    ["gh", "release", "download", tag, "--pattern", name, "--dir", tmp, "--clobber"],
                    check=True,
                )
                break
            except subprocess.CalledProcessError:
                if attempt == 3:
                    raise
                time.sleep(attempt * 5)
        return digest(Path(tmp) / name)


def verify(tag: str, assets: list[dict], files: list[str]) -> None:
    label = "Published nightly" if tag == "nightly" else "Staged"
    remote = {asset["name"]: asset for asset in assets}
    local = {Path(p).name: Path(p) for p in files}
    if remote.keys() != local.keys():
        raise SystemExit(f"{label} asset mismatch: {sorted(remote)} != {sorted(local)}")
    for name, path in sorted(local.items()):
        size = path.stat().st_size
        if remote[name].get("size") != size:
            raise SystemExit(f"{label} size mismatch for {name}: {remote[name].get('size')} != {size}")
        expected = digest(path)
        actual = remote[name].get("digest")
        if actual:
            if actual != expected:
                raise SystemExit(f"{label} digest mismatch for {name}: {actual} != {expected}")
        elif (actual := downloaded_digest(tag, name)) != expected:
            source = "nightly" if tag == "nightly" else "staged"
            raise SystemExit(f"Downloaded {source} digest mismatch for {name}: {actual} != {expected}")
    print(f"verified {len(local)} {label.lower()} release assets")


if __name__ == "__main__":
    command, snapshot, *args = sys.argv[1:]
    release = json.loads(Path(snapshot).read_text(encoding="utf-8"))
    if command == "stale":
        existing = {asset["name"] for asset in release.get("assets", [])}
        for name in sorted(existing - {Path(p).name for p in args}):
            print(name)
    elif command == "verify":
        verify(args[0], release["assets"], args[1:])
    else:
        raise SystemExit(f"Unknown asset check: {command}")
