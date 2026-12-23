#!/usr/bin/env python3
"""Package and check the static `ish` release tarball of one Linux target.

    package_ish_release.py package --binary PATH --target x86_64-unknown-linux-musl --version 0.2.1 --out DIR [--logo PATH]
    package_ish_release.py check TARBALL

`package` writes `ish-<version>-<target>.tar.gz` and its `.sha256` file (`<digest>  <name>`, as `sha256sum` writes it).
The tarball holds one top folder named like the tarball without `.tar.gz`, and in it exactly the `ish` binary (0755),
LICENSE and ish-logo.svg (0644):

    ish-<version>-<target>/
    ish-<version>-<target>/LICENSE
    ish-<version>-<target>/ish
    ish-<version>-<target>/ish-logo.svg

It is reproducible: ustar format, sorted members, owner and group 0 with no names, every time set to SOURCE_DATE_EPOCH
(0 when unset), and a gzip header with no name and no time. Packaging refuses a binary that is not a static ELF for the
target's architecture.

`check` re-verifies a tarball: its sha256 file names it and matches, it has exactly the layout above with regular files,
and its `ish` is an ELF of the architecture its name states with no NEEDED entries in `readelf -d` (static). Exit
status 0 when all hold, 1 otherwise.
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
DEFAULT_LOGO = ROOT / "docs/assets/ish-logo.svg"
# Member (inside the top folder) -> mode. The top folder itself is 0755.
FILES = {"LICENSE": 0o644, "ish": 0o755, "ish-logo.svg": 0o644}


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


def package(args):
    if args.target not in ARCH_OF_TARGET:
        raise SystemExit(f"unsupported target {args.target}; choose one of {', '.join(ARCH_OF_TARGET)}")
    if not re.fullmatch(r"\d+\.\d+\.\d+", args.version):
        raise SystemExit(f"--version must be an exact release version like 0.2.1, got {args.version}")
    logo = pathlib.Path(args.logo) if args.logo else DEFAULT_LOGO
    if logo.suffix != ".svg":
        raise SystemExit(f"--logo must be an .svg file, got {logo}")
    problems = elf_problems(args.binary, args.target)
    if problems:
        raise SystemExit("\n".join(problems))
    sources = {"LICENSE": ROOT / "LICENSE", "ish": pathlib.Path(args.binary), "ish-logo.svg": logo}
    for source in sources.values():
        if not source.is_file():
            raise SystemExit(f"{source} is not a file")
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    top = f"ish-{args.version}-{args.target}"
    name = f"{top}.tar.gz"
    tarball = out / name
    mtime = fixed_time()
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        archive.addfile(tar_info(top, 0o755, mtime, kind=tarfile.DIRTYPE))
        for member in sorted(FILES):
            source = sources[member]
            info = tar_info(f"{top}/{member}", FILES[member], mtime, size=source.stat().st_size)
            with open(source, "rb") as handle:
                archive.addfile(info, handle)
    with open(tarball, "wb") as handle:
        with gzip.GzipFile(filename="", mode="wb", fileobj=handle, mtime=0) as gz:
            gz.write(raw.getvalue())
    digest = sha256_of(tarball)
    (out / f"{name}.sha256").write_text(f"{digest}  {name}\n")
    print(f"{tarball} sha256 {digest}")
    return 0


def layout_problems(archive, top):
    """Problems with the members of `archive` against the released layout (empty list: fine)."""
    problems = []
    members = archive.getmembers()
    names = [member.name for member in members]
    expected = [top] + [f"{top}/{member}" for member in sorted(FILES)]
    if sorted(names) != expected:
        problems.append(f"members are {sorted(names)}, expected {expected}")
    for member in members:
        if member.uid != 0 or member.gid != 0:
            problems.append(f"{member.name} is owned by {member.uid}:{member.gid}, expected 0:0")
        if member.name == top:
            if not member.isdir():
                problems.append(f"{top} is not a directory")
        elif member.name.startswith(f"{top}/") and member.name[len(top) + 1 :] in FILES:
            want = FILES[member.name[len(top) + 1 :]]
            if not member.isreg():
                problems.append(f"{member.name} is not a regular file")
            elif member.mode & 0o7777 != want:
                problems.append(f"{member.name} has mode {member.mode:o}, expected {want:o}")
    return problems


def check(args):
    tarball = pathlib.Path(args.tarball)
    match = re.fullmatch(r"(ish-(\d+\.\d+\.\d+)-(.+))\.tar\.gz", tarball.name)
    if not match or match.group(3) not in ARCH_OF_TARGET:
        print(f"unexpected tarball name {tarball.name}", file=sys.stderr)
        return 1
    top, target = match.group(1), match.group(3)
    problems = []
    sha_file = tarball.with_name(tarball.name + ".sha256")
    if not sha_file.exists():
        problems.append(f"{sha_file} is missing")
    else:
        fields = sha_file.read_text().split()
        if fields != [sha256_of(tarball), tarball.name]:
            problems.append(f"{sha_file.name} does not hold `<sha256>  {tarball.name}` for this tarball")
    try:
        with tempfile.TemporaryDirectory() as scratch, tarfile.open(tarball, "r:gz") as archive:
            layout = layout_problems(archive, top)
            problems += layout
            if not layout:
                archive.extract(f"{top}/ish", scratch, filter="data")
                problems += elf_problems(pathlib.Path(scratch) / top / "ish", target)
    except (OSError, tarfile.TarError) as error:
        problems.append(f"cannot read {tarball.name}: {error}")
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"{tarball.name}: sha256 matches, layout {top}/{{{','.join(sorted(FILES))}}}, ELF for {target}, static")
    return 1 if problems else 0


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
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
    args = parser.parse_args(argv)
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
