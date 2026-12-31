"""Prove a package archive bundles the tested native libraries byte for byte, and no other native library.

    python3 scripts/check_bundled_libraries.py ARCHIVE native/linux-x86_64/libish_core.so=PATH [MEMBER=PATH ...]

ARCHIVE is a wheel (zip) or an npm tarball (.tgz). Each MEMBER is matched against the end of the archive's member names (the
package prefix, `ish/` in a wheel or `package/` in an npm tarball, is not given). Every member must be found exactly once and be
identical to PATH, and the archive must hold no other shared library (.so, .so.N, .dylib, .dll).
"""

from __future__ import annotations

import hashlib
import re
import sys
import tarfile
import zipfile
from pathlib import Path

# A shared library by its name: libx.so, libx.so.3, libx.dylib, x.dll.
NATIVE_LIBRARY = re.compile(r"\.(so(\.\d+)*|dylib|dll)$", re.IGNORECASE)


def archive_members(archive: Path) -> dict[str, bytes]:
    """Every regular file of the archive, by member name."""
    if archive.suffix == ".whl" or zipfile.is_zipfile(archive):
        with zipfile.ZipFile(archive) as package:
            return {name: package.read(name) for name in package.namelist() if not name.endswith("/")}
    with tarfile.open(archive, "r:*") as package:
        members = {}
        for member in package.getmembers():
            if member.isfile():
                handle = package.extractfile(member)
                assert handle is not None
                members[member.name] = handle.read()
        return members


def problems(members: dict[str, bytes], expected: dict[str, bytes]) -> list[str]:
    """What is wrong with the archive's native libraries, given the expected bytes of each member suffix."""
    found: list[str] = []
    matched: set[str] = set()
    for suffix, data in expected.items():
        names = [name for name in members if name == suffix or name.endswith("/" + suffix)]
        if len(names) != 1:
            found.append(f"{suffix}: expected exactly one member, found {sorted(names)}")
            continue
        matched.add(names[0])
        actual = hashlib.sha256(members[names[0]]).hexdigest()
        wanted = hashlib.sha256(data).hexdigest()
        if actual != wanted:
            found.append(f"{names[0]} is not the tested library (sha256 {actual}, tested {wanted})")
    extra = sorted(name for name in members if NATIVE_LIBRARY.search(name) and name not in matched)
    if extra:
        found.append(f"native libraries that were not tested: {extra}")
    return found


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    archive = Path(argv[0])
    expected: dict[str, bytes] = {}
    for pair in argv[1:]:
        member, sep, path = pair.partition("=")
        if not sep or not member or not path:
            print(f"expected MEMBER=PATH, got {pair!r}", file=sys.stderr)
            return 2
        expected[member] = Path(path).read_bytes()
    found = problems(archive_members(archive), expected)
    for problem in found:
        print(f"{archive.name}: {problem}", file=sys.stderr)
    if found:
        return 1
    print(f"{archive.name} bundles the {len(expected)} tested librar{'y' if len(expected) == 1 else 'ies'} byte for byte")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
