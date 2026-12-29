#!/usr/bin/env python3
"""Build and package a native BroScribe Linux or Windows release."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from types import SimpleNamespace
import zipfile

from desktop_artifacts import (
    BINARIES, DESKTOP, ICONS, LICENCES, REPO, TARGETS, artifact_record, build_root_spellings,
    build_roots, builder_paths, json_bytes, json_object, native_build_fingerprint, sibling,
)

metadata = sibling("release-metadata")
verifier = sibling("verify-desktop-artifact")
SOURCE = REPO / "packaging/linux"
BRAND = REPO / "crates/broscribe-app/assets/brand/linux"
PINS = REPO / "third_party/sherpa-onnx"


def run(*command, **kwargs):
    kwargs.setdefault("cwd", REPO)
    return subprocess.run(command, check=True, **kwargs)


def output(*command, **kwargs) -> str:
    return run(*command, stdout=subprocess.PIPE, encoding="utf-8", **kwargs).stdout.strip()


def clean_commit() -> str:
    env = {**os.environ, "GIT_OPTIONAL_LOCKS": "0"}
    if output("git", "status", "--porcelain=v1", "--untracked-files=normal", env=env):
        raise ValueError("release needs a clean checkout, including untracked source files")
    return output("git", "rev-parse", "--verify", "HEAD", env=env)


def find_bash(windows: bool) -> str:
    bash = shutil.which("bash")
    if windows:
        if git := shutil.which("git"):
            for root in Path(git).parents[1:3]:
                git_bash = root / "bin" / "bash.exe"
                if git_bash.is_file():
                    return str(git_bash.resolve())
        # CreateProcess and PATH can both find the system WSL launcher.
        if bash and Path(bash).parent.name.lower() in {"system32", "syswow64", "sysnative", "windowsapps"}:
            bash = None
    if not bash:
        raise ValueError("Git Bash is required for Windows packaging" if windows else "bash is required for packaging")
    return str(Path(bash).resolve())


def build_native(target: str, target_dir: Path, remaps: dict[str, Path], bash: str, *,
                 source_date_epoch: str | None = None) -> None:
    windows = "windows" in target
    env = {**os.environ, "CARGO_TARGET_DIR": str(target_dir)}
    if not windows:
        # Emit .debug_line directly inside the Linux ELFs so package() can
        # extract standalone .debug symbols via objcopy before stripping copies.
        env["CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO"] = "off"
    if source_date_epoch and "SOURCE_DATE_EPOCH" not in env:
        env["SOURCE_DATE_EPOCH"] = source_date_epoch
    target_key = target.replace("-", "_")
    for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", f"CARGO_TARGET_{target_key.upper()}_RUSTFLAGS"):
        if name in env:
            raise ValueError(f"unset {name} before a release build")
    spellings = build_root_spellings(remaps)
    flags = [f"--remap-path-prefix={source}=/{label}" for label, source in spellings]
    linker = None
    if windows:
        env["MSYS2_ARG_CONV_EXCL"] = "*"
        # Git Bash puts its usr/bin first, where coreutils `link` shadows the
        # MSVC linker rustc would find on PATH. Verify MSVC's tools are first on
        # PATH (required for cl.exe and dumpbin.exe), then honor an explicit
        # MSVC-compatible linker such as Rust's bundled rust-lld.exe.
        msvc_linker = shutil.which("link.exe")
        if not msvc_linker or not (Path(msvc_linker).parent / "cl.exe").is_file():
            raise ValueError("put the MSVC tools (link.exe beside cl.exe) first on PATH")
        override_linker = env.get(f"CARGO_TARGET_{target_key.upper()}_LINKER")
        if override_linker:
            resolved = override_linker if Path(override_linker).is_file() else shutil.which(override_linker)
            if not resolved:
                raise ValueError(f"configured Windows linker does not exist: {override_linker}")
            linker = resolved
        else:
            linker = msvc_linker
        # rustc and CMake can spell a Windows path with either separator.
        flags = list(dict.fromkeys(
            f"--remap-path-prefix={path}=/{label}" for label, source in spellings
            for path in (str(source), source.as_posix())))
        flags += ["-Clink-arg=/PDBALTPATH:%_PDB%", "-Clink-arg=/Brepro"]
        if any(re.search(r"""[\s'"%;]""", str(path)) for _, path in spellings):
            raise ValueError("Windows C/C++ path trimming requires build paths without whitespace, quotes, percent signs or semicolons")
        trim_flags = [f"/d1trimfile:{path}" for _, source in spellings
                      for path in (str(source).replace("/", "\\"), source.as_posix())]
        # cc can parse shell quoting, but the cmake crate rejoins the resulting
        # compiler arguments when it populates CMAKE_C_FLAGS / CMAKE_CXX_FLAGS.
        shell_escaped = env.get("CC_SHELL_ESCAPED_FLAGS") not in (None, "", "0", "false", "no")
        maps = shlex.join(trim_flags) if shell_escaped else " ".join(trim_flags)
    else:
        flags += ["-Clink-arg=-Wl,-rpath,$ORIGIN"]
        if shutil.which("ld.lld"):
            flags += ["-Clink-arg=-fuse-ld=lld"]
        if any(not re.fullmatch(r"/[A-Za-z0-9._/+@,-]+", str(path)) for _, path in spellings):
            raise ValueError("Linux build paths must allow unquoted C/C++ prefix-map flags")
        maps = " ".join(f"-ffile-prefix-map={source}=/{label}" for label, source in spellings)
    # Exporting prefix maps shadows Cargo's [env] defaults. Keep the target's
    # native flags (in particular the Linux x64 ONNX Runtime ABI) in the build
    # and in the fingerprint that invalidates cached CMake objects.
    cargo_env = tomllib.loads((REPO / ".cargo/config.toml").read_text(encoding="utf-8"))["env"]
    for language in ("CFLAGS", "CXXFLAGS"):
        name = f"{language}_{target_key}"
        env[name] = " ".join(value for value in (env.get(name), cargo_env.get(name), maps) if value)
    stamp_payload = json.dumps({
        "target": target,
        "native_settings": native_build_fingerprint(env),
        "linker": linker or ("ld.lld" if (not windows and shutil.which("ld.lld")) else ""),
    }, sort_keys=True).encode("utf-8")
    native_stamp = hashlib.sha256(stamp_payload).hexdigest()
    stamp_file = None
    if isinstance(target_dir, Path):
        release_dir = target_dir / target / "release"
        stamp_file = release_dir / ".broscribe-native-build-flags"
        if not stamp_file.is_file() or stamp_file.read_text(encoding="utf-8").strip() != native_stamp:
            # A failed rebuild can leave new CMake objects under the old settings.
            stamp_file.unlink(missing_ok=True)
            build_dir = release_dir / "build"
            if build_dir.is_dir():
                for native in ("whisper-rs-sys", "transcribe-cpp-sys"):
                    for child in build_dir.glob(native + "*"):
                        shutil.rmtree(child)
    # --config appends these to the repository's MSVC +crt-static rustflags.
    # RUSTFLAGS would discard that required target policy. The flags go in a
    # file: Git Bash's argument parser turns the escaped backslashes of an
    # inline TOML value into invalid escapes. JSON strings are TOML strings.
    packages = ["broscribe-cli" if name == "broscribe" else name for name in BINARIES]
    with tempfile.TemporaryDirectory(prefix="broscribe-rustflags-") as scratch:
        config = Path(scratch) / "rustflags.toml"
        table = f"[target.{target}]\nrustflags = {json.dumps(flags)}\n"
        if linker:
            table += f"linker = {json.dumps(linker)}\n"
        config.write_text(table, encoding="utf-8")
        run(bash, "scripts/build-target.sh", target, "build", "--locked", "--release",
            "--config", config.as_posix(),
            *(arg for package in packages for arg in ("-p", package)), env=env)
    if stamp_file is not None:
        stamp_file.parent.mkdir(parents=True, exist_ok=True)
        stamp_file.write_text(native_stamp + "\n", encoding="utf-8")


def check_windows_imports(release_dir: Path) -> None:
    unshipped = re.compile(
        r"^\s+(?:sherpa[-_]onnx|onnxruntime|vcruntime|msvcp|msvcr|ucrtbase|api-ms-win-crt)"
        r"[^\s]*\.dll\s*$", re.IGNORECASE | re.MULTILINE)
    for name in BINARIES:
        imports = output("dumpbin.exe", "/DEPENDENTS", str(release_dir / (name + ".exe")))
        if match := unshipped.search(imports):
            raise ValueError(f"{name}.exe links an unshipped runtime: {match.group().strip()}")
        print(imports)


def pinned_library(target: str, bash: str) -> tuple[Path, str, str]:
    # Delegate pin and .verified interpretation to the same code as the linker wrapper.
    code = """
source third_party/sherpa-onnx/pins.sh
sherpa_check_lock Cargo.lock
target=$(sherpa_target_for_triple "$1")
sherpa_lib_verified "third_party/sherpa-onnx/lib-$target" "$target" || {
    echo "Missing pinned sherpa-onnx inputs for $target: run fetch.sh --target $target first." >&2
    exit 1
}
archive=$(sherpa_archive "$target")
printf '%s\n' "$archive"
sherpa_sha256 "$archive"
"""
    archive, checksum = output(bash, "-ec", code, "package-desktop", target).splitlines()
    return PINS / f"lib-{TARGETS[target][0]}", archive, checksum


def payload(release_dir: Path, notices_dir: Path, build: dict, linux: bool):
    files = {}
    for name in BINARIES:
        name = name if linux else name + ".exe"
        source = release_dir / name
        if not stat.S_ISREG(source.lstat().st_mode):
            raise ValueError(f"{name} must be a regular executable")
        files[name] = (source, 0o755)
    for name in ("LICENSE", "NOTICE"):
        files[name] = (REPO / name, 0o644)
    for name in LICENCES - {"LICENSE", "NOTICE", "build-info.json"}:
        contents = (notices_dir / name).read_text(encoding="utf-8")
        files[name] = (contents.encode(), 0o644)
    files["build-info.json"] = (json_bytes(build), 0o644)
    if linux:
        files[DESKTOP] = (SOURCE / Path(DESKTOP).name, 0o644)
        for script in ("install.sh", "uninstall.sh"):
            files[script] = (SOURCE / script, 0o755)
        for name, size in ICONS.items():
            image = "window-icon.png" if size == 128 else f"app-icon-{size}.png"
            files[name] = (BRAND / image, 0o644)
    return files


def write_archive(artifact: Path, files: dict, linux: bool) -> tuple[int, int]:
    """Preserve content and intended modes with synthetic, stable archive metadata."""
    installed = 0
    with artifact.open("wb") as raw:
        if linux:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed, \
                    tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                for name, (source, mode) in sorted(files.items()):
                    info = tarfile.TarInfo(verifier.ROOT + name)
                    info.mode = mode
                    info.size = len(source) if isinstance(source, bytes) else source.stat().st_size
                    with (io.BytesIO(source) if isinstance(source, bytes) else source.open("rb")) as contents:
                        archive.addfile(info, contents)
                    installed += info.size
        else:
            with zipfile.ZipFile(raw, mode="w", compression=zipfile.ZIP_DEFLATED) as archive:
                for name, (source, mode) in sorted(files.items()):
                    info = zipfile.ZipInfo(verifier.ROOT + name)
                    info.create_system = 3
                    info.external_attr = (stat.S_IFREG | mode) << 16
                    info.compress_type = zipfile.ZIP_DEFLATED
                    with (io.BytesIO(source) if isinstance(source, bytes) else source.open("rb")) as contents:
                        with archive.open(info, "w") as member:
                            shutil.copyfileobj(contents, member, length=1 << 20)
                    installed += info.file_size
    return len(files), installed


def write_release(dist: Path, work: Path, build: dict, files: dict, forbid: list[str],
                  signing: dict | None = None, max_glibc: tuple[int, ...] | None = None,
                  symbols_archive: Path | None = None) -> Path:
    suffix = TARGETS[build["target"]][1]
    linux = suffix.startswith("linux-")
    stem = f"BroScribe-{build['version']}-{build['build']}-{suffix}"
    artifact = work / (stem + (".tar.gz" if linux else ".zip"))
    provenance = work / (stem + ".provenance.json")
    sidecar = work / (artifact.name + ".sha256")
    for previous in sorted(dist.glob("*.provenance.json")):
        record = json_object(previous.read_bytes())
        if record["git"]["commit"] != build["git"]["commit"] and record["build"] >= build["build"]:
            raise ValueError(f"build number must increase over {previous.name}")
    entries, installed = write_archive(artifact, files, linux)
    if not linux and signing is None:
        signing = {"status": "unsigned"}
    record = artifact_record(artifact, build, files["third-party-inventory.json"][0], entries, installed,
                             signing=signing)
    provenance.write_bytes(json_bytes(record))
    sidecar.write_bytes(f"{record['artifact']['sha256']}  {artifact.name}\n".encode())
    verifier.verify(artifact, provenance, forbid, target_dir=dist.parent, max_glibc=max_glibc)
    if symbols_archive is not None:
        symbols_dir = dist / "symbols"
        symbols_dir.mkdir(parents=True, exist_ok=True)
        symbols_archive.replace(symbols_dir / symbols_archive.name)
    for path in (sidecar, provenance, artifact):
        path.replace(dist / path.name)
    return dist / artifact.name


def resolve_build_number() -> str:
    if explicit := os.environ.get("BROSCRIBE_BUILD_NUMBER"):
        return explicit
    env = {**os.environ, "GIT_OPTIONAL_LOCKS": "0"}
    if output("git", "rev-parse", "--is-shallow-repository", env=env) == "true":
        raise ValueError("shallow clone cannot compute a monotonic build number; set BROSCRIBE_BUILD_NUMBER")
    return output("git", "rev-list", "--count", "HEAD", env=env)


def prepare_linux_binaries(release_dir: Path, stripped_dir: Path, symbols_stage: Path) -> None:
    """Extract standalone .debug symbols and strip copies for Linux packaging."""
    objcopy = shutil.which("objcopy") or shutil.which("llvm-objcopy")
    if not objcopy:
        raise ValueError("objcopy (or llvm-objcopy) is required to extract Linux debug symbols")
    stripped_dir.mkdir(parents=True, exist_ok=True)
    symbols_stage.mkdir(parents=True, exist_ok=True)
    for name in BINARIES:
        source = release_dir / name
        if not stat.S_ISREG(source.lstat().st_mode):
            raise ValueError(f"{name} must be a regular executable")
        debug_file = symbols_stage / f"{name}.debug"
        stripped = stripped_dir / name
        run(objcopy, "--only-keep-debug", str(source), str(debug_file))
        run(objcopy, "--strip-unneeded", str(source), str(stripped))
        run(objcopy, f"--add-gnu-debuglink={debug_file.name}", str(stripped.resolve()), cwd=symbols_stage)
        stripped.chmod(0o755)


MSF7_MAGIC = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0"


def _validate_pdb(path: Path) -> None:
    size = path.stat().st_size
    with path.open("rb") as handle:
        header = handle.read(56)
    if len(header) < 56 or not header.startswith(MSF7_MAGIC):
        raise ValueError(f"invalid or empty Windows PDB symbol file: {path.name}")
    block_size, _free_block_map, num_blocks, num_dir_bytes = struct.unpack_from("<IIII", header, 32)
    if block_size not in (512, 1024, 2048, 4096, 8192, 16384, 32768):
        raise ValueError(f"invalid MSF block size in Windows PDB symbol file: {path.name}")
    if num_blocks < 3 or num_dir_bytes == 0 or num_dir_bytes > size or size != num_blocks * block_size:
        raise ValueError(f"truncated or malformed Windows PDB symbol file: {path.name}")


def _validate_elf_debug(path: Path) -> None:
    data = path.read_bytes()
    if len(data) < 64 or data[:6] != b"\x7fELF\x02\x01":
        raise ValueError(f"invalid or empty Linux debug symbol file: {path.name}")
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    if (e_shoff == 0 or e_shentsize < 64 or e_shnum == 0 or e_shstrndx >= e_shnum
            or e_shoff + e_shnum * e_shentsize > len(data)):
        raise ValueError(f"truncated ELF section headers in Linux debug file: {path.name}")
    str_hdr = e_shoff + e_shstrndx * e_shentsize
    str_off, str_size = struct.unpack_from("<QQ", data, str_hdr + 24)
    if str_off + str_size > len(data):
        raise ValueError(f"truncated ELF section string table in Linux debug file: {path.name}")
    shstrtab = data[str_off:str_off + str_size]
    for i in range(e_shnum):
        hdr = e_shoff + i * e_shentsize
        sh_name, sh_type = struct.unpack_from("<II", data, hdr)
        sh_off, sh_size = struct.unpack_from("<QQ", data, hdr + 24)
        if sh_name >= len(shstrtab):
            continue
        end = shstrtab.find(b"\0", sh_name)
        name = shstrtab[sh_name:end if end >= 0 else len(shstrtab)]
        if name == b".debug_line":
            if sh_type == 1 and sh_size > 0 and sh_off + sh_size <= len(data):
                return
            raise ValueError(f"Linux debug file has empty or non-PROGBITS .debug_line: {path.name}")
    raise ValueError(f"Linux debug file is missing DWARF .debug_line section: {path.name}")


def stage_debug_symbols(symbols_source_dir: Path, stage_dir: Path, build: dict) -> Path:
    """Validate and stage debug symbols (.pdb on Windows, .debug on Linux) for every shipping binary."""
    suffix = TARGETS[build["target"]][1]
    linux = suffix.startswith("linux-")
    ext = ".debug" if linux else ".pdb"
    found: list[Path] = []
    missing: list[str] = []
    for name in BINARIES:
        candidates = [symbols_source_dir / f"{name}{ext}", symbols_source_dir / f"{name.replace('-', '_')}{ext}"]
        match = next((path for path in candidates if path.is_file()), None)
        if match is None:
            missing.append(name)
        else:
            if linux:
                _validate_elf_debug(match)
            else:
                _validate_pdb(match)
            found.append(match)
    if missing:
        raise ValueError(
            f"missing {ext} debug symbols for shipping binaries: {', '.join(missing)}"
        )
    stage_dir.mkdir(parents=True, exist_ok=True)
    archive_path = stage_dir / f"BroScribe-{build['version']}-{build['build']}-{suffix}-symbols.zip"
    with zipfile.ZipFile(archive_path, mode="w", compression=zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(found, key=lambda p: p.name):
            info = zipfile.ZipInfo(path.name)
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | 0o644) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            with path.open("rb") as handle, archive.open(info, "w") as member:
                shutil.copyfileobj(handle, member, length=1 << 20)
    return archive_path


def package(args) -> None:
    if args.target != next((line[6:] for line in output("rustc", "-vV").splitlines() if line.startswith("host: ")), ""):
        raise ValueError(f"{args.target} requires its native Rust host")
    if not output("cargo", "--version").startswith("cargo 1.100.0 "):
        raise ValueError("use the repository's pinned Cargo 1.100.0")
    commit = clean_commit()
    remaps = build_roots(args.target_dir)
    target_dir = remaps["__build_target__"].resolve()
    dist = target_dir / "dist"
    cwd_lock = REPO / "Cargo.lock"
    bash = find_bash(args.target.endswith("-windows-msvc"))
    lib_dir, archive, sha256 = pinned_library(args.target, bash)
    build = metadata.build_info(SimpleNamespace(
        version=tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"],
        build=resolve_build_number(),
        target=args.target, profile="release", git_commit=commit, git_dirty="false",
        rustc=output("rustc", "--version"), cargo=output("cargo", "--version"), cargo_lock=cwd_lock,
        sherpa_archive=archive, sherpa_sha256=sha256,
        copyright=next(line for line in (REPO / "NOTICE").read_text(encoding="utf-8").splitlines() if line.startswith("Copyright ")),
    ))
    release_dir = target_dir / args.target / "release"
    receipt = release_dir / ".broscribe-release-build.json"
    if not args.package_only:
        receipt.unlink(missing_ok=True)
        epoch = output("git", "show", "-s", "--format=%ct", "HEAD",
                       env={**os.environ, "GIT_OPTIONAL_LOCKS": "0"})
        build_native(args.target, target_dir, remaps, bash, source_date_epoch=epoch)
    if clean_commit() != commit:
        raise ValueError("checkout changed during the release build")
    if args.package_only:
        if json_object(receipt.read_bytes()) != build:
            raise ValueError("native build receipt disagrees with this release")
    else:
        receipt.write_bytes(json_bytes(build))
    if args.build_only:
        return
    if args.target.endswith("-windows-msvc"):
        check_windows_imports(release_dir)
    signing = json_object(args.signing_json.read_bytes()) if args.signing_json else None
    dist.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".broscribe-package-", dir=dist) as tmp:
        work = Path(tmp)
        notices_cmd = [
            sys.executable, "scripts/third-party-notices.py", "--target", args.target,
            "--out-dir", str(work), "--native-lib-dir", str(lib_dir),
        ]
        if args.sbom_out:
            notices_cmd += ["--sbom-spdx", str(args.sbom_out)]
        run(*notices_cmd, env={**os.environ, "PYTHONUTF8": "1"})
        linux = args.target.endswith("-linux-gnu")
        bin_dir = release_dir
        symbols_source = release_dir
        if linux:
            bin_dir = work / "stripped"
            symbols_source = work / "symbols"
            prepare_linux_binaries(release_dir, bin_dir, symbols_source)
        files = payload(bin_dir, work, build, linux)
        if clean_commit() != commit:
            raise ValueError("checkout changed during licence generation")
        max_glibc = verifier.parse_glibc(args.max_glibc) if args.max_glibc else None
        # Validate and stage debug symbols before placing any release files into dist.
        staged_symbols = stage_debug_symbols(symbols_source, work / "symbols-archive", build)
        artifact = write_release(dist, work, build, files,
                                 [*builder_paths(TARGETS[args.target][0], remaps), *args.forbid],
                                 signing=signing, max_glibc=max_glibc,
                                 symbols_archive=staged_symbols)
        print(artifact)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--forbid", action="append", default=[])
    parser.add_argument("--signing-json", type=Path, help="optional Authenticode signing metadata for provenance")
    parser.add_argument("--sbom-out", type=Path, help="optional path to write an SPDX 2.3 JSON SBOM")
    parser.add_argument("--max-glibc", help="fail if a Linux binary requires a newer GLIBC_X.Y symbol")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--build-only", action="store_true", help="build first for optional Authenticode signing")
    mode.add_argument("--package-only", action="store_true", help="package outputs from --build-only")
    try:
        package(parser.parse_args())
    except (OSError, EOFError, ValueError, KeyError, TypeError, StopIteration,
            metadata.MetadataError, subprocess.CalledProcessError) as error:
        print(f"package-desktop: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
