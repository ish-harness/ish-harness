#!/usr/bin/env python3
"""Build, package and check the released `ish` archive of one target.

    package_ish_release.py build --target TRIPLE                    cargo build of the released `ish`; prints the binary's path
    package_ish_release.py package --binary PATH --target TRIPLE --version 0.2.1 --out DIR [--logo PATH]
    package_ish_release.py check ARCHIVE
    package_ish_release.py unpack ARCHIVE DIR                       check, then write the archive's folder into DIR

Targets: {x86_64,aarch64}-unknown-linux-musl and {x86_64,aarch64}-apple-darwin (`.tar.gz`), and
{x86_64,aarch64}-pc-windows-msvc (`.zip`).

`build` uses the settings of the bundled SDK libraries (build_native_library.py): on macOS the system's TLS and
MACOSX_DEPLOYMENT_TARGET, on Windows the system's TLS and a statically linked C runtime; Linux is a static musl binary with
rustls (install `musl-tools` first). The job supervisor is compiled for the same target and embedded in the binary. On macOS
the binary gets an ad-hoc signature; signing with the owner's certificates is sign_ish_release.py.

`package` writes `ish-<version>-<target>.tar.gz` (or `.zip`) and its `.sha256` file (`<digest>  <name>`, as `sha256sum`
writes it). The archive holds one top folder named like the archive without its extension, and in it exactly the binary
(0755; `ish.exe` on Windows), LICENSE and ish-logo.svg (0644):

    ish-<version>-<target>/
    ish-<version>-<target>/LICENSE
    ish-<version>-<target>/ish
    ish-<version>-<target>/ish-logo.svg

It is reproducible: sorted members, fixed owner, every time set to SOURCE_DATE_EPOCH (0 when unset; a zip cannot hold a
time before 1980), and a gzip header with no name and no time. Packaging refuses a binary that is not what its target needs:

  * Linux: a static ELF of the architecture (no NEEDED entries in `readelf -d`),
  * macOS: a Mach-O of the architecture that needs only libraries under /usr/lib and /System/Library, runs on the oldest
    macOS the packages claim, and carries a code signature (ad-hoc or better),
  * Windows: a PE of the architecture that imports no Visual C++ runtime and no universal CRT.

`check` re-verifies an archive: its sha256 file names it and matches, it has exactly the layout above with regular files,
and its binary passes the same checks. Exit status 0 when all hold, 1 otherwise.
"""
import argparse
import gzip
import hashlib
import io
import os
import pathlib
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import build_native_library as native  # noqa: E402  the rules the bundled SDK libraries follow

DEFAULT_LOGO = ROOT / "docs/assets/ish-logo.svg"
ARCHES = ("x86_64", "aarch64")
TARGETS = [f"{arch}-{system}" for system in ("unknown-linux-musl", "apple-darwin", "pc-windows-msvc") for arch in ARCHES]
ELF_MACHINES = {"x86_64": 62, "aarch64": 183}
MACHO_CPUS = {"x86_64": 0x01000007, "aarch64": 0x0100000C}
PE_MACHINES = {"x86_64": 0x8664, "aarch64": 0xAA64}


def system_of(target):
    return "windows" if "windows" in target else "macos" if "apple" in target else "linux"


def suffix_of(target):
    return ".zip" if system_of(target) == "windows" else ".tar.gz"


def binary_name(target):
    return "ish.exe" if system_of(target) == "windows" else "ish"


def files_of(target):
    """Member (inside the top folder) -> mode. The top folder itself is 0755."""
    return {"LICENSE": 0o644, binary_name(target): 0o755, "ish-logo.svg": 0o644}


