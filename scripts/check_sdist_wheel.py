#!/usr/bin/env python3
"""The wheel built from the library-free source distribution is pure: `py3-none-any`, with no native library in it.

    check_sdist_wheel.py WHEEL

It needs the library named by ISH_NATIVE_LIBRARY (sdks/python/README.md), so a platform tag would claim what it lacks.
"""

from __future__ import annotations

import sys
import zipfile
from pathlib import Path

LIBRARIES = ("libish_core.dylib", "libish_core.so", "ish_core.dll")


def problems(wheel: Path) -> list[str]:
    found = [] if wheel.name.endswith("-py3-none-any.whl") else [f"{wheel.name} is tagged for a platform"]
    with zipfile.ZipFile(wheel) as archive:
        names = archive.namelist()
        found += [f"{wheel.name} holds {name}" for name in names if name.rsplit("/", 1)[-1] in LIBRARIES]
        if "ish/__init__.py" not in names:
            found.append(f"{wheel.name} has no ish/__init__.py")
        metadata = next((name for name in names if name.endswith(".dist-info/WHEEL")), None)
        if metadata is None or "Root-Is-Purelib: true" not in archive.read(metadata).decode():
            found.append(f"{wheel.name} is not marked pure")
    return found


def main(argv: list[str]) -> int:
    if len(argv) != 1:
        raise SystemExit(__doc__)
    found = problems(Path(argv[0]))
    for problem in found:
        print(problem, file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
