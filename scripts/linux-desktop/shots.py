"""README screenshot manifest, artifact validation and publish decision.

Standard library only, so the publish job can run it without installing
anything. Pixel hashes come from a small PNG decoder (8-bit RGB or RGBA,
not interlaced) and are the SHA-256 of the decoded RGBA bytes; they ignore
how the file was compressed, so they decide whether the screenshots changed.
The decoder is strict: only IHDR, IDAT and IEND chunks (what the capture
writes), the required size checked from IHDR before anything is inflated,
and a zlib stream that ends exactly where the image data ends.

    shots.py manifest <dir> --commit <sha>     write <dir>/manifest.json
    shots.py validate <dir> --commit <sha>     check a downloaded artifact
    shots.py decide <new manifest> [<published manifest>]
                                               print "publish" or "unchanged"
    shots.py source-commit <published manifest>
                                               print its source commit, if valid
    shots.py pr-comment <new manifest> [<published manifest>] --commit <sha> --run-url <url> [--artifact-url <url>] [--preview-url <url>] [--baseline-url <url>]
                                               render a Markdown PR summary comment
    shots.py upload-r2 <dir> [<published manifest>] --commit <sha> --prefix <prefix>
                                               upload changed/new PNGs to Cloudflare R2 (credentials via env)
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import hmac
import json
import os
import re
import struct
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from pathlib import Path

IMAGES = (
    "library.png",
    "meetings.png",
    "meeting.png",
    "meeting-dark.png",
    "people.png",
    "review.png",
    "search.png",
    "actions.png",
    "settings.png",
    "recording.png",
)
SCREEN_LABELS = {
    "library.png": "Today",
    "meetings.png": "Meetings",
    "meeting.png": "Meeting (light)",
    "meeting-dark.png": "Meeting (dark)",
    "people.png": "People",
    "review.png": "Review",
    "search.png": "Search",
    "actions.png": "Actions",
    "settings.png": "Settings (Privacy)",
    "recording.png": "Recording",
}
PR_COMMENT_MARKER = "<!-- broscribe-screenshots-pr-comment -->"
MANIFEST = "manifest.json"
EXPECTED_FILES = frozenset(IMAGES + (MANIFEST,))
WIDTH, HEIGHT = 1280, 800
MAX_IMAGE_BYTES = 8 * 1024 * 1024
MAX_MANIFEST_BYTES = 16 * 1024
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
# The only chunks the capture writes. Anything else (text, dates, tRNS
# transparency, palettes, gamma) is refused rather than half-supported.
ALLOWED_CHUNKS = frozenset({b"IHDR", b"IDAT", b"IEND"})
COMMIT = re.compile(r"[0-9a-f]{40}")
R2_ACCOUNT_ID = re.compile(r"[0-9a-f]{32}")
R2_BUCKET = re.compile(r"[a-z0-9][a-z0-9-]{1,61}[a-z0-9]")
R2_PREFIX = re.compile(r"[A-Za-z0-9][A-Za-z0-9/_-]{0,127}")
R2_CACHE_CONTROL = "public, max-age=1209600, immutable"
TRANSIENT_HTTP_STATUS = frozenset({429, 500, 502, 503, 504})


class Invalid(ValueError):
    """The artifact or image is not what the capture produces."""


def chunks(data: bytes):
    """(type, body) of every chunk, with CRCs checked, ending at IEND."""
    if not data.startswith(PNG_SIGNATURE):
        raise Invalid("not a PNG file")
    at = len(PNG_SIGNATURE)
    first = True
    while True:
        if at + 8 > len(data):
            raise Invalid("truncated PNG chunk")
        length, kind = struct.unpack(">I4s", data[at:at + 8])
        if kind not in ALLOWED_CHUNKS:
            raise Invalid(f"unexpected {kind.decode('latin-1')!r} chunk")
        if (kind == b"IHDR") != first:
            raise Invalid("IHDR must be the first and only header chunk")
        first = False
        end = at + 8 + length
        if end + 4 > len(data):
            raise Invalid("truncated PNG chunk")
        body = data[at + 8:end]
        (crc,) = struct.unpack(">I", data[end:end + 4])
        if zlib.crc32(kind + body) != crc:
            raise Invalid(f"bad CRC in {kind!r} chunk")
        yield kind, body
        at = end + 4
        if kind == b"IEND":
            if body:
                raise Invalid("IEND chunk must be empty")
            if at != len(data):
                raise Invalid("data after IEND")
            return


def header(data: bytes) -> tuple[int, int, int]:
    """Width, height and colour type, from IHDR alone."""
    kind, body = next(chunks(data))
    if kind != b"IHDR" or len(body) != 13:
        raise Invalid("PNG does not start with IHDR")
    width, height, depth, colour, compression, filtering, interlace = struct.unpack(">IIBBBBB", body)
    if depth != 8 or colour not in (2, 6) or compression or filtering or interlace:
        raise Invalid("only 8-bit RGB or RGBA PNGs without interlacing are expected")
    return width, height, colour


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def describe(data: bytes, size: tuple[int, int] | None = (WIDTH, HEIGHT)) -> dict:
    """Hash the file and its decoded RGBA pixels without storing a second image.

    The dimensions are checked against `size` (None: any up to 8192) from
    IHDR, before any image data is inflated.
    """
    width, height, colour = header(data)
    if size is not None and (width, height) != size:
        raise Invalid(f"image is {width}x{height}, not {size[0]}x{size[1]}")
    if not 0 < width <= 8192 or not 0 < height <= 8192:
        raise Invalid("unexpected PNG dimensions")
    channels = 4 if colour == 6 else 3
    stride = width * channels
    expected = height * (stride + 1)
    idat = b"".join(body for kind, body in chunks(data) if kind == b"IDAT")
    inflater = zlib.decompressobj()
    try:
        raw = inflater.decompress(idat, expected + 1)
    except zlib.error as error:
        raise Invalid(f"PNG image data does not inflate: {error}") from None
    if len(raw) != expected or inflater.unconsumed_tail:
        raise Invalid("PNG image data has the wrong size")
    if not inflater.eof or inflater.unused_data:
        raise Invalid("PNG image data does not end with its zlib stream")
    pixels = hashlib.sha256()
    zeros = bytes(stride)
    if channels == 3:
        out = bytearray(width * 4)
        out[3::4] = b"\xff" * width
    previous = bytearray(stride)
    for y in range(height):
        start = y * (stride + 1)
        kind = raw[start]
        line = bytearray(raw[start + 1:start + 1 + stride])
        if kind == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i - channels]) & 0xFF
        elif kind == 2:
            # Solid backgrounds often repeat the entire previous row.
            if line == zeros:
                line = previous
            else:
                line = bytearray((x + p) & 0xFF for x, p in zip(line, previous))
        elif kind == 3:
            for i in range(stride):
                left = line[i - channels] if i >= channels else 0
                line[i] = (line[i] + ((left + previous[i]) >> 1)) & 0xFF
        elif kind == 4:
            for i in range(stride):
                if i >= channels:
                    left, corner = line[i - channels], previous[i - channels]
                else:
                    left = corner = 0
                # With equal neighbours above, the Paeth predictor is exactly left.
                up = previous[i]
                predictor = left if up == corner else _paeth(left, up, corner)
                line[i] = (line[i] + predictor) & 0xFF
        elif kind != 0:
            raise Invalid(f"unknown PNG filter {kind}")
        previous = line
        if channels == 3:
            out[0::4], out[1::4], out[2::4] = line[0::3], line[1::3], line[2::3]
            pixels.update(out)
        else:
            pixels.update(line)
    return {
        "sha256": hashlib.sha256(data).hexdigest(),
        "pixels_sha256": pixels.hexdigest(),
        "width": width,
        "height": height,
    }


def build_manifest(folder: Path, commit: str) -> dict:
    if not COMMIT.fullmatch(commit):
        raise Invalid("source commit must be 40 lowercase hex digits")
    images = {}
    for name in IMAGES:
        try:
            images[name] = describe((folder / name).read_bytes())
        except Invalid as error:
            raise Invalid(f"{name}: {error}") from None
    return {"source_commit": commit, "images": images}


def write_manifest(folder: Path, commit: str) -> dict:
    manifest = build_manifest(folder, commit)
    (folder / MANIFEST).write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return manifest


def _read_limited(path: Path, limit: int) -> bytes:
    if path.is_symlink() or not path.is_file():
        raise Invalid(f"{path.name} is not a regular file")
    if path.stat().st_size > limit:
        raise Invalid(f"{path.name} is larger than {limit} bytes")
    return path.read_bytes()


def validate(folder: Path, commit: str) -> dict:
    """Check a downloaded artifact as data and return its manifest."""
    if folder.is_symlink() or not folder.is_dir():
        raise Invalid("artifact folder missing")
    names = {entry.name for entry in folder.iterdir()}
    if names != EXPECTED_FILES:
        raise Invalid(f"unexpected artifact files: {sorted(names ^ EXPECTED_FILES)}")
    try:
        manifest = json.loads(_read_limited(folder / MANIFEST, MAX_MANIFEST_BYTES))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise Invalid(f"manifest is not JSON: {error}") from None
    if not isinstance(manifest, dict) or set(manifest) != {"source_commit", "images"}:
        raise Invalid("manifest must hold exactly source_commit and images")
    if manifest["source_commit"] != commit or not COMMIT.fullmatch(commit):
        raise Invalid("manifest source_commit is not the commit being published")
    if not isinstance(manifest["images"], dict) or set(manifest["images"]) != set(IMAGES):
        raise Invalid(f"manifest must list exactly the {len(IMAGES)} expected images")
    for name in IMAGES:
        try:
            entry = describe(_read_limited(folder / name, MAX_IMAGE_BYTES))
        except Invalid as error:
            raise Invalid(f"{name}: {error}") from None
        if manifest["images"][name] != entry:
            raise Invalid(f"{name} does not match its manifest entry")
    return manifest


def pixel_map(manifest: dict | None) -> dict | None:
    """Image name to pixel hash for a current manifest, or None when incomplete."""
    try:
        images = manifest["images"]
        if not isinstance(images, dict) or set(images) != set(IMAGES):
            return None
        hashes = {}
        for name in IMAGES:
            digest = images[name]["pixels_sha256"]
            if not isinstance(digest, str) or not digest:
                return None
            hashes[name] = digest
        return hashes
    except (KeyError, TypeError):
        return None


def published_pixel_map(manifest: dict | None) -> dict[str, str] | None:
    """Image name to pixel hash for a published baseline (may list a different screen set)."""
    if not isinstance(manifest, dict):
        return None
    images = manifest.get("images")
    if not isinstance(images, dict) or not images:
        return None
    hashes: dict[str, str] = {}
    for name, entry in images.items():
        if not isinstance(name, str) or not isinstance(entry, dict):
            return None
        digest = entry.get("pixels_sha256")
        if not isinstance(digest, str) or not digest:
            return None
        hashes[name] = digest
    return hashes


def decide(new: dict, published: dict | None) -> str:
    """"unchanged" when the published set and every pixel hash match, else "publish"."""
    current = pixel_map(new)
    if current is None:
        raise Invalid("new manifest has no pixel hashes")
    return "unchanged" if published_pixel_map(published) == current else "publish"


def read_published(path: Path | None) -> dict | None:
    """The published manifest, or None when it is missing or not a JSON object."""
    if path is None or not path.is_file():
        return None
    try:
        manifest = json.loads(_read_limited(path, MAX_MANIFEST_BYTES))
    except (UnicodeDecodeError, json.JSONDecodeError, Invalid):
        return None
    return manifest if isinstance(manifest, dict) else None


def source_commit(manifest: dict | None) -> str:
    """The manifest's source commit when it is a full SHA, else ""."""
    commit = (manifest or {}).get("source_commit")
    return commit if isinstance(commit, str) and COMMIT.fullmatch(commit) else ""


