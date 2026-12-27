"""Validate the screenshots workflow and its manifest helper offline."""

import hashlib
from functools import cache
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import json
import os
import re
import runpy
import shutil
import struct
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest
import zlib
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from support import REPO

HARNESS = REPO / "scripts/linux-desktop"
spec = importlib.util.spec_from_file_location("linux_desktop_shots", HARNESS / "shots.py")
shots = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = shots
spec.loader.exec_module(shots)


class AccessibilityLookupTests(unittest.TestCase):
    def test_click_never_replays_when_the_target_disappears(self):
        class GLibError(Exception):
            pass

        node = mock.MagicMock()
        node.get_process_id.return_value = 42
        node.getRoleName.return_value = "button"
        node.name, node.description = "Expand view", ""
        node.getState().contains.return_value = False
        node.getAttributes.return_value = []
        actions = node.queryAction.return_value
        actions.nActions = 1
        actions.getName.return_value = "click"
        registry = mock.Mock()
        registry.getDesktop.return_value = [node]
        modules = {
            "pyatspi": SimpleNamespace(Registry=registry, STATE_FOCUSED=1),
            "gi.repository": SimpleNamespace(GLib=SimpleNamespace(Error=GLibError)),
        }
        script = str(HARNESS / "a11y.py")
        for delivered in (True, False):
            def activate(index):
                node.getRoleName.side_effect = GLibError("Unknown object")
                if not delivered:
                    raise GLibError("The application no longer exists")
                return True

            node.getRoleName.side_effect = None
            actions.doAction.side_effect = activate
            registry.reset_mock()
            actions.doAction.reset_mock()
            with (self.subTest(delivered=delivered), mock.patch.dict(sys.modules, modules),
                  mock.patch.object(sys, "argv", [script, "42", "click", node.name, "--timeout", "0.2"]),
                  mock.patch("builtins.print"), self.assertRaises(SystemExit) as result):
                runpy.run_path(script, run_name="__main__")
            self.assertEqual(result.exception.code == 0, delivered)
            actions.doAction.assert_called_once_with(0)
            registry.getDesktop.assert_called_once_with(0)

    def test_find_refreshes_the_tree_when_a_node_disappears(self):
        class GLibError(Exception):
            pass

        app = mock.MagicMock()
        app.get_process_id.return_value = 42
        app.getRoleName.side_effect = [
            GLibError("atspi_error: The application no longer exists (0)"),
            GLibError("atspi_error: /org/a11y/atspi/accessible/0/123456789 (1)"),
            "button", "button",
        ]
        app.name = "Open Observatory Night"
        app.description = ""
        app.getState().contains.return_value = False
        app.getAttributes.return_value = []
        registry = mock.Mock()
        registry.getDesktop.return_value = [app]
        modules = {
            "pyatspi": SimpleNamespace(Registry=registry, STATE_FOCUSED=1),
            "gi.repository": SimpleNamespace(GLib=SimpleNamespace(Error=GLibError)),
        }
        script = str(HARNESS / "a11y.py")
        argv = [script, "42", "find", "Open Observatory Night", "--role", "button"]
        with (mock.patch.dict(sys.modules, modules), mock.patch.object(sys, "argv", argv),
              mock.patch("builtins.print") as output, self.assertRaises(SystemExit) as result):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 0)
        self.assertEqual(registry.getDesktop.call_count, 3)
        self.assertEqual(json.loads(output.call_args.args[0])["name"], app.name)

    def test_walk_skips_none_children_from_concurrent_redraw(self):
        class GLibError(Exception):
            pass

        target = mock.MagicMock()
        target.__iter__.return_value = iter([])
        target.getRoleName.return_value = "heading"
        target.name = "Today"
        target.description = ""
        target.getState().contains.return_value = False
        target.getAttributes.return_value = []

        app = mock.MagicMock()
        app.get_process_id.return_value = 42
        app.__iter__.return_value = iter([None, target])
        app.getRoleName.return_value = "application"
        app.name = "broscribe-app"
        app.description = ""
        app.getState().contains.return_value = False
        app.getAttributes.return_value = []

        registry = mock.Mock()
        registry.getDesktop.return_value = [None, app]
        modules = {
            "pyatspi": SimpleNamespace(Registry=registry, STATE_FOCUSED=1),
            "gi.repository": SimpleNamespace(GLib=SimpleNamespace(Error=GLibError)),
        }
        script = str(HARNESS / "a11y.py")
        argv = [script, "42", "find", "Today", "--role", "heading"]
        with (mock.patch.dict(sys.modules, modules), mock.patch.object(sys, "argv", argv),
              mock.patch("builtins.print") as output, self.assertRaises(SystemExit) as result):
            runpy.run_path(script, run_name="__main__")
        self.assertEqual(result.exception.code, 0)
        self.assertEqual(json.loads(output.call_args.args[0])["name"], "Today")


def chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))


def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    return a if pa <= pb and pa <= pc else (b if pb <= pc else c)


