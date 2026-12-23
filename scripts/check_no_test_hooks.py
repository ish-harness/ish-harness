"""Refuse a package or release file that carries a library built for tests.

    python3 scripts/check_no_test_hooks.py PATH [PATH ...]

PATH is a file or a folder (read recursively). Archives (wheel, jar, nupkg, zip, tar, tar.gz, tgz, crate) are opened, archives inside
them too. Every native file found, by its content and not by its name (ELF, PE, Mach-O, static archive), must hold none of the names
in build_native_library.TEST_HOOKS, such as ISH_ABI_FAULT_INJECT. Source files may mention them: only native files are searched.

Exit status: 0 no hook, 1 a hook was found, 2 the check proved nothing (a missing PATH, or no native file in any PATH).
"""

from __future__ import annotations

import io
import sys
import tarfile
import zipfile
from collections.abc import Iterator
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from build_native_library import TEST_HOOKS  # noqa: E402

NATIVE_MAGIC = (b"\x7fELF", b"MZ", b"!<arch>\n", b"\xcf\xfa\xed\xfe", b"\xce\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xfe\xed\xfa\xce")
ARCHIVE_SUFFIXES = (".whl", ".jar", ".nupkg", ".zip", ".tar", ".tar.gz", ".tgz", ".crate")


def is_native(data: bytes) -> bool:
    # A Java class starts with the magic of a universal Mach-O file; there the next word is its version (45 or more), here a count.
    if data[:4] == b"\xca\xfe\xba\xbe":
        return int.from_bytes(data[4:8], "big") < 45
    return data.startswith(NATIVE_MAGIC)


def native_files(name: str, data: bytes) -> Iterator[tuple[str, bytes]]:
    """Every native file in `data`, which is a file or an archive, with the path that leads to it."""
    if is_native(data):
        yield name, data
    elif name.lower().endswith(ARCHIVE_SUFFIXES):
        if zipfile.is_zipfile(io.BytesIO(data)):
            with zipfile.ZipFile(io.BytesIO(data)) as package:
                for member in package.namelist():
                    if not member.endswith("/"):
                        yield from native_files(f"{name}!{member}", package.read(member))
        else:
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:*") as package:
                for entry in package:
                    handle = package.extractfile(entry) if entry.isfile() else None
                    if handle is not None:
                        yield from native_files(f"{name}!{entry.name}", handle.read())


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__, file=sys.stderr)
        return 2
    files: list[Path] = []
    for path in map(Path, argv):
        if not path.exists():
            print(f"{path} does not exist", file=sys.stderr)
            return 2
        files += sorted(p for p in path.rglob("*") if p.is_file()) if path.is_dir() else [path]
    checked = 0
    failed = False
    for file in files:
        for name, data in native_files(str(file), file.read_bytes()):
            checked += 1
            held = [hook.decode() for hook in TEST_HOOKS if hook in data]
            if held:
                failed = True
                print(f"{name} was built for tests: it holds {', '.join(held)}", file=sys.stderr)
    if failed:
        return 1
    if not checked:
        print(f"no native file in {', '.join(argv)}: the check would prove nothing", file=sys.stderr)
        return 2
    print(f"{checked} native file(s) in {', '.join(argv)}: none was built for tests")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
