"""ish-core with the hooks the fault-injection and mutation sweeps need (`ISH_ABI_FAULT_INJECT`, `ISH_ABI_MUTATE`), and the cases
with `library: with_hooks` (`ISH_ABI_CALLBACK_TIMEOUT_MS`).

The hooks are compiled in only with the cargo feature `abi-mutation-hook`. That build goes to a target folder of its own, so it can
never be the library that is packaged or released; `scripts/build_native_library.py check` refuses a library that holds them."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FEATURE = "abi-mutation-hook"
TARGET_DIR = ROOT / "target" / "abi-hooks"
LIBRARY = TARGET_DIR / "release" / (
    "ish_core.dll" if os.name == "nt" else "libish_core.dylib" if sys.platform == "darwin" else "libish_core.so")


def build() -> Path:
    """Builds the library (cargo does nothing when it is up to date) and returns its path."""
    command = ["cargo", "build", "-p", "ish-core", "--release", "--locked", "--features", FEATURE, "--target-dir", str(TARGET_DIR)]
    print("$ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=ROOT, check=True)
    return LIBRARY