def encode(width, height, pixels, channels=3, filters=(0,), extra=(), idat=None):
    """A PNG of `pixels` (rows of bytes), cycling through the given filters.

    `extra` chunks go between IHDR and IDAT; `idat` replaces the compressed
    image data."""
    stride = width * channels
    previous = bytes(stride)
    raw = bytearray()
    if filters == (0,):
        raw = b"".join(b"\0" + pixels[y * stride:(y + 1) * stride] for y in range(height))
        height = 0
    for y in range(height):
        row = pixels[y * stride:(y + 1) * stride]
        kind = filters[y % len(filters)]
        out = bytearray()
        for i, value in enumerate(row):
            left = row[i - channels] if i >= channels else 0
            corner = previous[i - channels] if i >= channels else 0
            predictor = (0, left, previous[i], (left + previous[i]) >> 1, paeth(left, previous[i], corner))[kind]
            out.append((value - predictor) & 0xFF)
        raw += bytes([kind]) + out
        previous = row
    header = struct.pack(">IIBBBBB", width, len(pixels) // stride, 8, 6 if channels == 4 else 2, 0, 0, 0)
    return (shots.PNG_SIGNATURE + chunk(b"IHDR", header) + b"".join(extra)
            + chunk(b"IDAT", zlib.compress(bytes(raw)) if idat is None else idat) + chunk(b"IEND", b""))


def solid(value: int, width=shots.WIDTH, height=shots.HEIGHT) -> bytes:
    return encode(width, height, bytes([value, value // 2, 255 - value]) * (width * height))


COMMIT = "a" * 40


@cache
def artifact_bytes(shade):
    # Share immutable bytes only. Each test can corrupt its files independently.
    with tempfile.TemporaryDirectory() as root:
        folder = Path(root)
        for index, name in enumerate(shots.IMAGES):
            (folder / name).write_bytes(solid(shade + index))
        shots.write_manifest(folder, COMMIT)
        return tuple((path.name, path.read_bytes()) for path in folder.iterdir())


def write_artifact(folder: Path, commit=COMMIT, shade=10):
    folder.mkdir(parents=True, exist_ok=True)
    for name, data in artifact_bytes(shade):
        if name == shots.MANIFEST and commit != COMMIT:
            manifest = json.loads(data)
            manifest["source_commit"] = commit
            data = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
        (folder / name).write_bytes(data)


class Decoder(unittest.TestCase):
    def test_every_filter_decodes_to_the_original_pixels(self):
        width, height = 7, 10
        for channels in (3, 4):
            pixels = bytes((x * 37 + y * 11 + c * 5) & 0xFF
                           for y in range(height) for x in range(width) for c in range(channels))
            data = encode(width, height, pixels, channels, filters=(0, 1, 2, 3, 4))
            if channels == 3:
                expected = b"".join(pixels[i:i + 3] + b"\xff" for i in range(0, len(pixels), 3))
            else:
                expected = pixels
            self.assertEqual(hashlib.sha256(expected).hexdigest(), shots.describe(data, None)["pixels_sha256"])

    def test_up_repeats_a_row_before_paeth_uses_it(self):
        for channels in (3, 4):
            row = bytes([12, 34, 56, 78][:channels]) * 7
            pixels = row * 2 + bytes(reversed(row))
            plain = encode(7, 3, pixels, channels)
            filtered = encode(7, 3, pixels, channels, filters=(0, 2, 4))
            self.assertEqual(shots.describe(plain, None)["pixels_sha256"],
                             shots.describe(filtered, None)["pixels_sha256"])

    def test_rgb_and_rgba_of_the_same_picture_hash_alike(self):
        rgb = bytes([1, 2, 3]) * 12
        rgba = bytes([1, 2, 3, 255]) * 12
        self.assertEqual(shots.describe(encode(4, 3, rgb), None)["pixels_sha256"],
                         shots.describe(encode(4, 3, rgba, 4), None)["pixels_sha256"])

    def test_compression_does_not_change_the_pixel_hash(self):
        pixels = bytes(range(256)) * 3 * 4
        plain, filtered = encode(32, 32, pixels), encode(32, 32, pixels, filters=(4, 1))
        self.assertNotEqual(plain, filtered)
        self.assertEqual(shots.describe(plain, None)["pixels_sha256"],
                         shots.describe(filtered, None)["pixels_sha256"])

    def test_rejects_corrupt_or_unexpected_files(self):
        good = encode(2, 2, bytes(12))
        broken = bytearray(good)
        broken[-20] ^= 1
        def with_header(depth, colour, interlace=0):
            body = struct.pack(">IIBBBBB", 2, 2, depth, colour, 0, 0, interlace)
            return shots.PNG_SIGNATURE + chunk(b"IHDR", body) + good[33:]

        cases = {
            "not a PNG": b"GIF89a" + good,
            "bad CRC": bytes(broken),
            "truncated": good[:-6],
            "trailing data": good + b"x",
            "16-bit": with_header(16, 2),
            "palette": with_header(8, 3),
            "interlaced": with_header(8, 2, 1),
            "short image data": encode(2, 2, bytes(12))[:33] + chunk(b"IDAT", zlib.compress(b"\0" * 5))
            + chunk(b"IEND", b""),
            "non-empty IEND": good[:-12] + chunk(b"IEND", b"x"),
        }
        for label, data in cases.items():
            with self.subTest(label), self.assertRaises(shots.Invalid):
                shots.describe(data, None)

    def test_only_the_chunks_the_capture_writes_are_accepted(self):
        for kind in (b"tEXt", b"tIME", b"iTXt", b"zTXt", b"eXIf", b"tRNS", b"gAMA", b"sRGB", b"PLTE",
                     b"pHYs", b"cHRM", b"bKGD", b"zzZz"):
            with self.subTest(kind), self.assertRaisesRegex(shots.Invalid, "unexpected"):
                shots.describe(encode(2, 2, bytes(12), extra=(chunk(kind, b"\0\0\0\0\0\0"),)), None)
        good = encode(2, 2, bytes(12))
        with self.assertRaisesRegex(shots.Invalid, "IHDR"):
            shots.describe(good[:33] + good[8:33] + good[33:], None)  # a second IHDR

    def test_transparency_is_refused(self):
        # RGB with a tRNS colour key would hash as opaque; it must not pass.
        rgb_key = encode(2, 2, bytes(12), extra=(chunk(b"tRNS", b"\0\0\0\0\0\0"),))
        with self.assertRaisesRegex(shots.Invalid, "tRNS"):
            shots.describe(rgb_key, None)

    def test_size_is_checked_before_inflating(self):
        # A wrong-size header with image data that would not even inflate:
        # the size error comes first, so a decompression bomb is never opened.
        for width, height in ((shots.WIDTH + 1, shots.HEIGHT), (8192, 8192), (1, 1)):
            data = encode(width, height, bytes(width * 3), idat=b"not zlib at all")
            with self.subTest((width, height)), self.assertRaisesRegex(shots.Invalid, "not 1280x800"):
                shots.describe(data)

    def test_zlib_stream_must_be_valid_and_complete(self):
        raw = b"\0" + bytes(6) + b"\0" + bytes(6)
        stream = zlib.compress(raw)
        cases = {
            "garbage": (b"\x78\x9c" + b"\xff" * 20, "does not inflate"),
            "missing checksum": (stream[:-4], "does not end"),
            "trailing bytes": (stream + b"\0\0", "does not end"),
            "second stream": (stream + zlib.compress(b"x"), "does not end"),
            "too much data": (zlib.compress(raw + b"\0"), "wrong size"),
        }
        for label, (idat, message) in cases.items():
            with self.subTest(label), self.assertRaisesRegex(shots.Invalid, message):
                shots.describe(encode(2, 2, bytes(12), idat=idat), None)
        self.assertEqual(2, shots.describe(encode(2, 2, bytes(12), idat=stream), None)["width"])


class Manifest(unittest.TestCase):
    def test_manifest_lists_the_expected_images_without_host_details(self):
        with tempfile.TemporaryDirectory() as folder:
            write_artifact(Path(folder))
            # Exercise the writer in the directory checked for leaked paths.
            shots.write_manifest(Path(folder), COMMIT)
            manifest = json.loads((Path(folder) / "manifest.json").read_text())
            self.assertEqual({"source_commit", "images"}, set(manifest))
            self.assertEqual(COMMIT, manifest["source_commit"])
            self.assertEqual(set(shots.IMAGES), set(manifest["images"]))
            for name, entry in manifest["images"].items():
                data = (Path(folder) / name).read_bytes()
                self.assertEqual(hashlib.sha256(data).hexdigest(), entry["sha256"])
                self.assertEqual((1280, 800), (entry["width"], entry["height"]))
            self.assertNotIn(folder, json.dumps(manifest))
            self.assertEqual(manifest, shots.validate(Path(folder), COMMIT))

    def test_manifest_refuses_wrong_sizes_and_commits(self):
        with tempfile.TemporaryDirectory() as folder:
            write_artifact(Path(folder))
            with self.assertRaises(shots.Invalid):
                shots.build_manifest(Path(folder), "HEAD")
            (Path(folder) / "recording.png").write_bytes(solid(1, 1280, 801))
            with self.assertRaises(shots.Invalid):
                shots.build_manifest(Path(folder), COMMIT)


class Validation(unittest.TestCase):
    def check_refused(self, change, message):
        with tempfile.TemporaryDirectory() as root:
            folder = Path(root) / "artifact"
            write_artifact(folder)
            change(folder)
            with self.assertRaisesRegex(shots.Invalid, message):
                shots.validate(folder, COMMIT)

    def test_exact_names_regular_files_and_size_cap(self):
        self.check_refused(lambda f: (f / "extra.png").write_bytes(solid(1)), "unexpected artifact files")
        self.check_refused(lambda f: (f / "meeting.png").unlink(), "unexpected artifact files")

        def huge(folder):
            with (folder / "library.png").open("ab") as file:
                file.truncate(shots.MAX_IMAGE_BYTES + 1)
        self.check_refused(huge, "larger than")

        def symlink(folder):
            (folder / "meeting.png").unlink()
            try:
                (folder / "meeting.png").symlink_to(folder / "library.png")
            except OSError as error:
                if getattr(error, "winerror", None) == 1314 or (
                    os.name != "posix" and isinstance(error, PermissionError)
                ):
                    self.skipTest(f"symlinks unavailable: {error}")
                raise
        self.check_refused(symlink, "not a regular file")

    def test_manifest_must_match_commit_and_recomputed_hashes(self):
        def manifest(change):
            def apply(folder):
                data = json.loads((folder / "manifest.json").read_text())
                change(data)
                (folder / "manifest.json").write_text(json.dumps(data))
            return apply

        self.check_refused(manifest(lambda m: m.update(source_commit="b" * 40)), "source_commit")
        self.check_refused(manifest(lambda m: m.update(extra=1)), "exactly source_commit")
        self.check_refused(manifest(lambda m: m["images"]["library.png"].update(pixels_sha256="0" * 64)),
                           "does not match")
        self.check_refused(manifest(lambda m: m["images"].pop("meeting.png")), f"exactly the {len(shots.IMAGES)}")
        self.check_refused(lambda f: (f / "meeting-dark.png").write_bytes(solid(99)), "does not match")
        self.check_refused(lambda f: (f / "manifest.json").write_text("[1"), "not JSON")

    def test_a_wrong_size_image_with_a_matching_manifest_is_refused(self):
        def resize(folder):
            (folder / "recording.png").write_bytes(solid(5, 1280, 720))
            data = json.loads((folder / "manifest.json").read_text())
            data["images"]["recording.png"] = shots.describe((folder / "recording.png").read_bytes(), None)
            (folder / "manifest.json").write_text(json.dumps(data))
        self.check_refused(resize, "not 1280x800")


class Decision(unittest.TestCase):
    def manifest(self, shade):
        with tempfile.TemporaryDirectory() as folder:
            write_artifact(Path(folder), shade=shade)
            return json.loads((Path(folder) / "manifest.json").read_text())

    def test_only_pixel_changes_publish(self):
        new = self.manifest(10)
        self.assertEqual("publish", shots.decide(new, None))
        self.assertEqual("publish", shots.decide(new, {"images": "garbage"}))
        self.assertEqual("publish", shots.decide(new, self.manifest(20)))
        same_pixels = json.loads(json.dumps(new))
        same_pixels["source_commit"] = "c" * 40
        for entry in same_pixels["images"].values():
            entry["sha256"] = "f" * 64
        self.assertEqual("unchanged", shots.decide(new, same_pixels))
        smaller_baseline = json.loads(json.dumps(same_pixels))
        smaller_baseline["images"].pop("settings.png")
        self.assertEqual("publish", shots.decide(new, smaller_baseline))
        larger_baseline = json.loads(json.dumps(same_pixels))
        larger_baseline["images"]["removed.png"] = dict(same_pixels["images"]["library.png"])
        self.assertEqual("publish", shots.decide(new, larger_baseline))

    def test_published_manifest_is_read_defensively(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "manifest.json"
            self.assertIsNone(shots.read_published(path))
            path.write_text("not json")
            self.assertIsNone(shots.read_published(path))
            path.write_text("[]")
            self.assertIsNone(shots.read_published(path))
            path.write_text(json.dumps({"source_commit": "HEAD; rm -rf /"}))
            self.assertEqual("", shots.source_commit(shots.read_published(path)))
            path.write_text(json.dumps({"source_commit": COMMIT}))
            self.assertEqual(COMMIT, shots.source_commit(shots.read_published(path)))


class Workflow(unittest.TestCase):
    def setUp(self):
        self.workflow = (REPO / ".github/workflows/screenshots.yml").read_text(encoding="utf-8")
        self.header, jobs = self.workflow.split("\njobs:\n", 1)
        parts = re.split(r"^  ([a-z_]+):\n", jobs, flags=re.MULTILINE)
        self.jobs = dict(zip(parts[1::2], parts[2::2], strict=True))

    def test_triggers_never_use_pull_request_target(self):
        self.assertNotIn("pull_request_target", self.workflow)
        self.assertIn("push:\n    branches: [main]\n    paths:", self.header)
        self.assertIn("pull_request:\n    branches: [main]\n    paths:", self.header)
        self.assertIn("workflow_dispatch:", self.header)
        expected = [
            "crates/**", "third_party/**", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/**",
            "scripts/linux-desktop/**", "scripts/docker-linux-test.sh",
            ".github/workflows/screenshots.yml",
        ]
        push, pull_request = self.header.split("\n  pull_request:\n", 1)
        for trigger in (push, pull_request.split("\n  workflow_dispatch:", 1)[0]):
            self.assertEqual(expected, re.findall(r"^      - '([^']+)'$", trigger, flags=re.MULTILINE))
        # publish recognises a newer run by the same paths.
        listed = self.jobs["publish"].split("SCREENSHOT_PATHS=(\n", 1)[1].split("\n            )\n", 1)[0]
        self.assertEqual(expected, re.findall(r"'([^']+)'", listed))
        self.assertIn('"${SCREENSHOT_PATHS[@]/#/:(glob)}"', self.jobs["publish"])

    def test_least_privilege(self):
        self.assertRegex(self.header, r"(?m)^permissions: \{\}$")
        self.assertEqual(["capture", "comment", "publish"], list(self.jobs))
        self.assertIn("    permissions:\n      contents: read\n", self.jobs["capture"])
        self.assertNotIn("write", self.jobs["capture"])
        self.assertIn(
            "    permissions:\n      contents: read\n      pull-requests: write\n",
            self.jobs["comment"],
        )
        self.assertNotIn("contents: write", self.jobs["comment"])
        self.assertIn("    permissions:\n      contents: write\n", self.jobs["publish"])
        self.assertEqual(1, len(re.findall(r"(?m)^ +contents: write$", self.workflow)))
        self.assertEqual(1, len(re.findall(r"(?m)^ +pull-requests: write$", self.workflow)))
        for job in ("capture", "publish"):
            self.assertNotIn("secrets.", self.jobs[job])
            self.assertNotIn("vars.", self.jobs[job])
            self.assertNotIn("environment:", self.jobs[job])
        self.assertIn("    environment: screenshots-preview\n", self.jobs["comment"])
        self.assertEqual(
            ["R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY"],
            sorted(set(re.findall(r"secrets\.([A-Z0-9_]+)", self.workflow))),
        )
        self.assertEqual(
            ["R2_ACCOUNT_ID", "R2_BUCKET", "R2_PUBLIC_URL"],
            sorted(set(re.findall(r"vars\.([A-Z0-9_]+)", self.workflow))),
        )
        # R2 credentials stay confined to the bounded upload step; GitHub token stays out of it.
        prep_step = self.jobs["comment"].split("      - name: Check PR head and fetch baseline\n", 1)[1].split(
            "      - name: Upload changed screenshots to R2\n", 1
        )[0]
        r2_step = self.jobs["comment"].split("      - name: Upload changed screenshots to R2\n", 1)[1].split(
            "      - name: Post or update the PR screenshot summary\n", 1
        )[0]
        post_step = self.jobs["comment"].split("      - name: Post or update the PR screenshot summary\n", 1)[1]
        for non_r2_step in (prep_step, post_step):
            self.assertNotIn("secrets.R2_", non_r2_step)
            self.assertNotIn("vars.R2_", non_r2_step)
        self.assertNotIn("github.token", r2_step)
        self.assertNotIn("GH_TOKEN", r2_step)
        self.assertNotIn("READ_TOKEN", r2_step)
        self.assertIn("        timeout-minutes: 2\n", r2_step)
        self.assertIn("        continue-on-error: true\n", r2_step)
        self.assertIn("--timeout 90", r2_step)

    def test_publish_and_comment_guards_are_exact(self):
        self.assertIn(
            "    if: github.event_name == 'pull_request' && "
            "github.event.pull_request.head.repo.full_name == github.repository\n",
            self.jobs["comment"],
        )
        self.assertIn("    needs: capture\n", self.jobs["comment"])
        self.assertIn("    timeout-minutes: 5\n", self.jobs["comment"])
        self.assertIn(
            "    if: github.repository == 'BroToolbox/BroScribe' && github.ref == 'refs/heads/main' && "
            "(github.event_name == 'push' || github.event_name == 'workflow_dispatch')\n",
            self.jobs["publish"],
        )
        self.assertIn("    needs: capture\n", self.jobs["publish"])
        self.assertIn("    timeout-minutes: 10\n", self.jobs["publish"])
        self.assertIn("    runs-on: ubuntu-24.04-arm\n", self.jobs["capture"])
        self.assertRegex(self.jobs["capture"], r"timeout-minutes: \d+")
        self.assertIn('CARGO_BUILD_JOBS: "4"', self.jobs["capture"])

    def test_actions_are_the_release_pins_and_nothing_else(self):
        release = (REPO / ".github/workflows/release.yml").read_text(encoding="utf-8")
        pins = dict(re.findall(r"uses: (actions/[a-z-]+)@([0-9a-f]{40})(?: # v[^\n]+)?\n", release))
        actions = re.findall(r"(?m)^\s+uses:\s*(\S+)", self.workflow)
        upload = f"actions/upload-artifact@{pins['actions/upload-artifact']}"
        download = f"actions/download-artifact@{pins['actions/download-artifact']}"
        restore = actions[0]
        self.assertRegex(restore, r"^actions/cache/restore@[0-9a-f]{40}$")
        self.assertEqual([restore, restore, upload, upload, download, download], actions)

    def test_capture_restores_the_caches_of_the_ci_arm64_job_and_saves_none(self):
        def cache_steps(job: str) -> str:
            steps = job[job.index("      - name: Restore shared Cargo registry cache\n"):]
            steps = steps[:steps.index("        run: python3 scripts/ci-cache.py normalize-vendor-mtimes")]
            return re.sub(r"(actions/cache/restore)@\S+(?: # v\S+)?", r"\1", steps)

        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        linux = ci.split("\n  linux:\n", 1)[1].split("\n  windows:\n", 1)[0]
        registry = ci.split("with: &registry_cache", 1)[1].split("\n\n", 1)[0]
        linux = linux.replace("with: *registry_cache", "with:" + registry)
        self.assertEqual(cache_steps(linux).replace("${{ matrix.arch }}", "arm64"), cache_steps(self.jobs["capture"]))
        for name in ("CARGO_REGISTRY_DIR: ${{ runner.temp }}/linux-cargo-cache/registry",
                     "TARGET_DIR: ${{ runner.temp }}/linux-cargo-cache/target"):
            self.assertIn(f"BROSCRIBE_LINUX_{name}\n", linux)
            self.assertIn(f"BROSCRIBE_LINUX_{name}\n", self.jobs["capture"])
        for job in ("comment", "publish"):
            self.assertNotIn("actions/cache", self.jobs[job])

    @unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires POSIX modes and bash")
    def test_private_desktop_mount_and_separate_diagnostics(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, body in (("docker", 'printf "%s\\n" "$@"'), ("timeout", "exit 17")):
                stub = root / name
                stub.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
                stub.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if not k.startswith("BROSCRIBE_LINUX_")}
            env.update(PATH=f"{tmp}{os.pathsep}{env['PATH']}", BROSCRIBE_XFCE_EVIDENCE=tmp,
                       BROSCRIBE_SHOT_COMMIT=COMMIT, TMPDIR=tmp)

            def run(name, *args):
                return subprocess.run(["bash", str(HARNESS / name), *args], env=env, capture_output=True, text=True)

            desktop = run("run.sh")
            self.assertEqual(desktop.returncode, 0, desktop.stderr)
            volume = next(line for line in desktop.stdout.splitlines() if line.endswith(":/evidence"))
            mount = Path(volume.removesuffix(":/evidence"))
            self.assertTrue(mount.resolve().is_relative_to(root.resolve()))
            self.assertEqual(mount.parent.stat().st_mode & 0o077, 0)
            self.assertEqual(mount.stat().st_mode & 0o007, 0o007)

            # Fail capture before copying any images. Its logs should still be collected.
            out = root / "shots"
            capture = run("screenshots.sh", f"{out}/")
            self.assertEqual(capture.returncode, 17, capture.stderr)
            self.assertTrue((root / "shots.diagnostics/session.log").exists())
            self.assertFalse(out.exists())
            nested = run("screenshots.sh", out, out / "logs")
            self.assertIn("diagnostics must be outside", nested.stderr)

    @unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "POSIX bash is required")
    def test_build_uses_the_given_folders_and_skips_the_speech_helper_when_seeded(self):
        with tempfile.TemporaryDirectory() as tmp:
            docker = Path(tmp) / "docker"
            docker.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n', encoding="utf-8")
            docker.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if not k.startswith("BROSCRIBE_LINUX_")}
            env["PATH"] = f"{tmp}{os.pathsep}{env['PATH']}"

            def build(*args: str, **folders: str) -> list[str]:
                return subprocess.run(["bash", str(HARNESS / "build.sh"), *args], env={**env, **folders},
                                      check=True, capture_output=True, text=True).stdout.splitlines()

            default = build()
            self.assertIn("broscribe-linux-cargo:/usr/local/cargo/registry", default)
            self.assertIn("broscribe-linux-target:/target", default)
            self.assertIn("SPEECH=-p broscribe-transcribe", default)
            seeded = build("--seeded", BROSCRIBE_LINUX_CARGO_REGISTRY_DIR="/cache/registry",
                           BROSCRIBE_LINUX_TARGET_DIR="/cache/target")
            self.assertIn("/cache/registry:/usr/local/cargo/registry", seeded)
            self.assertIn("/cache/target:/target", seeded)
            self.assertIn("SPEECH=", seeded)
            with self.assertRaises(subprocess.CalledProcessError):
                build(BROSCRIBE_LINUX_TARGET_DIR="target")
        # The desktops read the folders that build.sh wrote.
        for name in ("screenshots.sh", "run.sh"):
            script = (HARNESS / name).read_text(encoding="utf-8")
            self.assertIn('"${BROSCRIBE_LINUX_CARGO_REGISTRY_DIR:-broscribe-linux-cargo}:/usr/local/cargo/registry:ro"', script)
            self.assertIn('"${BROSCRIBE_LINUX_TARGET_DIR:-broscribe-linux-target}:/target:ro"', script)
        self.assertIn('"$harness/build.sh" --seeded\n', (HARNESS / "screenshots.sh").read_text(encoding="utf-8"))

    def test_checkout_matches_ci_and_token_stays_out_of_argv(self):
        ci = (REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        marker = "      - name: Check out the exact commit\n"
        # The supply-chain job fetches the parent for planning. Compare the
        # single-commit checkout used by the platform jobs.
        ci_checkout = ci.split(marker, 3)[2].split("      - name:", 1)[0]
        self.assertEqual(ci_checkout, self.jobs["capture"].split(marker, 1)[1].split("      - name:", 1)[0])
        checkout_alias = ci_checkout.split("run: &checkout_sha |", 1)[0] + "run: *checkout_sha\n\n"
        for job in ("comment", "publish"):
            self.assertEqual(checkout_alias, self.jobs[job].split(marker, 1)[1].split("      - name:", 1)[0])
        for section in (
            self.jobs["comment"].split("      - name: Check PR head and fetch baseline", 1)[1].split(
                "      - name: Upload changed screenshots to R2", 1
            )[0],
            self.jobs["publish"].split("      - name: Replace the screenshots branch", 1)[1],
        ):
            self.assertIn('echo "::add-mask::${auth}"', section)
            self.assertIn('export GIT_CONFIG_VALUE_0="AUTHORIZATION: basic ${auth}"', section)
            self.assertNotIn("git config", section.replace("git config core.autocrlf", ""))
            self.assertNotRegex(section, r"https://[^\s\"]*@")
        publish = self.jobs["publish"].split("      - name: Replace the screenshots branch", 1)[1]
        self.assertNotIn("${{ github.token }}@", self.workflow)
        self.assertIn('--force-with-lease="refs/heads/screenshots:${tip}"', publish)

    def test_concurrency(self):
        # Only main shares the serialized group; a manual run on another
        # branch must not queue behind (or hold up) main's publication.
        self.assertIn(
            "  group: ${{ github.ref == 'refs/heads/main' && 'screenshots-main' || "
            "format('screenshots-ref-{0}', github.ref) }}\n"
            "  cancel-in-progress: ${{ github.ref != 'refs/heads/main' }}\n",
            self.header,
        )

    def test_artifact_holds_only_the_expected_files(self):
        upload = self.jobs["capture"].split("      - name: Upload the screenshots\n", 1)[1]
        paths = re.findall(r"\$\{\{ runner\.temp \}\}/screenshots/(\S+)", upload)
        self.assertEqual(sorted(shots.EXPECTED_FILES), sorted(paths))
        # screenshots.sh, capture.sh and publish stay in sync with shots.IMAGES.
        screenshots_sh = (HARNESS / "screenshots.sh").read_text(encoding="utf-8")
        copied = re.findall(r"\b([a-z0-9-]+\.(?:png|json))\b", screenshots_sh.split('mkdir -p "$out"', 1)[1])
        self.assertEqual(sorted(shots.EXPECTED_FILES), sorted(copied))
        capture_sh = (HARNESS / "capture.sh").read_text(encoding="utf-8")
        captured = re.findall(r"(?m)^capture ([a-z0-9-]+\.png)\b", capture_sh)
        self.assertEqual(sorted(shots.IMAGES), sorted(captured))
        publish_copy = self.jobs["publish"].split('git init --quiet "$branch"', 1)[1].split("cat >", 1)[0]
        published_files = re.findall(r"\b([a-z0-9-]+\.(?:png|json))\b", publish_copy)
        self.assertEqual(sorted(shots.EXPECTED_FILES), sorted(published_files))
        self.assertIn("if-no-files-found: error", upload)
        self.assertIn("name: screenshots\n", upload)
        self.assertEqual(2, self.workflow.count("actions/download-artifact@"))
        for job in ("comment", "publish"):
            download = self.jobs[job].split("      - name: Download this run's screenshots\n", 1)[1]
            self.assertIn("path: ${{ runner.temp }}/screenshots-artifact\n", download)
            self.assertIn("          name: screenshots\n", download.split("      - name:", 1)[0])
            validate = self.jobs[job].split("      - name: Validate the artifact as data\n", 1)[1]
            self.assertIn('shots.py validate "$RUNNER_TEMP/screenshots-artifact" --commit "$GITHUB_SHA"',
                          validate.split("      - name:", 1)[0])

    def test_diagnostics_are_uploaded_only_on_failure_and_never_published(self):
        release = (REPO / ".github/workflows/release.yml").read_text(encoding="utf-8")
        upload_line = re.search(r"(?m)^        uses: actions/upload-artifact@[0-9a-f]{40}(?: # v[^\n]+)?$", release).group(0)
        step = self.jobs["capture"].split("      - name: Upload the failure diagnostics\n", 1)[1]
        self.assertEqual(
            "        if: failure()\n"
            f"{upload_line}\n"
            "        with:\n"
            "          name: screenshots-diagnostics\n"
            "          path: ${{ runner.temp }}/screenshots-diagnostics\n"
            "          if-no-files-found: ignore\n"
            "          retention-days: 3\n",
            step.split("\n      - name:", 1)[0].rstrip("\n") + "\n",
        )
        capture = self.jobs["capture"].split("      - name: Capture the screenshots", 1)[1]
        self.assertIn('"$RUNNER_TEMP/screenshots" "$RUNNER_TEMP/screenshots-diagnostics"',
                      capture.split("      - name:", 1)[0])
        self.assertNotIn("screenshots-diagnostics", self.jobs["comment"])
        self.assertNotIn("screenshots-diagnostics", self.jobs["publish"])

    @unittest.skipUnless(shutil.which("sed"), "sed is required")
    def test_build_script_extracts_image_and_packages_from_docker_linux_test(self):
        script = REPO / "scripts/docker-linux-test.sh"
        build = (HARNESS / "build.sh").read_text(encoding="utf-8")
        sed_expr = re.search(r"packages=\"\$\(sed -n '([^']+)'", build).group(1)
        packages = subprocess.run(
            ["sed", "-n", sed_expr, str(script)],
            check=True, capture_output=True, text=True,
        ).stdout.split()
        for needed in ("libpipewire-0.3-dev", "clang", "lld", "cmake", "ffmpeg"):
            self.assertIn(needed, packages)


@unittest.skipUnless(
    os.name == "posix" and shutil.which("bash") and shutil.which("git"),
    "POSIX bash and git are required",
)
class PublishStep(unittest.TestCase):
    """Run the publish step's script against a local bare repository."""

    def setUp(self):
        workflow = (REPO / ".github/workflows/screenshots.yml").read_text(encoding="utf-8")
        step = workflow.split("      - name: Replace the screenshots branch when the pixels changed\n", 1)[1]
        self.script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.server = self.root / "server"
        self.remote = self.server / "owner/repo.git"
        self.git("init", "--quiet", "--bare", "--initial-branch=main", str(self.remote))
        self.git("-C", str(self.remote), "config", "uploadpack.allowAnySHA1InWant", "true")
        self.source = self.root / "source"
        self.git("init", "--quiet", "--initial-branch=main", str(self.source))
        (self.source / "scripts/linux-desktop").mkdir(parents=True)
        shutil.copy(HARNESS / "shots.py", self.source / "scripts/linux-desktop/shots.py")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args, cwd=None):
        env = {**os.environ, "GIT_AUTHOR_NAME": "Synthetic", "GIT_AUTHOR_EMAIL": "synthetic@example.invalid",
               "GIT_COMMITTER_NAME": "Synthetic", "GIT_COMMITTER_EMAIL": "synthetic@example.invalid",
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        return subprocess.run(["git", *args], cwd=cwd, env=env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit_main(self, label, path="crates/change.txt"):
        # By default a screenshot input changes (a crate), as in a run that
        # the workflow's path filter starts.
        (self.source / path).parent.mkdir(parents=True, exist_ok=True)
        (self.source / path).write_text(label)
        self.git("add", "--all", cwd=self.source)
        self.git("commit", "--quiet", "-m", label, cwd=self.source)
        self.git("push", "--quiet", str(self.remote), "HEAD:refs/heads/main", cwd=self.source)
        return self.git("rev-parse", "HEAD", cwd=self.source)

    def publish(self, commit, shade, succeed=True, shallow=True, path=None):
        self.runs = getattr(self, "runs", 0) + 1
        run = self.root / f"run-{self.runs}"
        checkout = run / "checkout"
        checkout.mkdir(parents=True)
        self.git("init", "--quiet", cwd=checkout)
        self.git("remote", "add", "origin", f"file://{self.server}/owner/repo.git", cwd=checkout)
        depth = ["--depth=1"] if shallow else []
        self.git("fetch", "--quiet", "--no-tags", *depth, "origin", commit, cwd=checkout)
        self.git("checkout", "--quiet", "--detach", "FETCH_HEAD", cwd=checkout)
        write_artifact(run / "screenshots-artifact", commit, shade)
        env = {**os.environ, "GITHUB_SHA": commit, "GITHUB_SERVER_URL": f"file://{self.server}",
               "GITHUB_REPOSITORY": "owner/repo", "RUNNER_TEMP": str(run), "PUSH_TOKEN": "synthetic-token",
               "GIT_AUTHOR_NAME": "Synthetic", "GIT_AUTHOR_EMAIL": "synthetic@example.invalid",
               "GIT_COMMITTER_NAME": "Synthetic", "GIT_COMMITTER_EMAIL": "synthetic@example.invalid",
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        if path:
            env["PATH"] = f"{path}{os.pathsep}{env['PATH']}"
        result = subprocess.run(["bash", "-c", self.script], cwd=checkout, env=env,
                                capture_output=True, text=True)
        if succeed:
            self.assertEqual(0, result.returncode, result.stdout + result.stderr)
        else:
            self.assertNotEqual(0, result.returncode, result.stdout + result.stderr)
        self.assertNotIn("synthetic-token", result.stdout + result.stderr)
        return result.stdout + result.stderr

    def branch(self):
        try:
            tip = self.git("-C", str(self.remote), "rev-parse", "refs/heads/screenshots")
        except subprocess.CalledProcessError:
            return None
        files = self.git("-C", str(self.remote), "ls-tree", "--name-only", tip).split()
        parents = self.git("-C", str(self.remote), "log", "--format=%P", "-1", tip)
        manifest = json.loads(self.git("-C", str(self.remote), "show", f"{tip}:manifest.json"))
        return tip, files, parents, manifest["source_commit"]

    def test_publishes_changes_once_as_a_single_orphan_commit(self):
        first = self.commit_main("first")
        self.assertIn("Published", self.publish(first, 10))
        tip, files, parents, source = self.branch()
        self.assertEqual(sorted(shots.EXPECTED_FILES | {"README.md"}), sorted(files))
        self.assertEqual("", parents)
        self.assertEqual(first, source)

        self.assertIn("already published", self.publish(first, 10))
        second = self.commit_main("second")
        self.assertIn("published pixels", self.publish(second, 10))
        self.assertEqual(tip, self.branch()[0])

        third = self.commit_main("third")
        self.assertIn("Published", self.publish(third, 40))
        new_tip, _, parents, source = self.branch()
        self.assertNotEqual(tip, new_tip)
        self.assertEqual(("", third), (parents, source))

    def test_publishes_when_later_commits_change_no_screenshot_input(self):
        first = self.commit_main("first")
        self.commit_main("docs", path="docs/notes.md")
        self.commit_main("readme", path="README.md")
        out = self.publish(first, 10)
        self.assertIn("no screenshot input changed", out)
        self.assertIn("Published", out)
        self.assertEqual(first, self.branch()[3])

    def test_skips_when_a_later_commit_changes_a_screenshot_input(self):
        for path in ("Cargo.lock", "scripts/linux-desktop/seed.py", ".github/workflows/screenshots.yml"):
            with self.subTest(path=path):
                first = self.commit_main(f"first {path}")
                self.commit_main(f"docs {path}", path="docs/notes.md")
                self.commit_main(f"input {path}", path=path)
                self.assertIn("a newer run publishes", self.publish(first, 10))
                self.assertIsNone(self.branch())

    def test_skips_when_main_no_longer_contains_the_commit(self):
        first = self.commit_main("first")
        self.git("checkout", "--quiet", "--orphan", "rewritten", cwd=self.source)
        (self.source / "docs").mkdir(exist_ok=True)
        (self.source / "docs/notes.md").write_text("rewritten")
        self.git("add", "--all", cwd=self.source)
        self.git("commit", "--quiet", "-m", "rewritten", cwd=self.source)
        self.git("push", "--quiet", "--force", str(self.remote), "HEAD:refs/heads/main", cwd=self.source)
        self.assertIn("does not contain", self.publish(first, 10))
        self.assertIsNone(self.branch())

    def test_skips_stale_runs(self):
        first = self.commit_main("first")
        second = self.commit_main("second")
        self.assertIn("main is now at", self.publish(first, 10))
        self.assertIsNone(self.branch())
        self.assertIn("Published", self.publish(second, 20))
        # A rerun of an older commit after main moved back to it (a revert
        # by force push is not allowed on main, so only reruns reach this).
        self.git("push", "--quiet", "--force", str(self.remote), f"{first}:refs/heads/main", cwd=self.source)
        self.assertIn("newer", self.publish(first, 10))
        self.assertEqual(second, self.branch()[3])

    def publish_tip(self, commit, shade, manifest_commit):
        """Publish, then rewrite the branch's manifest to name another source."""
        self.publish(commit, shade)
        work = self.root / "rewrite"
        self.git("clone", "--quiet", "--branch", "screenshots", str(self.remote), str(work))
        manifest = json.loads((work / "manifest.json").read_text())
        manifest["source_commit"] = manifest_commit
        (work / "manifest.json").write_text(json.dumps(manifest))
        self.git("commit", "--quiet", "--all", "--amend", "-m", "rewritten", cwd=work)
        self.git("push", "--quiet", "--force", "origin", "HEAD:refs/heads/screenshots", cwd=work)
        shutil.rmtree(work)

    def test_first_creation_uses_an_empty_lease(self):
        self.assertIsNone(self.branch())
        first = self.commit_main("first")
        self.assertIn("Published", self.publish(first, 10))
        self.assertEqual(first, self.branch()[3])

    def test_lease_refuses_a_branch_that_changed_after_it_was_read(self):
        # A wrapper creates or moves the branch just before the push, as a
        # concurrent publication would; the lease must refuse both cases.
        wrapper = self.root / "bin"
        wrapper.mkdir()
        real_git = shutil.which("git")
        (wrapper / "git").write_text(
            "#!/usr/bin/env bash\n"
            'if [[ " $* " == *" push "* ]]; then\n'
            f'  GIT_DIR="{self.remote}" "{real_git}" update-ref refs/heads/screenshots "$RACE_COMMIT"\n'
            "fi\n"
            f'exec "{real_git}" "$@"\n'
        )
        (wrapper / "git").chmod(0o755)
        first = self.commit_main("first")
        os.environ["RACE_COMMIT"] = first
        self.addCleanup(os.environ.pop, "RACE_COMMIT", None)
        output = self.publish(first, 10, succeed=False, path=wrapper)
        self.assertRegex(output, "stale info|rejected")
        self.assertEqual(first, self.git("-C", str(self.remote), "rev-parse", "refs/heads/screenshots"))

        self.git("-C", str(self.remote), "update-ref", "-d", "refs/heads/screenshots")
        self.publish(first, 10)
        tip = self.branch()[0]
        second = self.commit_main("second")
        os.environ["RACE_COMMIT"] = second
        output = self.publish(second, 20, succeed=False, path=wrapper)
        self.assertRegex(output, "stale info|rejected")
        self.assertNotEqual(tip, self.git("-C", str(self.remote), "rev-parse", "refs/heads/screenshots"))

    def test_older_published_source_is_compared_through_history(self):
        # The published commit is an ancestor of the new one: the shallow
        # checkout is deepened, and changed pixels are published.
        first = self.commit_main("first")
        self.publish(first, 10)
        second = self.commit_main("second")
        self.assertIn("Published", self.publish(second, 30))
        self.assertEqual(second, self.branch()[3])
        # The same from a complete (not shallow) checkout: no --unshallow error.
        third = self.commit_main("third")
        self.assertIn("Published", self.publish(third, 50, shallow=False))
        self.assertEqual(third, self.branch()[3])

    def test_unrelated_published_source_is_replaced(self):
        # Not an ancestor and not a descendant (status 1): publish.
        first = self.commit_main("first")
        side = self.root / "side"
        self.git("init", "--quiet", "--initial-branch=side", str(side))
        (side / "other.txt").write_text("other")
        self.git("add", "--all", cwd=side)
        self.git("commit", "--quiet", "-m", "other", cwd=side)
        self.git("push", "--quiet", str(self.remote), "HEAD:refs/heads/side", cwd=side)
        other = self.git("rev-parse", "HEAD", cwd=side)
        self.publish_tip(first, 10, other)
        self.assertIn("Published", self.publish(first, 20))
        self.assertEqual(first, self.branch()[3])

    def test_an_unfetchable_published_source_fails_the_job(self):
        first = self.commit_main("first")
        self.publish_tip(first, 10, "b" * 40)
        tip = self.branch()[0]
        self.publish(first, 20, succeed=False)
        self.assertEqual(tip, self.branch()[0])


class PrComment(unittest.TestCase):
    def manifest(self, shade, commit=COMMIT):
        with tempfile.TemporaryDirectory() as folder:
            write_artifact(Path(folder), commit=commit, shade=shade)
            return json.loads((Path(folder) / "manifest.json").read_text())

    def test_reports_unchanged_changed_and_missing_baseline(self):
        base = self.manifest(10, commit="b" * 40)
        same = self.manifest(10, commit=COMMIT)
        unchanged = shots.pr_comment(
            same,
            base,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
            artifact_url="https://github.com/BroToolbox/BroScribe/actions/runs/42/artifacts/99",
        )
        self.assertTrue(unchanged.startswith(shots.PR_COMMENT_MARKER + "\n"))
        self.assertIn("no visual changes", unchanged)
        self.assertIn("`aaaaaaa`", unchanged)
        self.assertIn("`bbbbbbb`", unchanged)
        self.assertIn("[Download screenshots artifact](https://github.com/BroToolbox/BroScribe/actions/runs/42/artifacts/99)", unchanged)
        self.assertEqual(len(shots.IMAGES), unchanged.count("| Unchanged |"))

        partial = json.loads(json.dumps(same))
        partial["images"]["meeting-dark.png"]["pixels_sha256"] = "1" * 64
        changed = shots.pr_comment(
            partial,
            base,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
        )
        self.assertIn(f"1 of {len(shots.IMAGES)} screens changed", changed)
        self.assertIn("| Meeting (dark) | `meeting-dark.png` | Changed |", changed)
        self.assertEqual(len(shots.IMAGES) - 1, changed.count("| Unchanged |"))
        self.assertIn("[View workflow run and screenshots artifact](https://github.com/BroToolbox/BroScribe/actions/runs/42)", changed)

        # Older published baseline with a subset of screens compares shared
        # screens against the baseline and marks only newly added screens New.
        legacy_base = json.loads(json.dumps(base))
        legacy_base["images"] = {
            name: legacy_base["images"][name]
            for name in ("library.png", "meeting.png", "meeting-dark.png", "recording.png")
        }
        expanded = shots.pr_comment(
            partial,
            legacy_base,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
        )
        self.assertIn(f"1 changed, {len(shots.IMAGES) - 4} new (of {len(shots.IMAGES)} screens)", expanded)
        self.assertEqual(3, expanded.count("| Unchanged |"))
        self.assertEqual(1, expanded.count("| Changed |"))
        self.assertEqual(len(shots.IMAGES) - 4, expanded.count("| New |"))
        self.assertIn("| Settings (Privacy) | `settings.png` | New |", expanded)

        first = shots.pr_comment(
            same,
            None,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
        )
        self.assertIn("no published baseline", first)
        self.assertEqual(len(shots.IMAGES), first.count("| New |"))

    def test_rejects_bad_commit_and_unsafe_urls(self):
        same = self.manifest(10)
        with self.assertRaisesRegex(shots.Invalid, "40 lowercase hex"):
            shots.pr_comment(same, None, commit="HEAD", run_url="https://example.invalid/run")
        for bad_url in ("javascript:alert(1)", "https://example.invalid/a)b", "https://example.invalid/a b"):
            with self.subTest(bad_url), self.assertRaises(shots.Invalid):
                shots.pr_comment(same, None, commit=COMMIT, run_url=bad_url)
            with self.subTest(("artifact", bad_url)), self.assertRaises(shots.Invalid):
                shots.pr_comment(same, None, commit=COMMIT, run_url="https://example.invalid/run", artifact_url=bad_url)
        for bad_base in (
            "http://pub-example.r2.dev/pr-1",
            "https://pub-example.r2.dev/pr-1?token=1",
            "https://pub-example.r2.dev/pr-1#frag",
            "https://pub-example.r2.dev/a)b",
        ):
            with self.subTest(("preview", bad_base)), self.assertRaises(shots.Invalid):
                shots.pr_comment(
                    same, None, commit=COMMIT, run_url="https://example.invalid/run", preview_url=bad_base
                )
            with self.subTest(("baseline", bad_base)), self.assertRaises(shots.Invalid):
                shots.pr_comment(
                    same, None, commit=COMMIT, run_url="https://example.invalid/run", baseline_url=bad_base
                )

    def test_renders_inline_before_after_and_new_previews_when_preview_url_is_given(self):
        base = self.manifest(10, commit="b" * 40)
        same = self.manifest(10, commit=COMMIT)
        # Unchanged PR stays compact with zero inline images even if URLs are passed.
        unchanged = shots.pr_comment(
            same,
            base,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
            preview_url="https://pub-example.r2.dev/pr-26/42-1/",
            baseline_url="https://raw.githubusercontent.com/BroToolbox/BroScribe/" + "d" * 40,
        )
        self.assertNotIn("![", unchanged)

        # Changed + New renders Before/After table for Changed and inline image for New, omitting Unchanged.
        partial = json.loads(json.dumps(same))
        partial["images"]["meeting-dark.png"]["pixels_sha256"] = "1" * 64
        legacy_base = json.loads(json.dumps(base))
        legacy_base["images"].pop("settings.png")
        rendered = shots.pr_comment(
            partial,
            legacy_base,
            commit=COMMIT,
            run_url="https://github.com/BroToolbox/BroScribe/actions/runs/42",
            preview_url="https://pub-example.r2.dev/pr-26/42-1/",
            baseline_url="https://raw.githubusercontent.com/BroToolbox/BroScribe/" + "d" * 40,
        )
        self.assertIn("#### Meeting (dark) (`meeting-dark.png`) — Changed", rendered)
        self.assertIn("| Before (`bbbbbbb`) | After (`aaaaaaa`) |", rendered)
        self.assertIn(
            f"| ![Before: Meeting (dark)](https://raw.githubusercontent.com/BroToolbox/BroScribe/{'d' * 40}/meeting-dark.png) "
            "| ![After: Meeting (dark)](https://pub-example.r2.dev/pr-26/42-1/meeting-dark.png) |",
            rendered,
        )
        self.assertIn("#### Settings (Privacy) (`settings.png`) — New", rendered)
        self.assertIn("![Settings (Privacy)](https://pub-example.r2.dev/pr-26/42-1/settings.png)", rendered)
        self.assertNotIn("#### Today (`library.png`)", rendered)


class R2Upload(unittest.TestCase):
    ACCOUNT = "0123456789abcdef0123456789abcdef"
    BUCKET = "broscribe-screenshots-preview"
    PUBLIC_URL = "https://pub-synthetic.r2.dev"

    def test_sigv4_matches_aws_specification_vector(self):
        # Official AWS S3 SigV4 GET Object test vector.
        empty_sha256 = hashlib.sha256(b"").hexdigest()
        signed_headers, authorization = shots._sign_sigv4(
            method="GET",
            host="examplebucket.s3.amazonaws.com",
            canonical_uri="/test.txt",
            headers={
                "host": "examplebucket.s3.amazonaws.com",
                "range": "bytes=0-9",
                "x-amz-content-sha256": empty_sha256,
                "x-amz-date": "20130524T000000Z",
            },
            payload_sha256=empty_sha256,
            access_key_id="AKIAIOSFODNN7EXAMPLE",
            secret_access_key="wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            amz_date="20130524T000000Z",
            region="us-east-1",
            service="s3",
        )
        self.assertEqual("host;range;x-amz-content-sha256;x-amz-date", signed_headers)
        self.assertEqual(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, "
            "SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, "
            "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            authorization,
        )

    def start_server(self, statuses, *, delay=0.0):
        received = []
        queue = list(statuses)

        class Handler(BaseHTTPRequestHandler):
            def do_PUT(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                received.append(
                    {
                        "path": self.path,
                        "headers": {k.lower(): v for k, v in self.headers.items()},
                        "body": body,
                    }
                )
                if delay > 0:
                    time.sleep(delay)
                code = queue.pop(0) if queue else 200
                try:
                    self.send_response(code)
                    if code in (301, 302, 307, 308):
                        self.send_header("Location", "http://127.0.0.1:1/redirected")
                    self.end_headers()
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, format, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}", received

    def test_uploads_only_changed_and_new_pngs_with_sigv4_headers_and_retries(self):
        endpoint, received = self.start_server([503, 200, 200])
        with tempfile.TemporaryDirectory() as root:
            folder = Path(root) / "artifact"
            write_artifact(folder, commit=COMMIT, shade=10)
            baseline = json.loads((folder / "manifest.json").read_text(encoding="utf-8"))

            # When nothing changed, zero HTTP requests are made.
            url, uploaded = shots.upload_r2(
                folder,
                commit=COMMIT,
                published=baseline,
                prefix="pr-26/42-1",
                account_id=self.ACCOUNT,
                bucket=self.BUCKET,
                public_url=self.PUBLIC_URL,
                access_key_id="synthetic-ak",
                secret_access_key="synthetic-sk",
                retry_delay=0.01,
                _endpoint_override=endpoint,
            )
            self.assertIsNone(url)
            self.assertEqual([], uploaded)
            self.assertEqual([], received)

            # Mutate one screen and remove one from baseline -> uploads exactly those 2 (retrying initial 503).
            (folder / "people.png").write_bytes(solid(99))
            shots.write_manifest(folder, COMMIT)
            baseline["images"].pop("settings.png")
            url, uploaded = shots.upload_r2(
                folder,
                commit=COMMIT,
                published=baseline,
                prefix="pr-26/42-1",
                account_id=self.ACCOUNT.upper(),
                bucket=self.BUCKET,
                public_url=self.PUBLIC_URL + "/",
                access_key_id="synthetic-ak",
                secret_access_key="synthetic-sk",
                retry_delay=0.01,
                _endpoint_override=endpoint,
            )
            self.assertEqual(f"{self.PUBLIC_URL}/pr-26/42-1", url)
            self.assertEqual(["people.png", "settings.png"], uploaded)
            # 1 failed attempt (503) + 2 successful PUTs = 3 total requests.
            self.assertEqual(3, len(received))
            self.assertEqual(f"/{self.BUCKET}/pr-26/42-1/people.png", received[0]["path"])
            self.assertEqual(f"/{self.BUCKET}/pr-26/42-1/people.png", received[1]["path"])
            self.assertEqual(f"/{self.BUCKET}/pr-26/42-1/settings.png", received[2]["path"])
            for req, name in ((received[1], "people.png"), (received[2], "settings.png")):
                raw = (folder / name).read_bytes()
                self.assertEqual(raw, req["body"])
                self.assertEqual("image/png", req["headers"]["content-type"])
                self.assertEqual(shots.R2_CACHE_CONTROL, req["headers"]["cache-control"])
                self.assertEqual(hashlib.sha256(raw).hexdigest(), req["headers"]["x-amz-content-sha256"])
                self.assertIn("/auto/s3/aws4_request", req["headers"]["authorization"])
                self.assertIn("SignedHeaders=cache-control;content-type;host;x-amz-content-sha256;x-amz-date", req["headers"]["authorization"])

    def test_refuses_redirects_permanent_4xx_and_invalid_inputs_without_leaking_secrets(self):
        for code in (403, 302):
            with self.subTest(code=code):
                endpoint, received = self.start_server([code])
                with tempfile.TemporaryDirectory() as root:
                    folder = Path(root) / "artifact"
                    write_artifact(folder, commit=COMMIT, shade=10)
                    with self.assertRaises(shots.Invalid) as ctx:
                        shots.upload_r2(
                            folder,
                            commit=COMMIT,
                            published=None,
                            prefix="pr-26/42-1",
                            account_id=self.ACCOUNT,
                            bucket=self.BUCKET,
                            public_url=self.PUBLIC_URL,
                            access_key_id="TOP_SECRET_AK",
                            secret_access_key="TOP_SECRET_SK",
                            retry_delay=0.01,
                            _endpoint_override=endpoint,
                        )
                    self.assertEqual(1, len(received))
                    self.assertNotIn("TOP_SECRET_AK", str(ctx.exception))
                    self.assertNotIn("TOP_SECRET_SK", str(ctx.exception))

        with tempfile.TemporaryDirectory() as root:
            folder = Path(root) / "artifact"
            write_artifact(folder, commit=COMMIT, shade=10)
            bad_cases = [
                {"account_id": "not-hex"},
                {"bucket": "Bad_Bucket"},
                {"prefix": "../escape"},
                {"prefix": "/leading-slash"},
                {"public_url": "http://insecure.example.invalid"},
                {"access_key_id": ""},
            ]
            for overrides in bad_cases:
                kwargs = dict(
                    commit=COMMIT,
                    published=None,
                    prefix="pr-26/42-1",
                    account_id=self.ACCOUNT,
                    bucket=self.BUCKET,
                    public_url=self.PUBLIC_URL,
                    access_key_id="synthetic-ak",
                    secret_access_key="synthetic-sk",
                )
                kwargs.update(overrides)
                with self.subTest(overrides=overrides), self.assertRaises(shots.Invalid):
                    shots.upload_r2(folder, **kwargs)

    def test_enforces_overall_upload_deadline(self):
        endpoint, received = self.start_server([503])
        with tempfile.TemporaryDirectory() as root:
            folder = Path(root) / "artifact"
            write_artifact(folder, commit=COMMIT, shade=10)
            # Keep the real loopback PUT but advance only the uploader's clock.
            # The first response leaves 100 ms, too little for the 500 ms retry.
            with mock.patch.object(shots, "time") as clock, self.assertRaisesRegex(
                shots.Invalid, "exceeded overall"
            ):
                clock.monotonic.side_effect = lambda: 4.9 if received else 0.0
                shots.upload_r2(
                    folder,
                    commit=COMMIT,
                    published=None,
                    prefix="pr-26/42-1",
                    account_id=self.ACCOUNT,
                    bucket=self.BUCKET,
                    public_url=self.PUBLIC_URL,
                    access_key_id="synthetic-ak",
                    secret_access_key="synthetic-sk",
                    retries=3,
                    retry_delay=0.5,
                    timeout=5.0,
                    total_timeout=5.0,
                    _endpoint_override=endpoint,
                )
            clock.sleep.assert_not_called()
            self.assertEqual(1, len(received))


@unittest.skipUnless(
    os.name == "posix" and shutil.which("bash") and shutil.which("git"),
    "POSIX bash and git are required",
)
class CommentStep(unittest.TestCase):
    """Run the PR comment steps' scripts against a local bare repository and stub gh CLI."""

    def setUp(self):
        workflow = (REPO / ".github/workflows/screenshots.yml").read_text(encoding="utf-8")
        comment_job = workflow.split("\n  comment:\n", 1)[1].split("\n  publish:\n", 1)[0]
        prep = comment_job.split("      - name: Check PR head and fetch baseline\n", 1)[1].split(
            "      - name: Upload changed screenshots to R2\n", 1
        )[0]
        r2 = comment_job.split("      - name: Upload changed screenshots to R2\n", 1)[1].split(
            "      - name: Post or update the PR screenshot summary\n", 1
        )[0]
        post = comment_job.split("      - name: Post or update the PR screenshot summary\n", 1)[1]
        self.prep_script = textwrap.dedent(prep.split("        run: |\n", 1)[1])
        self.r2_script = textwrap.dedent(r2.split("        run: |\n", 1)[1])
        self.post_script = textwrap.dedent(post.split("        run: |\n", 1)[1])
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.server = self.root / "server"
        self.remote = self.server / "owner/repo.git"
        self.git("init", "--quiet", "--bare", "--initial-branch=main", str(self.remote))
        self.git("-C", str(self.remote), "config", "uploadpack.allowAnySHA1InWant", "true")
        self.source = self.root / "source"
        self.git("init", "--quiet", "--initial-branch=main", str(self.source))
        (self.source / "scripts/linux-desktop").mkdir(parents=True)
        shutil.copy(HARNESS / "shots.py", self.source / "scripts/linux-desktop/shots.py")
        self.git("add", "--all", cwd=self.source)
        self.git("commit", "--quiet", "-m", "init", cwd=self.source)
        self.git("push", "--quiet", str(self.remote), "HEAD:refs/heads/main", cwd=self.source)
        self.base_commit = self.git("rev-parse", "HEAD", cwd=self.source)

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args, cwd=None):
        env = {**os.environ, "GIT_AUTHOR_NAME": "Synthetic", "GIT_AUTHOR_EMAIL": "synthetic@example.invalid",
               "GIT_COMMITTER_NAME": "Synthetic", "GIT_COMMITTER_EMAIL": "synthetic@example.invalid",
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        return subprocess.run(["git", *args], cwd=cwd, env=env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def publish_baseline(self, shade=10):
        branch = self.root / "screenshots-branch"
        if branch.exists():
            shutil.rmtree(branch)
        self.git("init", "--quiet", str(branch))
        write_artifact(branch, commit=self.base_commit, shade=shade)
        self.git("add", "--all", cwd=branch)
        self.git("commit", "--quiet", "-m", "baseline", cwd=branch)
        self.git("push", "--quiet", "--force", str(self.remote), "HEAD:refs/heads/screenshots", cwd=branch)

    def run_comment(
        self,
        *,
        pr_head,
        api_head,
        shade,
        existing_comments=None,
        artifact_id="777",
        extra_env=None,
        succeed=True,
    ):
        self.runs = getattr(self, "runs", 0) + 1
        run = self.root / f"run-{self.runs}"
        checkout = run / "checkout"
        checkout.mkdir(parents=True)
        self.git("init", "--quiet", cwd=checkout)
        self.git("remote", "add", "origin", f"file://{self.server}/owner/repo.git", cwd=checkout)
        self.git("fetch", "--quiet", "--no-tags", "--depth=1", "origin", self.base_commit, cwd=checkout)
        self.git("checkout", "--quiet", "--detach", "FETCH_HEAD", cwd=checkout)
        write_artifact(run / "screenshots-artifact", commit=self.base_commit, shade=shade)

        state_file = run / "gh-state.json"
        state_file.write_text(
            json.dumps({"head_sha": api_head, "comments": existing_comments or [], "calls": []}),
            encoding="utf-8",
        )
        stub_dir = run / "bin"
        stub_dir.mkdir()
        gh_stub = stub_dir / "gh"
        gh_stub.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "state_path = Path(os.environ['GH_STUB_STATE'])\n"
            "state = json.loads(state_path.read_text(encoding='utf-8'))\n"
            "args = sys.argv[1:]\n"
            "assert args[0] == 'api', args\n"
            "method = 'GET'\n"
            "body_text = None\n"
            "jq = None\n"
            "endpoint = None\n"
            "i = 1\n"
            "while i < len(args):\n"
            "    if args[i] == '-X':\n"
            "        method = args[i + 1]; i += 2\n"
            "    elif args[i] == '-F':\n"
            "        k, v = args[i + 1].split('=', 1)\n"
            "        if k == 'body' and v.startswith('@'):\n"
            "            body_text = Path(v[1:]).read_text(encoding='utf-8')\n"
            "        i += 2\n"
            "    elif args[i] == '--jq':\n"
            "        jq = args[i + 1]; i += 2\n"
            "    elif args[i] in ('--paginate', '--slurp'):\n"
            "        i += 1\n"
            "    else:\n"
            "        endpoint = args[i]; i += 1\n"
            "state['calls'].append({'method': method, 'endpoint': endpoint, 'body': body_text})\n"
            "if method == 'GET' and '/pulls/' in endpoint:\n"
            "    print(state['head_sha'] if jq == '.head.sha' else json.dumps({'head': {'sha': state['head_sha']}}))\n"
            "elif method == 'GET' and '/comments' in endpoint:\n"
            "    print(json.dumps([state['comments']]))\n"
            "elif method in ('POST', 'PATCH'):\n"
            "    print(json.dumps({'id': 999}))\n"
            "state_path.write_text(json.dumps(state), encoding='utf-8')\n",
            encoding="utf-8",
        )
        gh_stub.chmod(0o755)
        summary = run / "summary.md"
        base_env = {
            **os.environ,
            "PATH": f"{stub_dir}{os.pathsep}{os.environ['PATH']}",
            "GH_STUB_STATE": str(state_file),
            "GITHUB_SERVER_URL": "https://github.com",
            "GITHUB_REPOSITORY": "owner/repo",
            "GITHUB_SHA": self.base_commit,
            "GITHUB_RUN_ID": "12345",
            "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_STEP_SUMMARY": str(summary),
            "RUNNER_TEMP": str(run),
            "PR_NUMBER": "20",
            "PR_HEAD_SHA": pr_head,
            "ARTIFACT_ID": artifact_id,
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }

        def parse_outputs(path: Path) -> dict[str, str]:
            outputs: dict[str, str] = {}
            if path.is_file():
                for line in path.read_text(encoding="utf-8").splitlines():
                    if "=" in line:
                        k, v = line.split("=", 1)
                        outputs[k] = v
            return outputs

        # Step 1: Check PR head and fetch baseline (GitHub token only; no R2 env).
        prep_out = run / "prep-output.txt"
        prep_env = {
            **base_env,
            "GITHUB_OUTPUT": str(prep_out),
            "GH_TOKEN": "synthetic-gh-token",
            "READ_TOKEN": "synthetic-read-token",
        }
        prep_res = subprocess.run(["bash", "-c", self.prep_script], cwd=checkout, env=prep_env, capture_output=True, text=True)
        combined = prep_res.stdout + prep_res.stderr
        if succeed:
            self.assertEqual(0, prep_res.returncode, combined)
        elif prep_res.returncode != 0:
            return combined, json.loads(state_file.read_text(encoding="utf-8")), summary
        prep_outputs = parse_outputs(prep_out)

        if prep_outputs.get("skip") != "true":
            # Step 2: Upload changed screenshots to R2 (R2 env only; no GitHub tokens; continue-on-error).
            r2_out = run / "r2-output.txt"
            r2_env = {
                **base_env,
                "GITHUB_OUTPUT": str(r2_out),
                "R2_ACCOUNT_ID": "",
                "R2_BUCKET": "",
                "R2_PUBLIC_URL": "",
                "R2_ACCESS_KEY_ID": "",
                "R2_SECRET_ACCESS_KEY": "",
            }
            if extra_env:
                r2_env.update(extra_env)
            r2_res = subprocess.run(["bash", "-c", self.r2_script], cwd=checkout, env=r2_env, capture_output=True, text=True)
            combined += r2_res.stdout + r2_res.stderr
            r2_outputs = parse_outputs(r2_out)
            r2_outcome = "success" if r2_res.returncode == 0 else "failure"

            # Step 3: Post or update the PR screenshot summary (GitHub token only; no R2 env).
            post_env = {
                **base_env,
                "GH_TOKEN": "synthetic-gh-token",
                "BASELINE_URL": prep_outputs.get("baseline_url", ""),
                "PREVIEW_URL": r2_outputs.get("preview_url", "") if r2_outcome == "success" else "",
                "R2_OUTCOME": r2_outcome,
            }
            post_res = subprocess.run(["bash", "-c", self.post_script], cwd=checkout, env=post_env, capture_output=True, text=True)
            combined += post_res.stdout + post_res.stderr
            if succeed:
                self.assertEqual(0, post_res.returncode, combined)
            else:
                self.assertNotEqual(0, post_res.returncode, combined)

        self.assertNotIn("synthetic-gh-token", combined)
        self.assertNotIn("synthetic-read-token", combined)
        return combined, json.loads(state_file.read_text(encoding="utf-8")), summary

    def test_posts_new_comment_and_updates_sticky_bot_comment_in_place(self):
        self.publish_baseline(shade=10)
        head = "c" * 40
        out, state, summary = self.run_comment(
            pr_head=head,
            api_head=head,
            shade=25,
            existing_comments=[
                {"id": 11, "user": {"login": "contributor"}, "body": shots.PR_COMMENT_MARKER + "\nfake"},
            ],
        )
        self.assertIn("Posted screenshot summary comment on PR #20", out)
        writes = [c for c in state["calls"] if c["method"] in ("POST", "PATCH")]
        self.assertEqual(1, len(writes))
        self.assertEqual("POST", writes[0]["method"])
        self.assertEqual("repos/owner/repo/issues/20/comments", writes[0]["endpoint"])
        self.assertIn(f"{len(shots.IMAGES)} of {len(shots.IMAGES)} screens changed", writes[0]["body"])
        self.assertIn("https://github.com/owner/repo/actions/runs/12345/artifacts/777", writes[0]["body"])
        self.assertEqual(writes[0]["body"], summary.read_text(encoding="utf-8"))

        # Subsequent push updates the existing github-actions[bot] sticky comment instead of creating another.
        out2, state2, _ = self.run_comment(
            pr_head=head,
            api_head=head,
            shade=10,
            existing_comments=[
                {"id": 42, "user": {"login": "github-actions[bot]"}, "body": shots.PR_COMMENT_MARKER + "\nold"},
            ],
        )
        self.assertIn("Updated screenshot summary comment 42 on PR #20", out2)
        writes2 = [c for c in state2["calls"] if c["method"] in ("POST", "PATCH")]
        self.assertEqual(1, len(writes2))
        self.assertEqual("PATCH", writes2[0]["method"])
        self.assertEqual("repos/owner/repo/issues/comments/42", writes2[0]["endpoint"])
        self.assertIn("no visual changes", writes2[0]["body"])

    def test_skips_stale_pr_head_without_posting(self):
        out, state, summary = self.run_comment(pr_head="c" * 40, api_head="d" * 40, shade=10)
        self.assertIn("skipping summary", out)
        self.assertEqual([], [c for c in state["calls"] if c["method"] in ("POST", "PATCH")])
        self.assertFalse(summary.exists())

    def test_handles_missing_screenshots_branch_and_empty_artifact_id(self):
        head = "e" * 40
        _, state, _ = self.run_comment(pr_head=head, api_head=head, shade=10, artifact_id="")
        writes = [c for c in state["calls"] if c["method"] == "POST"]
        self.assertEqual(1, len(writes))
        self.assertIn("no published baseline", writes[0]["body"])
        self.assertIn("https://github.com/owner/repo/actions/runs/12345)", writes[0]["body"])

    def test_warns_and_falls_back_when_r2_config_is_partial_or_upload_fails(self):
        self.publish_baseline(shade=10)
        head = "f" * 40
        out, state, _ = self.run_comment(
            pr_head=head,
            api_head=head,
            shade=25,
            extra_env={"R2_BUCKET": "broscribe-screenshots-preview", "R2_PUBLIC_URL": "https://pub-x.r2.dev"},
        )
        self.assertIn("::warning::Incomplete R2 configuration", out)
        writes = [c for c in state["calls"] if c["method"] == "POST"]
        self.assertEqual(1, len(writes))
        self.assertNotIn("![", writes[0]["body"])

        # All 5 set with invalid account id -> upload-r2 fails cleanly, warns, never leaks secrets, still posts.
        out2, state2, _ = self.run_comment(
            pr_head=head,
            api_head=head,
            shade=25,
            extra_env={
                "R2_ACCOUNT_ID": "invalid-account",
                "R2_BUCKET": "broscribe-screenshots-preview",
                "R2_PUBLIC_URL": "https://pub-x.r2.dev",
                "R2_ACCESS_KEY_ID": "synthetic-r2-ak",
                "R2_SECRET_ACCESS_KEY": "synthetic-r2-sk",
            },
        )
        self.assertIn("::warning::R2 screenshot preview upload failed", out2)
        self.assertNotIn("synthetic-r2-ak", out2)
        self.assertNotIn("synthetic-r2-sk", out2)
        writes2 = [c for c in state2["calls"] if c["method"] == "POST"]
        self.assertEqual(1, len(writes2))
        self.assertNotIn("![", writes2[0]["body"])


if __name__ == "__main__":
    unittest.main()