def _validate_http_url(url: str, label: str) -> str:
    if not (url.startswith("https://") or url.startswith("http://")):
        raise Invalid(f"{label} must be an http(s) URL")
    if any(ch.isspace() or ch in "[]()<>" for ch in url):
        raise Invalid(f"{label} contains characters not allowed in Markdown links")
    return url


def _validate_base_url(url: str, label: str) -> str:
    cleaned = _validate_http_url(url, label).rstrip("/")
    parsed = urllib.parse.urlsplit(cleaned)
    if parsed.scheme != "https" or not parsed.netloc or parsed.query or parsed.fragment:
        raise Invalid(f"{label} must be an https base URL without query or fragment")
    return cleaned


def _validate_r2_prefix(prefix: str) -> str:
    if not R2_PREFIX.fullmatch(prefix) or prefix.endswith("/") or "//" in prefix or ".." in prefix.split("/"):
        raise Invalid("prefix must be a clean relative object path without '..' or leading/trailing '/'")
    return prefix


def changed_and_new(new: dict, published: dict | None) -> tuple[list[str], list[str]]:
    """Return `(changed, added)` screen names relative to `published`."""
    current = pixel_map(new)
    if current is None:
        raise Invalid("new manifest has no pixel hashes")
    baseline = published_pixel_map(published)
    if baseline is None:
        return [], list(IMAGES)
    changed = [name for name in IMAGES if name in baseline and current[name] != baseline[name]]
    added = [name for name in IMAGES if name not in baseline]
    return changed, added


