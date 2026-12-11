#!/usr/bin/env python3
"""Resolve a GitHub automation token from either a GitHub App or a Fine-grained PAT.

Stdlib-only (uses `openssl` for RS256 JWT signing) so BroScribe workflows need zero
third-party GitHub Actions (AGENTS.md, docs/release.md).

Credential lookup order (environment variables):
  1. GitHub App: `RELEASE_APP_ID` + `RELEASE_APP_PRIVATE_KEY` (raw PEM or base64 PEM)
     Mints a short-lived installation token scoped strictly to `GITHUB_REPOSITORY`
     and the requested minimal `--permissions` (e.g. `contents:write,pull_requests:write`).
  2. Fine-grained PAT: `RELEASE_AUTOMATION_TOKEN`
     Uses the token directly (no revocation on exit).

Subcommands:
  mint    Write the token to `--token-file` (mode 0600) and emit `kind=app|pat` on stdout.
  revoke  Revoke a GitHub App installation token read from `--token-file` via
          `DELETE /installation/token`. Safe no-op if `--kind pat`.

Never logs private keys, JWTs, or installation tokens.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

DEFAULT_API_URL = "https://api.github.com"
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
APP_ID_RE = re.compile(r"^[0-9]+$")
PERM_RE = re.compile(r"^[a-z_]+:(read|write)$")


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def decode_private_key(raw: str) -> bytes:
    """Accept either raw PEM text (including escaped `\\n`) or base64-encoded PEM."""
    text = raw.strip()
    if not text:
        raise ValueError("RELEASE_APP_PRIVATE_KEY is empty.")
    if "\\n" in text and "\n" not in text:
        text = text.replace("\\n", "\n")
    if text.startswith("-----BEGIN "):
        return (text.rstrip() + "\n").encode("utf-8")
    compact = "".join(text.split())
    try:
        decoded = base64.b64decode(compact, validate=True)
    except (binascii.Error, ValueError):
        raise ValueError("RELEASE_APP_PRIVATE_KEY must be PEM text or base64-encoded PEM.") from None
    if not decoded.lstrip().startswith(b"-----BEGIN "):
        raise ValueError("Decoded RELEASE_APP_PRIVATE_KEY does not look like a PEM private key.")
    return decoded


def sign_rs256_jwt(app_id: str, key_pem: bytes, *, now: int | None = None) -> str:
    if not APP_ID_RE.fullmatch(app_id.strip()):
        raise ValueError("RELEASE_APP_ID must be a numeric GitHub App ID.")
    ts = int(time.time()) if now is None else int(now)
    header = _b64url(json.dumps({"alg": "RS256", "typ": "JWT"}, separators=(",", ":")).encode("utf-8"))
    payload = _b64url(
        json.dumps(
            {"iat": ts - 60, "exp": ts + 540, "iss": app_id.strip()},
            separators=(",", ":"),
        ).encode("utf-8")
    )
    signing_input = f"{header}.{payload}".encode("ascii")

    old_umask = os.umask(0o077)
    try:
        with tempfile.TemporaryDirectory(prefix="broscribe-app-key.") as tmp:
            key_path = Path(tmp) / "app.pem"
            fd = os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            try:
                os.write(fd, key_pem)
            finally:
                os.close(fd)
            try:
                proc = subprocess.run(
                    ["openssl", "dgst", "-sha256", "-sign", str(key_path)],
                    input=signing_input,
                    capture_output=True,
                    check=True,
                )
            except FileNotFoundError:
                raise ValueError("`openssl` is required to sign a GitHub App JWT.") from None
            except subprocess.CalledProcessError as err:
                msg = err.stderr.decode("utf-8", errors="replace").strip()
                raise ValueError(f"openssl failed to sign GitHub App JWT: {msg}") from None
            finally:
                try:
                    key_path.unlink(missing_ok=True)
                except OSError:
                    pass
    finally:
        os.umask(old_umask)

    return f"{header}.{payload}.{_b64url(proc.stdout)}"


def parse_permissions(spec: str) -> dict[str, str]:
    perms: dict[str, str] = {}
    for entry in spec.split(","):
        item = entry.strip()
        if not item:
            continue
        if not PERM_RE.fullmatch(item):
            raise ValueError(f"Invalid permission {item!r}: expected `<scope>:read` or `<scope>:write`.")
        scope, level = item.split(":", 1)
        perms[scope] = level
    if not perms:
        raise ValueError("At least one permission must be requested.")
    return perms


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise RuntimeError(f"Refusing HTTP {code} redirect while carrying GitHub credentials.")


def api_json(
    url: str,
    *,
    method: str = "GET",
    bearer: str,
    body: dict | None = None,
    timeout: int = 30,
    retries: int = 3,
) -> tuple[int, dict]:
    if not url.startswith("https://"):
        raise ValueError(f"GitHub API URL must use https:// (got {url!r}).")
    data = None if body is None else json.dumps(body).encode("utf-8")
    headers = {
        "Accept": "application/vnd.github+json",
        "Authorization": f"Bearer {bearer}",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "BroScribe-release-auth",
    }
    if data is not None:
        headers["Content-Type"] = "application/json"
    opener = urllib.request.build_opener(_NoRedirectHandler())
    for attempt in range(1, retries + 1):
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with opener.open(req, timeout=timeout) as resp:
                raw = resp.read()
                payload = json.loads(raw.decode("utf-8")) if raw else {}
                return resp.status, payload
        except urllib.error.HTTPError as err:
            detail = ""
            try:
                err_body = json.loads(err.read().decode("utf-8", errors="replace"))
                detail = err_body.get("message", "")
            except Exception:
                pass
            if 500 <= err.code < 600 and attempt < retries:
                time.sleep(attempt * 3)
                continue
            raise RuntimeError(
                f"GitHub API {method} {url} returned HTTP {err.code}" + (f": {detail}" if detail else "")
            ) from None
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            if attempt < retries:
                time.sleep(attempt * 3)
                continue
            detail = getattr(err, "reason", str(err))
            raise RuntimeError(f"GitHub API {method} {url} failed: {detail}") from None
    raise RuntimeError(f"GitHub API {method} {url} exhausted retries.")


def lookup_app_git_identity(jwt: str, installation_token: str, api_url: str) -> tuple[str, str]:
    """Resolve the verified `<id>+<slug>[bot]@users.noreply.github.com` git identity when available."""
    fallback = ("BroScribe Release Bot", "noreply@users.noreply.github.com")
    try:
        _, app = api_json(f"{api_url.rstrip('/')}/app", method="GET", bearer=jwt, retries=2)
        slug = app.get("slug")
        if not isinstance(slug, str) or not slug:
            return fallback
        # GET /users/{username} accepts an installation access token (not an App JWT).
        _, user = api_json(
            f"{api_url.rstrip('/')}/users/{slug}%5Bbot%5D",
            method="GET",
            bearer=installation_token,
            retries=2,
        )
        bot_id = user.get("id")
        if type(bot_id) is int:
            return (f"{slug}[bot]", f"{bot_id}+{slug}[bot]@users.noreply.github.com")
    except Exception:
        pass
    return fallback


def mint_app_installation_token(
    *,
    app_id: str,
    key_pem: bytes,
    repository: str,
    permissions: dict[str, str],
    api_url: str = DEFAULT_API_URL,
) -> tuple[str, tuple[str, str]]:
    if not REPO_RE.fullmatch(repository):
        raise ValueError(f"Invalid repository {repository!r}: expected `owner/repo`.")
    _, repo_name = repository.split("/", 1)
    base = api_url.rstrip("/")
    jwt = sign_rs256_jwt(app_id, key_pem)

    _, inst = api_json(f"{base}/repos/{repository}/installation", method="GET", bearer=jwt)
    inst_id = inst.get("id")
    if type(inst_id) is not int:
        raise RuntimeError(f"GitHub App {app_id} is not installed on {repository}.")

    _, token_resp = api_json(
        f"{base}/app/installations/{inst_id}/access_tokens",
        method="POST",
        bearer=jwt,
        body={"repositories": [repo_name], "permissions": permissions},
    )
    token = token_resp.get("token")
    if not isinstance(token, str) or not token.strip():
        raise RuntimeError("GitHub installation token response did not contain a token.")
    clean_token = token.strip()
    identity = lookup_app_git_identity(jwt, clean_token, base)
    return clean_token, identity


def revoke_app_installation_token(token: str, *, api_url: str = DEFAULT_API_URL) -> None:
    base = api_url.rstrip("/")
    api_json(f"{base}/installation/token", method="DELETE", bearer=token.strip())


def write_secret_file(path: Path, value: str) -> None:
    old_umask = os.umask(0o077)
    try:
        if path.exists():
            path.unlink()
        data = value.encode("utf-8")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            view = memoryview(data)
            written = 0
            while written < len(data):
                count = os.write(fd, view[written:])
                if count <= 0:
                    raise OSError(f"Short write to {path} ({written}/{len(data)} bytes).")
                written += count
        except BaseException:
            os.close(fd)
            try:
                path.unlink()
            except OSError:
                pass
            raise
        os.close(fd)
    finally:
        os.umask(old_umask)


def resolve_token(
    *,
    env: dict[str, str],
    repository: str,
    permissions: dict[str, str],
    api_url: str = DEFAULT_API_URL,
) -> tuple[str, str, tuple[str, str]]:
    app_id = env.get("RELEASE_APP_ID", "").strip()
    app_key = env.get("RELEASE_APP_PRIVATE_KEY", "").strip()
    pat = env.get("RELEASE_AUTOMATION_TOKEN", "").strip()
    default_identity = ("BroScribe Release Bot", "noreply@users.noreply.github.com")

    if app_id or app_key:
        if not (app_id and app_key):
            raise ValueError(
                "Partial GitHub App configuration: set both RELEASE_APP_ID and RELEASE_APP_PRIVATE_KEY "
                "in the `release-automation` environment."
            )
        key_pem = decode_private_key(app_key)
        token, identity = mint_app_installation_token(
            app_id=app_id,
            key_pem=key_pem,
            repository=repository,
            permissions=permissions,
            api_url=api_url,
        )
        return "app", token, identity

    if pat:
        if any(ch.isspace() for ch in pat):
            raise ValueError("RELEASE_AUTOMATION_TOKEN must not contain whitespace.")
        return "pat", pat, default_identity

    raise ValueError(
        "No release automation credentials configured in the `release-automation` GitHub environment. "
        "Set either a Fine-grained PAT (`RELEASE_AUTOMATION_TOKEN`) or a GitHub App "
        "(`RELEASE_APP_ID` + `RELEASE_APP_PRIVATE_KEY`) with `contents: write` and `pull_requests: write` "
        "on this repository (see docs/release.md)."
    )


def cmd_mint(args: argparse.Namespace) -> int:
    repository = (args.repo or os.environ.get("GITHUB_REPOSITORY", "")).strip()
    api_url = (args.api_url or os.environ.get("GITHUB_API_URL", DEFAULT_API_URL)).strip()
    permissions = parse_permissions(args.permissions)
    kind, token, (git_name, git_email) = resolve_token(
        env=dict(os.environ),
        repository=repository,
        permissions=permissions,
        api_url=api_url,
    )
    token_path = Path(args.token_file)
    try:
        write_secret_file(token_path, token)
        if args.identity_file:
            Path(args.identity_file).write_text(f"{git_name}\n{git_email}\n", encoding="utf-8")
        print(kind, flush=True)
    except Exception:
        if kind == "app":
            try:
                revoke_app_installation_token(token, api_url=api_url)
            except Exception:
                print("release-auth: failed to revoke minted GitHub App token after handoff error.", file=sys.stderr)
        try:
            if token_path.exists():
                token_path.unlink()
        except OSError:
            pass
        raise
    return 0


def cmd_revoke(args: argparse.Namespace) -> int:
    if args.kind != "app":
        return 0
    token_path = Path(args.token_file)
    if not token_path.is_file():
        return 0
    token = token_path.read_text(encoding="utf-8").strip()
    if not token:
        return 0
    api_url = (args.api_url or os.environ.get("GITHUB_API_URL", DEFAULT_API_URL)).strip()
    revoke_app_installation_token(token, api_url=api_url)
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Resolve a GitHub App or PAT token for release workflows.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_mint = sub.add_parser("mint", help="Write resolved token to a mode-0600 file and print 'app' or 'pat'.")
    p_mint.add_argument("--token-file", required=True, help="Output path for the mode-0600 token file.")
    p_mint.add_argument("--identity-file", default="", help="Optional output file for git author name and email.")
    p_mint.add_argument(
        "--permissions",
        default="contents:write,pull_requests:write",
        help="Comma-separated GitHub App permissions (default: contents:write,pull_requests:write).",
    )
    p_mint.add_argument("--repo", default="", help="owner/repo (default: GITHUB_REPOSITORY).")
    p_mint.add_argument("--api-url", default="", help="GitHub API base URL (default: GITHUB_API_URL).")
    p_mint.set_defaults(func=cmd_mint)

    p_revoke = sub.add_parser("revoke", help="Revoke a GitHub App installation token (no-op for PAT).")
    p_revoke.add_argument("--token-file", required=True, help="Path to the mode-0600 token file.")
    p_revoke.add_argument("--kind", choices=("app", "pat"), required=True, help="Token kind printed by `mint`.")
    p_revoke.add_argument("--api-url", default="", help="GitHub API base URL (default: GITHUB_API_URL).")
    p_revoke.set_defaults(func=cmd_revoke)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except (ValueError, RuntimeError, OSError) as err:
        print(f"release-auth: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
