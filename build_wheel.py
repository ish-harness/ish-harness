#!/usr/bin/env python3
"""Build the current Python wheel into one stable, replace-in-place location."""

from __future__ import annotations

import hashlib
import os
import subprocess
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent
WHEEL_DIR = ROOT / "dist"


def main() -> int:
    WHEEL_DIR.mkdir(parents=True, exist_ok=True)
    environment = dict(os.environ)
    environment["MATURIN_STRIP"] = "true"
    with tempfile.TemporaryDirectory(prefix=".wheel-build-", dir=WHEEL_DIR) as staging:
        subprocess.run(
            ["uv", "build", "--wheel", "--out-dir", staging, "sdks/python"],
            cwd=ROOT,
            env=environment,
            check=True,
        )
        wheels = sorted(Path(staging).glob("*.whl"))
        if len(wheels) != 1:
            raise RuntimeError(f"expected exactly one wheel in staging, found {wheels}")
        wheel = wheels[0].replace(WHEEL_DIR / wheels[0].name)

    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    print(f"Wheel: {wheel.relative_to(ROOT)}")
    print(f"SHA-256: {digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
