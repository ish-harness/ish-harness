#!/usr/bin/env python3
"""Package and check the static `ish` release tarball of one Linux target.

    package_ish_release.py package --binary PATH --target x86_64-unknown-linux-musl --version 0.2.1 --out DIR [--logo PATH]
    package_ish_release.py check TARBALL

`package` writes `ish-<version>-<target>.tar.gz` (the `ish` binary and LICENSE, reproducible: sorted members, zero
timestamps and owners), its `.sha256` file and, with --logo, a copy of the logo as `ish-logo.<ext>`. Packaging refuses a
binary that is not a static ELF for the target's architecture.

`check` re-verifies a tarball: its sha256 file matches, it holds an `ish` ELF of the architecture its name states, and
`readelf -d` lists no NEEDED entries (static). Exit status 0 when all hold, 1 otherwise.
"""
import argparse
import gzip
import hashlib
import io
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

ARCH_OF_TARGET = {
    "x86_64-unknown-linux-musl": ("x86-64", "x86_64"),
    "aarch64-unknown-linux-musl": ("ARM aarch64", "aarch64"),
}
ROOT = pathlib.Path(__file__).resolve().parents[1]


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
    expected = {"x86_64": 62, "aarch64": 183}[ARCH_OF_TARGET[target][1]]
    if machine != expected:
        problems.append(f"{binary}: ELF machine {machine}, expected {expected} for {target}")
    readelf = shutil.which("readelf") or shutil.which("llvm-readelf")
    if readelf is None:
        problems.append("readelf not found: cannot check that the binary is static")
    else:
        done = subprocess.run([readelf, "-d", str(binary)], capture_output=True, text=True)
        needed = [line for line in done.stdout.splitlines() if "NEEDED" in line]
        if needed:
            problems.append(f"{binary} is dynamically linked: {' '.join(n.strip() for n in needed)}")
    return problems


def package(args):
    if args.target not in ARCH_OF_TARGET:
        raise SystemExit(f"unsupported target {args.target}; choose one of {', '.join(ARCH_OF_TARGET)}")
    if not re.fullmatch(r"\d+\.\d+\.\d+", args.version):
        raise SystemExit(f"--version must be an exact release version like 0.2.1, got {args.version}")
    problems = elf_problems(args.binary, args.target)
    if problems:
        raise SystemExit("\n".join(problems))
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    name = f"ish-{args.version}-{args.target}.tar.gz"
    tarball = out / name
    members = [("ish", pathlib.Path(args.binary), 0o755), ("LICENSE", ROOT / "LICENSE", 0o644)]
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as archive:
        for member, source, mode in sorted(members):
            info = tarfile.TarInfo(member)
            info.size = source.stat().st_size
            info.mode = mode
            info.mtime = 0
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            with open(source, "rb") as handle:
                archive.addfile(info, handle)
    with open(tarball, "wb") as handle:
        with gzip.GzipFile(filename="", mode="wb", fileobj=handle, mtime=0) as gz:
            gz.write(raw.getvalue())
    digest = sha256_of(tarball)
    (out / f"{name}.sha256").write_text(f"{digest}  {name}\n")
    if args.logo:
        shutil.copyfile(args.logo, out / f"ish-logo{pathlib.Path(args.logo).suffix}")
    print(f"{tarball} sha256 {digest}")
    return 0


def check(args):
    tarball = pathlib.Path(args.tarball)
    match = re.fullmatch(r"ish-(\d+\.\d+\.\d+)-(.+)\.tar\.gz", tarball.name)
    if not match or match.group(2) not in ARCH_OF_TARGET:
        print(f"unexpected tarball name {tarball.name}", file=sys.stderr)
        return 1
    problems = []
    sha_file = tarball.with_name(tarball.name + ".sha256")
    if not sha_file.exists():
        problems.append(f"{sha_file} is missing")
    elif sha_file.read_text().split()[0] != sha256_of(tarball):
        problems.append("sha256 does not match the published one")
    with tempfile.TemporaryDirectory() as scratch:
        with tarfile.open(tarball) as archive:
            names = archive.getnames()
            if "ish" not in names:
                problems.append("no `ish` member")
            else:
                archive.extract("ish", scratch, filter="data")
                problems += elf_problems(pathlib.Path(scratch) / "ish", match.group(2))
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"{tarball.name}: sha256 matches, ELF for {match.group(2)}, static")
    return 1 if problems else 0


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("package")
    p.add_argument("--binary", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--logo")
    p.set_defaults(run=package)
    c = sub.add_parser("check")
    c.add_argument("tarball")
    c.set_defaults(run=check)
    args = parser.parse_args(argv)
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