def _hmac_sha256(key: bytes, message: str) -> bytes:
    return hmac.new(key, message.encode("utf-8"), hashlib.sha256).digest()


def _sign_sigv4(
    *,
    method: str,
    host: str,
    canonical_uri: str,
    headers: dict[str, str],
    payload_sha256: str,
    access_key_id: str,
    secret_access_key: str,
    amz_date: str,
    region: str = "auto",
    service: str = "s3",
    canonical_querystring: str = "",
) -> tuple[str, str]:
    """Compute AWS Signature Version 4 `(signed_headers, authorization)`."""
    date_stamp = amz_date[:8]
    canonical_items = sorted((k.lower(), " ".join(v.strip().split())) for k, v in headers.items())
    canonical_headers = "".join(f"{k}:{v}\n" for k, v in canonical_items)
    signed_headers = ";".join(k for k, _ in canonical_items)
    canonical_request = "\n".join(
        [
            method.upper(),
            canonical_uri,
            canonical_querystring,
            canonical_headers,
            signed_headers,
            payload_sha256,
        ]
    )
    credential_scope = f"{date_stamp}/{region}/{service}/aws4_request"
    string_to_sign = "\n".join(
        [
            "AWS4-HMAC-SHA256",
            amz_date,
            credential_scope,
            hashlib.sha256(canonical_request.encode("utf-8")).hexdigest(),
        ]
    )
    k_date = _hmac_sha256(f"AWS4{secret_access_key}".encode("utf-8"), date_stamp)
    k_region = _hmac_sha256(k_date, region)
    k_service = _hmac_sha256(k_region, service)
    k_signing = _hmac_sha256(k_service, "aws4_request")
    signature = hmac.new(k_signing, string_to_sign.encode("utf-8"), hashlib.sha256).hexdigest()
    authorization = (
        f"AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, "
        f"SignedHeaders={signed_headers}, Signature={signature}"
    )
    return signed_headers, authorization


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(req.full_url, code, f"unexpected redirect ({code})", headers, fp)


