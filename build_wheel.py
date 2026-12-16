#!/usr/bin/env python3
"""Build the Python wheel into one stable, replace-in-place location.

The Python SDK is pure Python over the libish_core C ABI (ctypes). The wheel bundles a prebuilt libish_core in
``ish/native/<os>-<arch>/``: this script builds it with ``cargo build -p ish-core --release`` (or takes ``--library PATH``),
copies it into ``sdks/python/src/ish/native/<os>-<arch>/`` (the package-relative path of the generator's one lookup) and runs ``uv build --wheel``.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent
WHEEL_DIR = ROOT / "dist"
SOURCES = ROOT / "sdks/python/src"
NATIVE = SOURCES / "ish" / "native"


def bundled_path() -> Path:
    """Where the package's lookup finds the bundled copy on this machine: the generated kernel's own platform table."""
    sys.path.insert(0, str(SOURCES))
    from ish import _kernel

    relative = _kernel.bundled_relative(_kernel._system(), platform.machine())
    if relative is None:
        raise SystemExit(f"the SDK bundles no library for {sys.platform} {platform.machine()}")
    return SOURCES / "ish" / relative


def built_library() -> Path:
    subprocess.run(["cargo", "build", "-p", "ish-core", "--release", "--locked"], cwd=ROOT, check=True)
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    return target / "release" / bundled_path().name


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", type=Path, help="prebuilt libish_core to bundle (default: build it with cargo)")
    parser.add_argument("--out-dir", type=Path, default=WHEEL_DIR)
    args = parser.parse_args(argv)

    library = (args.library or built_library()).resolve()
    if not library.is_file():
        raise SystemExit(f"libish_core not found: {library}")
    if NATIVE.exists():
        shutil.rmtree(NATIVE)
    destination = bundled_path()
    destination.parent.mkdir(parents=True)
    shutil.copy2(library, destination)

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".wheel-build-", dir=out_dir) as staging:
        subprocess.run(["uv", "build", "--wheel", "--out-dir", staging, "sdks/python"], cwd=ROOT, check=True)
        wheels = sorted(Path(staging).glob("*.whl"))
        if len(wheels) != 1:
            raise RuntimeError(f"expected exactly one wheel in staging, found {wheels}")
        wheel = wheels[0].replace(out_dir / wheels[0].name)

    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    print(f"Wheel: {wheel}")
    print(f"SHA-256: {digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