def sha256_of(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def elf_problems(binary, target):
    """Problems with `binary` as a static ELF for `target` (empty list: fine)."""
    problems = []
    data = pathlib.Path(binary).read_bytes()[:20]
    if data[:4] != b"\x7fELF":
        return [f"{binary} is not an ELF file"]
    machine = int.from_bytes(data[18:20], "little")
    expected = ELF_MACHINES[target.split("-")[0]]
    if machine != expected:
        problems.append(f"{binary}: ELF machine {machine}, expected {expected} for {target}")
    readelf = shutil.which("readelf") or shutil.which("llvm-readelf")
    if readelf is None:
        problems.append("readelf not found: cannot check that the binary is static")
    else:
        done = subprocess.run([readelf, "-d", str(binary)], capture_output=True, text=True)
        # On a truncated file readelf reports errors, finds no dynamic section and still exits 0.
        if done.returncode != 0 or "error:" in done.stderr.lower():
            problems.append(f"{binary}: readelf cannot read it (exit status {done.returncode}): {done.stderr.strip()}")
        needed = [line for line in done.stdout.splitlines() if "NEEDED" in line]
        if needed:
            problems.append(f"{binary} is dynamically linked: {' '.join(n.strip() for n in needed)}")
    return problems


def macho_load_commands(data):
    """(command, its bytes) for each load command of a thin 64-bit little-endian Mach-O."""
    (count,) = struct.unpack_from("<I", data, 16)
    offset = 32
    for _ in range(count):
        command, size = struct.unpack_from("<II", data, offset)
        if size < 8 or offset + size > len(data):
            raise ValueError("a load command runs past the file")
        yield command, data[offset : offset + size]
        offset += size


def macho_problems(binary, target):
    """Problems with `binary` as a macOS executable for `target`. Read from the file, so any system can check it."""
    data = pathlib.Path(binary).read_bytes()
    if data[:4] != b"\xcf\xfa\xed\xfe":
        return [f"{binary} is not a 64-bit Mach-O file of one architecture"]
    cpu = struct.unpack_from("<I", data, 4)[0]
    if cpu != MACHO_CPUS[target.split("-")[0]]:
        return [f"{binary}: Mach-O CPU type {cpu:#x}, not {target}"]
    problems, minimums, signed = [], [], False
    try:
        for command, body in macho_load_commands(data):
            if command in (0xC, 0x80000018, 0x8000001F, 0x20, 0x80000023):  # load, weak, reexport, lazy, upward dylib
                (start,) = struct.unpack_from("<I", body, 8)
                library = body[start:].split(b"\0", 1)[0].decode(errors="replace")
                if not library.startswith(native.MACOS_SYSTEM):
                    problems.append(f"{binary} needs {library}, which is not part of macOS")
            elif command == 0x32 and struct.unpack_from("<I", body, 8)[0] == 1:  # LC_BUILD_VERSION, platform macOS
                minimums.append(struct.unpack_from("<I", body, 12)[0])
            elif command == 0x24:  # LC_VERSION_MIN_MACOSX
                minimums.append(struct.unpack_from("<I", body, 8)[0])
            elif command == 0x1D:  # LC_CODE_SIGNATURE
                signed = True
    except (ValueError, struct.error) as error:
        return [f"{binary}: cannot read its load commands ({error})"]
    claimed = native.MACOS_MINIMUM[0] << 16 | native.MACOS_MINIMUM[1] << 8
    if not minimums:
        problems.append(f"{binary} names no minimum macOS")
    problems += [f"{binary} needs macOS {value >> 16}.{value >> 8 & 0xFF}, above {native.macos_minimum()}"
                 for value in minimums if value > claimed]
    if not signed:
        problems.append(f"{binary} carries no code signature; it would not start on Apple silicon")
    return problems


def pe_problems(binary, target):
    """Problems with `binary` as a Windows executable for `target`."""
    data = pathlib.Path(binary).read_bytes()
    try:
        if data[:2] != b"MZ":
            return [f"{binary} is not a PE file"]
        header = struct.unpack_from("<I", data, 0x3C)[0]
        if data[header : header + 4] != b"PE\0\0":
            return [f"{binary} is not a PE file"]
        machine = struct.unpack_from("<H", data, header + 4)[0]
        if machine != PE_MACHINES[target.split("-")[0]]:
            return [f"{binary}: PE machine {machine:#x}, not {target}"]
        return [f"{binary} {problem}" for problem in native.pe_problems(native.pe_imports(data))]
    except (ValueError, IndexError, struct.error) as error:
        return [f"{binary}: cannot read its imports ({error})"]


def binary_problems(binary, target):
    return {"linux": elf_problems, "macos": macho_problems, "windows": pe_problems}[system_of(target)](binary, target)


def build(args):
    target, system = args.target, system_of(args.target)
    env = dict(os.environ)
    for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        if env.get(name):
            raise SystemExit(f"{name} is set; it would replace the flags of the released build. Unset it.")
    command = ["cargo", "build", "-p", "ish-cli", "--release", "--locked", "--target", target]
    triple = target.upper().replace("-", "_")
    if system == "linux":
        env["ISH_PORTABLE_SUPERVISOR"] = "1"
        env[f"CC_{target.replace('-', '_')}"] = "musl-gcc"
    else:
        command += ["--no-default-features", "--features", "native-tls"]
    if system == "macos":
        env["MACOSX_DEPLOYMENT_TARGET"] = native.macos_minimum()
    if system == "windows":
        env[f"CARGO_TARGET_{triple}_RUSTFLAGS"] = "-C target-feature=+crt-static"
    subprocess.run(command, cwd=ROOT, env=env, check=True, stdout=sys.stderr)
    built = pathlib.Path(env.get("CARGO_TARGET_DIR") or ROOT / "target").resolve() / target / "release" / binary_name(target)
    if system == "linux":
        subprocess.run(["strip", "--strip-unneeded", str(built)], check=True)
    if system == "macos":
        # Apple silicon starts only signed code; the linker signs arm64 output ad hoc and leaves x86_64 unsigned.
        subprocess.run(["codesign", "--force", "--sign", "-", str(built)], check=True)
        subprocess.run(["codesign", "--verify", "--strict", str(built)], check=True)
    print(built)
    return 0


def fixed_time():
    value = os.environ.get("SOURCE_DATE_EPOCH", "0")
    if not value.isdigit():
        raise SystemExit(f"SOURCE_DATE_EPOCH must be a whole number of seconds, got {value!r}")
    return int(value)


def tar_info(name, mode, mtime, size=0, kind=tarfile.REGTYPE):
    info = tarfile.TarInfo(name)
    info.type = kind
    info.size = size
    info.mode = mode
    info.mtime = mtime
    info.uid = info.gid = 0
    info.uname = info.gname = ""
    return info


def write_tar(path, top, files, sources, mtime):
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        archive.addfile(tar_info(top, 0o755, mtime, kind=tarfile.DIRTYPE))
        for member in sorted(files):
            source = sources[member]
            info = tar_info(f"{top}/{member}", files[member], mtime, size=source.stat().st_size)
            with open(source, "rb") as handle:
                archive.addfile(info, handle)
    with open(path, "wb") as handle:
        with gzip.GzipFile(filename="", mode="wb", fileobj=handle, mtime=0) as gz:
            gz.write(raw.getvalue())


def write_zip(path, top, files, sources, mtime):
    stamp = time.gmtime(max(mtime, 315532800))[:6]  # 1980-01-01, the earliest time of a zip
    with zipfile.ZipFile(path, "w") as archive:
        for member in [""] + sorted(files):
            info = zipfile.ZipInfo(f"{top}/{member}", stamp)
            info.create_system = 3  # Unix, so the modes below are read the same wherever the zip was written
            info.external_attr = (0o100000 | files[member]) << 16 if member else (0o040755 << 16 | 0x10)
            info.compress_type = zipfile.ZIP_DEFLATED if member else zipfile.ZIP_STORED
            archive.writestr(info, sources[member].read_bytes() if member else b"")


def package(args):
    if args.target not in TARGETS:
        raise SystemExit(f"unsupported target {args.target}; choose one of {', '.join(TARGETS)}")
    if not re.fullmatch(r"\d+\.\d+\.\d+", args.version):
        raise SystemExit(f"--version must be an exact release version like 0.2.1, got {args.version}")
    logo = pathlib.Path(args.logo) if args.logo else DEFAULT_LOGO
    if logo.suffix != ".svg":
        raise SystemExit(f"--logo must be an .svg file, got {logo}")
    problems = binary_problems(args.binary, args.target)
    if problems:
        raise SystemExit("\n".join(problems))
    files, program = files_of(args.target), binary_name(args.target)
    sources = {"LICENSE": ROOT / "LICENSE", program: pathlib.Path(args.binary), "ish-logo.svg": logo}
    for source in sources.values():
        if not source.is_file():
            raise SystemExit(f"{source} is not a file")
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    top = f"ish-{args.version}-{args.target}"
    name = top + suffix_of(args.target)
    tarball = out / name
    mtime = fixed_time()
    if name.endswith(".zip"):
        write_zip(tarball, top, files, sources, mtime)
    else:
        write_tar(tarball, top, files, sources, mtime)
    digest = sha256_of(tarball)
    # Bytes, not text: Windows would end the line with CR LF, and `shasum -c` then looks for a file named `<name>\r`.
    (out / f"{name}.sha256").write_bytes(f"{digest}  {name}\n".encode())
    print(f"{tarball} sha256 {digest}")
    return 0


def tar_members(path):
    """(name, kind, mode, bytes or None, uid, gid) of every member; kind is `file`, `dir` or `other`."""
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            kind = "file" if member.isreg() else "dir" if member.isdir() else "other"
            data = archive.extractfile(member).read() if kind == "file" else None
            yield member.name, kind, member.mode & 0o7777, data, member.uid, member.gid


def zip_members(path):
    with zipfile.ZipFile(path) as archive:
        for info in archive.infolist():
            mode = info.external_attr >> 16
            kind = "dir" if info.is_dir() else "file" if mode >> 12 in (0, 8) else "other"
            data = archive.read(info) if kind == "file" else None
            yield info.filename.rstrip("/"), kind, mode & 0o7777, data, 0, 0


def layout_problems(members, top, files):
    """Problems with `members` against the released layout (empty list: fine)."""
    problems = []
    names = [member[0] for member in members]
    expected = [top] + [f"{top}/{member}" for member in sorted(files)]
    if sorted(names) != expected:
        problems.append(f"members are {sorted(names)}, expected {expected}")
    for name, kind, mode, _data, uid, gid in members:
        if uid != 0 or gid != 0:
            problems.append(f"{name} is owned by {uid}:{gid}, expected 0:0")
        if name == top:
            if kind != "dir":
                problems.append(f"{top} is not a directory")
            elif mode != 0o755:
                problems.append(f"{top} has mode {mode:o}, expected 755")
        elif name.startswith(f"{top}/") and name[len(top) + 1 :] in files:
            want = files[name[len(top) + 1 :]]
            if kind != "file":
                problems.append(f"{name} is not a regular file")
            elif mode != want:
                problems.append(f"{name} has mode {mode:o}, expected {want:o}")
    return problems


def parse_name(name):
    """(top folder, target) of a released archive's file name, or None."""
    match = re.fullmatch(r"(ish-\d+\.\d+\.\d+-(.+?))(\.tar\.gz|\.zip)", name)
    if not match or match.group(2) not in TARGETS or match.group(3) != suffix_of(match.group(2)):
        return None
    return match.group(1), match.group(2)


def verify(tarball):
    """(problems, members) of a released archive."""
    parsed = parse_name(tarball.name)
    if not parsed:
        return [f"unexpected archive name {tarball.name}"], []
    top, target = parsed
    files = files_of(target)
    problems, members = [], []
    sha_file = tarball.with_name(tarball.name + ".sha256")
    if not sha_file.exists():
        problems.append(f"{sha_file} is missing")
    else:
        if sha_file.read_bytes() != f"{sha256_of(tarball)}  {tarball.name}\n".encode():
            problems.append(f"{sha_file.name} does not hold exactly `<sha256>  {tarball.name}` and a newline for this archive")
    try:
        members = list((zip_members if tarball.name.endswith(".zip") else tar_members)(tarball))
        layout = layout_problems(members, top, files)
        problems += layout
        if not layout:
            with tempfile.TemporaryDirectory() as scratch:
                binary = pathlib.Path(scratch) / binary_name(target)
                binary.write_bytes(next(m[3] for m in members if m[0] == f"{top}/{binary.name}"))
                problems += binary_problems(binary, target)
    except (OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        problems.append(f"cannot read {tarball.name}: {error}")
    return problems, members


def check(args):
    tarball = pathlib.Path(args.tarball)
    problems, _ = verify(tarball)
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        top, target = parse_name(tarball.name)
        print(f"{tarball.name}: sha256 matches, layout {top}/{{{','.join(sorted(files_of(target)))}}}, binary fits {target}")
    return 1 if problems else 0


def unpack(args):
    problems, members = verify(pathlib.Path(args.tarball))
    if problems:
        raise SystemExit("\n".join(problems))
    out = pathlib.Path(args.dir)
    for name, kind, mode, data, _uid, _gid in sorted(members, key=lambda member: member[0]):
        if kind == "dir":
            (out / name).mkdir(parents=True, exist_ok=True)
        else:
            (out / name).write_bytes(data)
            (out / name).chmod(mode)
    return 0


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    b = sub.add_parser("build")
    b.add_argument("--target", required=True, choices=TARGETS)
    b.set_defaults(run=build)
    p = sub.add_parser("package")
    p.add_argument("--binary", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--logo", help=f"the logo to ship as ish-logo.svg (default {DEFAULT_LOGO.relative_to(ROOT)})")
    p.set_defaults(run=package)
    c = sub.add_parser("check")
    c.add_argument("tarball")
    c.set_defaults(run=check)
    u = sub.add_parser("unpack")
    u.add_argument("tarball")
    u.add_argument("dir")
    u.set_defaults(run=unpack)
    args = parser.parse_args(argv)
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