def upload_r2(
    folder: Path,
    *,
    commit: str,
    published: dict | None,
    prefix: str,
    account_id: str,
    bucket: str,
    public_url: str,
    access_key_id: str,
    secret_access_key: str,
    retries: int = 3,
    retry_delay: float = 2.0,
    timeout: float = 30.0,
    total_timeout: float = 120.0,
    _endpoint_override: str | None = None,
) -> tuple[str | None, list[str]]:
    """Validate `folder` as data and PUT changed/new PNGs to Cloudflare R2.

    Returns `(preview_base_url, uploaded_names)`, or `(None, [])` when every
    image matches the published baseline.
    """
    manifest = validate(folder, commit)
    account_id = account_id.lower()
    if not R2_ACCOUNT_ID.fullmatch(account_id):
        raise Invalid("R2_ACCOUNT_ID must be 32 hex digits")
    if not R2_BUCKET.fullmatch(bucket):
        raise Invalid("R2_BUCKET must be a valid lowercase bucket name")
    clean_prefix = _validate_r2_prefix(prefix)
    clean_public_url = _validate_base_url(public_url, "R2_PUBLIC_URL")
    if not access_key_id or not secret_access_key:
        raise Invalid("R2_ACCESS_KEY_ID and R2_SECRET_ACCESS_KEY must be set")
    if timeout <= 0 or total_timeout <= 0:
        raise Invalid("upload timeouts must be positive")

    changed, added = changed_and_new(manifest, published)
    selected = set(changed) | set(added)
    to_upload = [name for name in IMAGES if name in selected]
    if not to_upload:
        return None, []

    if _endpoint_override is not None:
        endpoint = _endpoint_override.rstrip("/")
        host = urllib.parse.urlsplit(endpoint).netloc
    else:
        host = f"{account_id}.r2.cloudflarestorage.com"
        endpoint = f"https://{host}"

    deadline = time.monotonic() + total_timeout
    opener = urllib.request.build_opener(_NoRedirect())
    for name in to_upload:
        data = _read_limited(folder / name, MAX_IMAGE_BYTES)
        payload_sha256 = hashlib.sha256(data).hexdigest()
        key = f"{clean_prefix}/{name}"
        canonical_uri = "/" + urllib.parse.quote(f"{bucket}/{key}", safe="/-_.~")
        url = f"{endpoint}{canonical_uri}"
        for attempt in range(1, retries + 1):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise Invalid(f"R2 upload of {name} exceeded overall {total_timeout:g}s deadline")
            request_timeout = min(timeout, remaining)
            amz_date = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            signed_headers_map = {
                "cache-control": R2_CACHE_CONTROL,
                "content-type": "image/png",
                "host": host,
                "x-amz-content-sha256": payload_sha256,
                "x-amz-date": amz_date,
            }
            _, authorization = _sign_sigv4(
                method="PUT",
                host=host,
                canonical_uri=canonical_uri,
                headers=signed_headers_map,
                payload_sha256=payload_sha256,
                access_key_id=access_key_id,
                secret_access_key=secret_access_key,
                amz_date=amz_date,
            )
            request = urllib.request.Request(
                url,
                data=data,
                method="PUT",
                headers={
                    "Host": host,
                    "Content-Type": "image/png",
                    "Cache-Control": R2_CACHE_CONTROL,
                    "x-amz-content-sha256": payload_sha256,
                    "x-amz-date": amz_date,
                    "Authorization": authorization,
                },
            )
            try:
                with opener.open(request, timeout=request_timeout) as response:
                    status = getattr(response, "status", 200)
                    if not 200 <= status < 300:
                        raise Invalid(f"R2 upload of {name} returned HTTP {status}")
                break
            except urllib.error.HTTPError as error:
                code = error.code
                error.close()
                if code in TRANSIENT_HTTP_STATUS and attempt < retries:
                    delay = retry_delay * attempt
                    if time.monotonic() + delay >= deadline:
                        raise Invalid(
                            f"R2 upload of {name} exceeded overall {total_timeout:g}s deadline"
                        ) from None
                    time.sleep(delay)
                    continue
                raise Invalid(f"R2 upload of {name} failed with HTTP {code}") from None
            except (urllib.error.URLError, TimeoutError, OSError) as error:
                if attempt < retries:
                    delay = retry_delay * attempt
                    if time.monotonic() + delay >= deadline:
                        raise Invalid(
                            f"R2 upload of {name} exceeded overall {total_timeout:g}s deadline"
                        ) from None
                    time.sleep(delay)
                    continue
                raise Invalid(f"R2 upload of {name} failed: {type(error).__name__}") from None

    return f"{clean_public_url}/{clean_prefix}", to_upload


