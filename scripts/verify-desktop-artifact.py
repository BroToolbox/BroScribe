#!/usr/bin/env python3
"""Verify a BroScribe Linux tar.gz or Windows ZIP without extracting or running it."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import zipfile

from desktop_artifacts import (
    APP_ID, BINARIES, DESKTOP, ICONS, TARGETS, artifact_record, release_files,
    build_roots, builder_paths, forbidden_paths, json_object, sha256_file, upstream_paths,
)

ROOT = "BroScribe/"
NATIVE_IMPORT = re.compile(rb"(?:sherpa[-_]onnx|onnxruntime)", re.IGNORECASE)
WINDOWS_UNSHIPPED_DLL = re.compile(
    rb"^(?:sherpa[-_]onnx|onnxruntime|vcruntime|msvcp|msvcr|ucrtbase|api-ms-win-crt)[^\x00]*\.dll$",
    re.IGNORECASE,
)
GLIBC_SYMBOL = re.compile(rb"GLIBC_(\d+)\.(\d+)(?:\.(\d+))?")


def parse_glibc(text: str) -> tuple[int, int, int]:
    parts = [int(p) for p in text.split(".")]
    if len(parts) < 2 or len(parts) > 3:
        raise ValueError(f"invalid glibc version {text!r}")
    return (parts[0], parts[1], parts[2] if len(parts) == 3 else 0)


def elf_runpath(data: bytes, machine: int, max_glibc: tuple[int, ...] | None = None) -> None:
    # Inspect the ELF64 program headers so stripped executables work, without
    # running the target program or requiring Linux tools on the verifying host.
    if (data[:6] != b"\x7fELF\x02\x01"
            or struct.unpack_from("<HH", data, 16)[0] not in (2, 3)
            or struct.unpack_from("<H", data, 18)[0] != machine):
        raise ValueError("wrong ELF format or machine")
    offset = struct.unpack_from("<Q", data, 32)[0]
    stride, count = struct.unpack_from("<HH", data, 54)
    if stride != 56 or offset + stride * count > len(data):
        raise ValueError("invalid ELF program headers")
    loads = []
    dynamic = None
    for index in range(count):
        kind, _, start, address, _, length = struct.unpack_from("<IIQQQQ", data, offset + stride * index)
        if kind == 1:
            loads.append((start, address, length))
        elif kind == 2:
            dynamic = (start, length)
    if dynamic is None:
        raise ValueError("missing ELF dynamic segment")
    start, length = dynamic
    if length % 16 or start + length > len(data):
        raise ValueError("invalid ELF dynamic segment")
    values: dict[int, list[int]] = {}
    for tag, value in struct.iter_unpack("<qQ", memoryview(data)[start:start + length]):
        if tag == 0:
            break
        values.setdefault(tag, []).append(value)
    (address,) = values.get(5, [])
    (size,) = values.get(10, [])
    for start, base, length in loads:
        if base <= address and address + size <= base + length:
            start += address - base
            if start + size <= len(data):
                strings = data[start:start + size]
                break
    else:
        raise ValueError("invalid ELF dynamic string table")

    def string_at(index: int) -> bytes:
        end = strings.find(b"\0", index)
        if end < 0:
            raise ValueError("invalid ELF dynamic string")
        return strings[index:end]

    if [string_at(index) for index in values.get(15, []) + values.get(29, [])] != [b"$ORIGIN"]:
        raise ValueError('ELF RPATH/RUNPATH must be exactly $ORIGIN')
    for index in values.get(1, []):
        name = string_at(index)
        if b"/" in name or NATIVE_IMPORT.search(name):
            raise ValueError("ELF links a path or an unshipped sherpa/ONNX shared library")
    if max_glibc is not None:
        versions = [
            (int(match.group(1)), int(match.group(2)), int(match.group(3) or 0))
            for match in GLIBC_SYMBOL.finditer(strings)
        ]
        if versions and max(versions) > max_glibc:
            top = max(versions)
            highest = f"{top[0]}.{top[1]}" + (f".{top[2]}" if top[2] else "")
            limit = f"{max_glibc[0]}.{max_glibc[1]}" + (f".{max_glibc[2]}" if max_glibc[2] else "")
            raise ValueError(f"ELF requires GLIBC_{highest}, exceeding --max-glibc {limit}")


def _pe_rva_to_offset(rva: int, sections: list[tuple[int, int, int, int]], data_len: int) -> int | None:
    for vaddr, vsize, raw_ptr, raw_size in sections:
        span = max(vsize, raw_size)
        if vaddr <= rva < vaddr + span:
            offset = raw_ptr + (rva - vaddr)
            if offset < raw_ptr + raw_size and offset < data_len:
                return offset
    return None


def _pe_check_dll_name(data: bytes, name_rva: int, sections: list[tuple[int, int, int, int]]) -> None:
    name_off = _pe_rva_to_offset(name_rva, sections, len(data))
    if name_off is None:
        raise ValueError("PE import DLL name RVA does not map into any section")
    end = data.find(b"\0", name_off)
    if end < 0:
        raise ValueError("unterminated PE import DLL name")
    dll = data[name_off:end]
    if WINDOWS_UNSHIPPED_DLL.match(dll):
        raise ValueError(f"PE links an unshipped runtime DLL: {dll.decode('ascii', errors='replace')}")


def check_pe(data: bytes) -> bool:
    """Validate a Windows x64 PE32+ executable and return whether it carries a PE security directory."""
    if data[:2] != b"MZ":
        raise ValueError("missing PE header")
    header = struct.unpack_from("<I", data, 60)[0]
    signature, machine, num_sections, _, _, _, opt_size, flags = struct.unpack_from("<4sHHIIIHH", data, header)
    if (signature != b"PE\0\0" or machine != 0x8664 or opt_size < 2 or not flags & 2 or flags & 0x2000
            or struct.unpack_from("<H", data, header + 24)[0] != 0x20B):
        raise ValueError("expected a Windows x64 PE32+ executable")
    opt_start = header + 24
    if opt_size < 128 or opt_start + opt_size > len(data):
        raise ValueError("truncated PE optional header")
    num_rva = struct.unpack_from("<I", data, opt_start + 108)[0]
    if opt_start + 112 + min(num_rva, 16) * 8 > opt_start + opt_size:
        raise ValueError("PE data directories exceed optional header size")
    sect_start = opt_start + opt_size
    if sect_start + num_sections * 40 > len(data):
        raise ValueError("truncated PE section headers")
    sections = []
    for i in range(num_sections):
        vsize, vaddr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, sect_start + i * 40 + 8)
        sections.append((vaddr, vsize, raw_ptr, raw_size))
    # Standard Import Directory (DataDirectory[1]).
    if num_rva >= 2:
        import_rva, import_size = struct.unpack_from("<II", data, opt_start + 112 + 8)
        if import_rva != 0 or import_size != 0:
            if import_rva == 0 or import_size < 20:
                raise ValueError("invalid PE import directory")
            offset = _pe_rva_to_offset(import_rva, sections, len(data))
            if offset is None:
                raise ValueError("PE import directory RVA does not map into any section")
            limit = min(len(data), offset + import_size)
            terminated = False
            while offset + 20 <= limit:
                orig_first, _, _, name_rva, first_thunk = struct.unpack_from("<IIIII", data, offset)
                if orig_first == 0 and name_rva == 0 and first_thunk == 0:
                    terminated = True
                    break
                _pe_check_dll_name(data, name_rva, sections)
                offset += 20
            if not terminated:
                raise ValueError("unterminated PE import directory")
    # Delay-Load Import Directory (DataDirectory[13]).
    if num_rva >= 14:
        delay_rva, delay_size = struct.unpack_from("<II", data, opt_start + 112 + 13 * 8)
        if delay_rva != 0 or delay_size != 0:
            if delay_rva == 0 or delay_size < 32:
                raise ValueError("invalid PE delay-load import directory")
            offset = _pe_rva_to_offset(delay_rva, sections, len(data))
            if offset is None:
                raise ValueError("PE delay-load import directory RVA does not map into any section")
            limit = min(len(data), offset + delay_size)
            terminated = False
            while offset + 32 <= limit:
                attrs, name_rva, mod_handle, iat, int_rva, bound, unload, stamp = struct.unpack_from(
                    "<IIIIIIII", data, offset
                )
                if attrs == 0 and name_rva == 0 and mod_handle == 0 and iat == 0 and int_rva == 0:
                    terminated = True
                    break
                if not (attrs & 1):
                    raise ValueError("unsupported non-RVA PE delay-load import descriptor")
                _pe_check_dll_name(data, name_rva, sections)
                offset += 32
            if not terminated:
                raise ValueError("unterminated PE delay-load import directory")
    # Security / Authenticode Certificate Table (DataDirectory[4], uses file offset).
    if num_rva >= 5:
        cert_offset, cert_size = struct.unpack_from("<II", data, opt_start + 112 + 4 * 8)
        if cert_offset != 0 or cert_size != 0:
            if cert_offset == 0 or cert_offset % 8 != 0 or cert_size < 8 or cert_offset + cert_size > len(data):
                raise ValueError("malformed PE security directory")
            pos = 0
            entries = 0
            while pos < cert_size:
                if pos + 8 > cert_size:
                    raise ValueError("malformed PE security directory")
                dw_len, w_rev, w_type = struct.unpack_from("<IHH", data, cert_offset + pos)
                if dw_len < 8 or w_rev != 0x0200 or w_type != 0x0002:
                    raise ValueError("malformed PE security directory")
                padded = (dw_len + 7) & ~7
                if pos + padded > cert_size:
                    raise ValueError("malformed PE security directory")
                entries += 1
                pos += padded
            if entries == 0 or pos != cert_size:
                raise ValueError("malformed PE security directory")
            return True
    return False


def archive_members(archive):
    if isinstance(archive, zipfile.ZipFile):
        for entry in archive.infolist():
            mode = entry.external_attr >> 16
            directory = entry.is_dir()
            if (entry.flag_bits & 1 or entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                    or stat.S_IFMT(mode) not in (0, stat.S_IFDIR if directory else stat.S_IFREG)
                    or entry.external_attr & 0x400):  # Windows reparse point
                raise ValueError(f"unsupported ZIP entry {entry.orig_filename!r}")
            yield entry.orig_filename, directory, mode, entry.file_size, entry
    else:
        for entry in archive:
            if entry.type not in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE) or entry.pax_headers:
                raise ValueError(f"unsupported tar entry {entry.name!r}")
            yield entry.name, entry.isdir(), entry.mode, entry.size, entry


def inspect(artifact: Path, suffix: str, target: str, machine: int, forbid: list[str], *,
            allow_legacy_layout: bool = False, max_glibc: tuple[int, ...] | None = None):
    linux = suffix.startswith("linux-")
    binaries = {name if linux else name + ".exe" for name in BINARIES}
    scripts = {"install.sh", "uninstall.sh"} if linux else set()
    current = release_files(linux)
    layouts = [current]
    if allow_legacy_layout:
        history = json.loads((Path(__file__).resolve().parents[1] /
                              "crates/broscribe-platform/src/release_layouts.json").read_text())
        layouts = [set(layout) for layout in history["linux" if linux else "windows"]]
    allowed = set.union(*layouts)
    directories = {ROOT.rstrip("/")}
    for name in allowed:
        directories.update(parent.as_posix() for parent in PurePosixPath(ROOT + name).parents
                           if parent.parts)
    seen, files, metadata = set(), set(), {}
    archived_dirs, executable_files = set(), set()
    pe_authenticode: dict[str, bool] = {}
    entries = installed = 0
    scan = forbidden_paths(forbid)
    scan_binary = forbidden_paths(forbid, upstream_paths(TARGETS[target][0]))
    if linux:
        handle = tarfile.open(artifact, "r:gz")
    else:
        handle = zipfile.ZipFile(artifact)
    with handle as archive:
        if isinstance(archive, zipfile.ZipFile) and archive.comment:
            raise ValueError("ZIP contains an archive comment")
        for raw, is_dir, mode, size, entry in archive_members(archive):
            name = raw.removesuffix("/") if is_dir else raw
            entries += 1
            if name.casefold() in seen or ".private." in name.casefold():
                raise ValueError(f"duplicate or private archive entry {name!r}")
            seen.add(name.casefold())
            if mode & 0o7022:
                raise ValueError(f"unsafe permissions on {name!r}")
            if is_dir:
                if name not in directories or size:
                    raise ValueError(f"unexpected archive directory {name!r}")
                archived_dirs.add(name)
                continue
            relative = name.removeprefix(ROOT)
            if name == relative or relative not in allowed:
                raise ValueError(f"unexpected archive file {name!r}")
            if not size:
                raise ValueError(f"empty archive file {name!r}")
            if linux and relative in binaries | scripts and mode & 0o111 != 0o111:
                raise ValueError(f"{name} is missing executable bits")
            installed += size
            files.add(relative)
            if mode & 0o111:
                executable_files.add(relative)
            data = archive.extractfile(entry).read() if linux else archive.read(entry)
            check_data = scan_binary if relative in binaries else scan
            if found := check_data(data) or scan(raw.encode("utf-8")):
                # Name the match: the build log is the only place to find it.
                shown = found.replace(b"\0", b"").decode("utf-8", "backslashreplace")
                raise ValueError(f"{relative} contains a forbidden builder or home path: {shown}")
            if relative in binaries:
                try:
                    if linux:
                        elf_runpath(data, machine, max_glibc=max_glibc)
                    else:
                        pe_authenticode[relative] = check_pe(data)
                except (ValueError, struct.error) as error:
                    raise ValueError(f"{relative}: {error}") from None
            elif relative == "LICENSE" and b"Apache License" not in data:
                raise ValueError("invalid BroScribe licence")
            elif relative == "NOTICE" and not any(line.startswith(b"Copyright ") for line in data.splitlines()):
                raise ValueError("invalid BroScribe NOTICE")
            elif relative == "THIRD_PARTY_NOTICES.txt":
                if not data.startswith(f"BroScribe third-party notices\nTarget: {target}\n".encode()) \
                        or b"\nINCOMPLETE:" in data or b"\nLicence and notice texts\n" not in data:
                    raise ValueError("invalid or incomplete third-party notices")
            elif relative in ("build-info.json", "third-party-inventory.json"):
                metadata[relative] = (json_object(data), data)
            elif relative == DESKTOP:
                if not all(line in data.splitlines() for line in (
                    b"[Desktop Entry]", b"Type=Application", b"Exec=broscribe-app", f"Icon={APP_ID}".encode()
                )):
                    raise ValueError("invalid BroScribe desktop file")
            elif relative in ICONS:
                dimensions = (ICONS[relative],) * 2
                if (len(data) < 24 or data[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"
                        or struct.unpack_from(">II", data, 16) != dimensions):
                    raise ValueError(f"{relative} is not a PNG of the declared size")
    if files not in layouts:
        if not allow_legacy_layout:
            raise ValueError(f"missing archive files: {', '.join(sorted(current - files))}")
        raise ValueError("archive file set does not match a known release layout")
    if linux and (executable_resources := executable_files & (files - binaries - scripts)):
        raise ValueError(f"{ROOT}{min(executable_resources)} must be a non-executable resource")
    # Directory members must also belong to the layout selected by the files.
    selected_dirs = {parent.as_posix() for name in files
                     for parent in PurePosixPath(ROOT + name).parents if parent.parts}
    if extra := archived_dirs - selected_dirs:
        raise ValueError(f"unexpected archive directories: {', '.join(sorted(extra))}")
    build = metadata["build-info.json"][0]
    inventory, inventory_bytes = metadata["third-party-inventory.json"]
    if (inventory.get("schema") != 1 or inventory.get("target") != target
            or inventory.get("complete") is not True or inventory.get("unresolved") != []):
        raise ValueError("third-party licence inventory is incomplete or for another target")
    for section in ("packages", "native", "embedded"):
        if not inventory.get(section) or any(item.get("status") != "ok" for item in inventory[section]):
            raise ValueError(f"third-party inventory has incomplete {section}")
    return build, inventory_bytes, entries, installed, pe_authenticode


def verify_windows_authenticode(artifact: Path, signing: dict, expected_names: set[str]) -> None:
    """Verify Authenticode validity, signer thumbprint, and timestamp on Windows hosts."""
    shell = shutil.which("pwsh") or shutil.which("powershell")
    if not shell:
        raise ValueError("PowerShell is required on Windows to verify Authenticode signatures")
    want_timestamp = signing["status"] == "authenticode-timestamped"
    want_thumbprint = signing["thumbprint"].strip().upper()
    with tempfile.TemporaryDirectory(prefix="broscribe-authenticode-") as tmp:
        stage = Path(tmp)
        paths: list[str] = []
        with zipfile.ZipFile(artifact) as archive:
            for exe in sorted(expected_names):
                target = stage / exe
                target.write_bytes(archive.read(f"{ROOT}{exe}"))
                paths.append(str(target))
        script = (
            "$ErrorActionPreference = 'Stop'; "
            "$paths = ($input | Out-String | ConvertFrom-Json); "
            "$rows = foreach ($p in @($paths)) { "
            "$s = Get-AuthenticodeSignature -LiteralPath $p; "
            "[PSCustomObject]@{ "
            "name = [IO.Path]::GetFileName($p); "
            "status = [string]$s.Status; "
            "thumbprint = if ($s.SignerCertificate) { [string]$s.SignerCertificate.Thumbprint } else { '' }; "
            "has_timestamp = [bool]$s.TimeStamperCertificate "
            "} }; "
            "ConvertTo-Json -InputObject @($rows) -Compress"
        )
        try:
            result = subprocess.run(
                [shell, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
                input=json.dumps(paths),
                capture_output=True, text=True, check=False, timeout=120,
            )
        except subprocess.TimeoutExpired:
            raise ValueError("Windows Authenticode inspection timed out") from None
        if result.returncode != 0:
            raise ValueError(f"Windows Authenticode inspection failed (exit {result.returncode})")
        rows = json.loads(result.stdout or "[]")
        if isinstance(rows, dict):
            rows = [rows]
        by_name = {row["name"]: row for row in rows}
        if set(by_name) != expected_names:
            raise ValueError("Windows Authenticode inspection did not return every shipping executable")
        for exe in sorted(expected_names):
            row = by_name[exe]
            if row.get("status") != "Valid":
                raise ValueError(f"{exe}: Authenticode signature status is {row.get('status')!r}, expected 'Valid'")
            if str(row.get("thumbprint", "")).strip().upper() != want_thumbprint:
                raise ValueError(f"{exe}: Authenticode signer thumbprint disagrees with provenance")
            has_ts = bool(row.get("has_timestamp"))
            if want_timestamp and not has_ts:
                raise ValueError(f"{exe}: provenance claims {signing['status']} but executable is not timestamped")
            if not want_timestamp and has_ts:
                raise ValueError(f"{exe}: provenance claims {signing['status']} but executable carries a timestamp")


def validate_windows_signing(signing: object, pe_authenticode: dict[str, bool], *,
                             artifact: Path | None = None,
                             check_authenticode: bool | None = None) -> None:
    if not isinstance(signing, dict):
        raise ValueError("missing or invalid signing metadata in Windows provenance")
    status = signing.get("status")
    if status == "unsigned":
        if set(signing) != {"status"}:
            raise ValueError("unsigned Windows provenance must contain only status")
        signed_bins = sorted(name for name, signed in pe_authenticode.items() if signed)
        if signed_bins:
            raise ValueError(
                "Windows provenance claims unsigned but executables carry a PE security directory: "
                + ", ".join(signed_bins)
            )
        return
    if status not in ("authenticode-untimestamped", "authenticode-timestamped"):
        raise ValueError("invalid Windows signing status in provenance")
    required = {"status", "thumbprint", "subject"}
    if status == "authenticode-timestamped":
        required.add("timestamp_server")
    if set(signing) != required:
        raise ValueError(f"unexpected keys in Windows signing provenance for {status}")
    for key in required:
        if not isinstance(signing.get(key), str) or not signing[key].strip():
            raise ValueError(f"invalid Windows signing field {key!r}")
    unsigned_bins = sorted(name for name, signed in pe_authenticode.items() if not signed)
    if unsigned_bins:
        raise ValueError(
            f"Windows provenance claims {status} but executables lack a PE security directory: "
            + ", ".join(unsigned_bins)
        )
    if check_authenticode is None:
        check_authenticode = sys.platform == "win32" and artifact is not None
    if check_authenticode:
        if artifact is None:
            raise ValueError("artifact path is required for Windows Authenticode verification")
        # inspect() already required an exact release layout. Older releases
        # can lack the speech helper, so check the executables in that layout.
        verify_windows_authenticode(artifact, signing, set(pe_authenticode))


def verify(artifact: Path, provenance: Path | None = None, forbid: list[str] = (),
           target_dir: Path | None = None, *, allow_legacy_layout: bool = False,
           max_glibc: tuple[int, ...] | None = None) -> None:
    match = re.fullmatch(r"BroScribe-(\d+\.\d+\.\d+)-([1-9]\d{0,8})-(linux-(?:x86_64|aarch64)\.tar\.gz|windows-x64\.zip)",
                         artifact.name, re.ASCII)
    if not match:
        raise ValueError("invalid release archive name")
    version, number, filename_suffix = match.groups()
    suffix = filename_suffix.split(".")[0]
    target, machine = next((target, machine) for target, (_, label, machine) in TARGETS.items() if label == suffix)
    forbid = [*builder_paths(TARGETS[target][0], build_roots(target_dir)), *forbid]
    checksum = sha256_file(artifact)
    if artifact.with_name(artifact.name + ".sha256").read_text(encoding="utf-8").split() != [checksum, artifact.name]:
        raise ValueError("SHA-256 sidecar does not match archive")
    build, inventory, entries, installed, pe_authenticode = inspect(
        artifact, suffix, target, machine, forbid, allow_legacy_layout=allow_legacy_layout,
        max_glibc=max_glibc)
    if (build.get("schema"), build.get("product"), build.get("version"), build.get("build"),
            build.get("target"), build.get("profile")) != (1, "BroScribe", version, int(number), target, "release"):
        raise ValueError("build-info.json disagrees with release name")
    if provenance is None:
        provenance = artifact.with_name(artifact.name.removesuffix(".zip").removesuffix(".tar.gz") + ".provenance.json")
    raw = provenance.read_bytes()
    if forbidden_paths(forbid)(raw):
        raise ValueError("provenance contains a forbidden builder or home path")
    actual = json_object(raw)
    signing = actual.get("signing")
    if suffix.startswith("windows-"):
        if allow_legacy_layout and "signing" not in actual:
            signed_bins = sorted(name for name, signed in pe_authenticode.items() if signed)
            if signed_bins:
                raise ValueError(
                    "legacy Windows provenance without signing metadata cannot carry a PE security directory: "
                    + ", ".join(signed_bins)
                )
        else:
            validate_windows_signing(signing, pe_authenticode, artifact=artifact)
    elif signing is not None:
        raise ValueError("unexpected signing metadata in desktop provenance")
    expected = artifact_record(artifact, build, inventory, entries, installed, signing=signing)
    if actual != expected:
        raise ValueError("provenance disagrees with archive or build information")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", type=Path)
    parser.add_argument("--provenance", type=Path)
    parser.add_argument("--forbid", action="append", default=[])
    parser.add_argument("--max-glibc", help="fail if a Linux binary requires a newer GLIBC_X.Y symbol")
    args = parser.parse_args()
    try:
        max_glibc = parse_glibc(args.max_glibc) if args.max_glibc else None
        verify(args.artifact, args.provenance, args.forbid, max_glibc=max_glibc)
    except (OSError, EOFError, ValueError, KeyError, AttributeError, TypeError, struct.error,
            zipfile.BadZipFile, tarfile.TarError) as error:
        print(f"verify-desktop-artifact: {error}", file=sys.stderr)
        return 1
    print(f"ok: {args.artifact}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