def pr_comment(
    new: dict,
    published: dict | None,
    *,
    commit: str,
    run_url: str,
    artifact_url: str | None = None,
    preview_url: str | None = None,
    baseline_url: str | None = None,
) -> str:
    """Render a sticky Markdown PR summary comparing captured pixels to the baseline."""
    if not COMMIT.fullmatch(commit):
        raise Invalid("commit must be 40 lowercase hex digits")
    current = pixel_map(new)
    if current is None:
        raise Invalid("new manifest has no pixel hashes")
    _validate_http_url(run_url, "run_url")
    clean_artifact_url = _validate_http_url(artifact_url, "artifact_url") if artifact_url else None
    clean_preview_url = _validate_base_url(preview_url, "preview_url") if preview_url else None
    clean_baseline_url = _validate_base_url(baseline_url, "baseline_url") if baseline_url else None

    baseline = published_pixel_map(published)
    baseline_commit = source_commit(published)
    short_commit = commit[:7]
    changed, added = changed_and_new(new, published)

    if baseline is not None:
        removed = sorted(set(baseline) - set(IMAGES))
        if not changed and not added and not removed:
            headline = "### Screenshots — no visual changes"
        else:
            parts = []
            if changed:
                parts.append(f"{len(changed)} changed")
            if added:
                parts.append(f"{len(added)} new")
            if removed:
                parts.append(f"{len(removed)} removed")
            if len(parts) == 1 and changed:
                headline = f"### Screenshots — {len(changed)} of {len(IMAGES)} screens changed"
            else:
                headline = f"### Screenshots — {', '.join(parts)} (of {len(IMAGES)} screens)"
        if baseline_commit:
            subtitle = (
                f"Compared commit `{short_commit}` against the published "
                f"`screenshots` baseline (`{baseline_commit[:7]}`)."
            )
        else:
            subtitle = f"Compared commit `{short_commit}` against the published `screenshots` baseline."
    else:
        headline = "### Screenshots — captured (no published baseline)"
        subtitle = f"Captured commit `{short_commit}`; no published `screenshots` baseline exists yet."

    rows = [
        "| Screen | File | Status | Pixel SHA-256 |",
        "| --- | --- | --- | --- |",
    ]
    for name in IMAGES:
        label = SCREEN_LABELS[name]
        new_hash = current[name][:12]
        if baseline is None or name not in baseline:
            status = "New"
            hashes = f"`{new_hash}`"
        elif current[name] != baseline[name]:
            status = "Changed"
            hashes = f"`{baseline[name][:12]}` → `{new_hash}`"
        else:
            status = "Unchanged"
            hashes = f"`{new_hash}`"
        rows.append(f"| {label} | `{name}` | {status} | {hashes} |")

    previews: list[str] = []
    if clean_preview_url and (changed or added):
        before_label = f"Before (`{baseline_commit[:7]}`)" if baseline_commit else "Before"
        after_label = f"After (`{short_commit}`)"
        for name in IMAGES:
            label = SCREEN_LABELS[name]
            if name in changed:
                previews.extend(["", f"#### {label} (`{name}`) — Changed", ""])
                if clean_baseline_url:
                    previews.extend(
                        [
                            f"| {before_label} | {after_label} |",
                            "| --- | --- |",
                            f"| ![Before: {label}]({clean_baseline_url}/{name}) | ![After: {label}]({clean_preview_url}/{name}) |",
                        ]
                    )
                else:
                    previews.append(f"![After: {label}]({clean_preview_url}/{name})")
            elif name in added:
                previews.extend(
                    [
                        "",
                        f"#### {label} (`{name}`) — New",
                        "",
                        f"![{label}]({clean_preview_url}/{name})",
                    ]
                )

    if clean_artifact_url:
        footer = f"[Download screenshots artifact]({clean_artifact_url}) · [View workflow run]({run_url})"
    else:
        footer = f"[View workflow run and screenshots artifact]({run_url})"

    return "\n".join([PR_COMMENT_MARKER, headline, "", subtitle, "", *rows, *previews, "", footer]) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("manifest", "validate"):
        command = commands.add_parser(name)
        command.add_argument("folder", type=Path)
        command.add_argument("--commit", required=True)
    command = commands.add_parser("decide")
    command.add_argument("new", type=Path)
    command.add_argument("published", type=Path, nargs="?")
    command = commands.add_parser("source-commit", help="print a published manifest's commit, if any")
    command.add_argument("published", type=Path)
    command = commands.add_parser("pr-comment", help="render a Markdown PR summary comment")
    command.add_argument("new", type=Path)
    command.add_argument("published", type=Path, nargs="?")
    command.add_argument("--commit", required=True)
    command.add_argument("--run-url", required=True)
    command.add_argument("--artifact-url", default="")
    command.add_argument("--preview-url", default="")
    command.add_argument("--baseline-url", default="")
    command = commands.add_parser("upload-r2", help="upload changed/new PNGs to Cloudflare R2")
    command.add_argument("folder", type=Path)
    command.add_argument("published", type=Path, nargs="?")
    command.add_argument("--commit", required=True)
    command.add_argument("--prefix", required=True)
    command.add_argument("--timeout", type=float, default=120.0, help="overall upload deadline in seconds")
    args = parser.parse_args(argv)
    try:
        if args.command == "manifest":
            write_manifest(args.folder, args.commit)
        elif args.command == "validate":
            validate(args.folder, args.commit)
            print("artifact valid")
        elif args.command == "source-commit":
            print(source_commit(read_published(args.published)))
        elif args.command == "upload-r2":
            preview_url, uploaded = upload_r2(
                args.folder,
                commit=args.commit,
                published=read_published(args.published),
                prefix=args.prefix,
                account_id=os.environ.get("R2_ACCOUNT_ID", "").strip(),
                bucket=os.environ.get("R2_BUCKET", "").strip(),
                public_url=os.environ.get("R2_PUBLIC_URL", "").strip(),
                access_key_id=os.environ.get("R2_ACCESS_KEY_ID", "").strip(),
                secret_access_key=os.environ.get("R2_SECRET_ACCESS_KEY", "").strip(),
                total_timeout=args.timeout,
            )
            if preview_url:
                print(preview_url)
                print(f"uploaded {len(uploaded)} screenshot(s) to R2: {', '.join(uploaded)}", file=sys.stderr)
            else:
                print("no changed or new screenshots to upload to R2", file=sys.stderr)
        elif args.command == "pr-comment":
            sys.stdout.write(
                pr_comment(
                    json.loads(args.new.read_text(encoding="utf-8")),
                    read_published(args.published),
                    commit=args.commit,
                    run_url=args.run_url,
                    artifact_url=args.artifact_url or None,
                    preview_url=args.preview_url or None,
                    baseline_url=args.baseline_url or None,
                )
            )
        else:
            print(decide(json.loads(args.new.read_text(encoding="utf-8")), read_published(args.published)))
    except Invalid as error:
        print(f"{args.command}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
