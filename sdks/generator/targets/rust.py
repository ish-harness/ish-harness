"""Rust target: the crate `ish-harness`, emitted from the one SDK description by sdks/generator/emit/rust.py."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import rust as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "rust"
OUT = ROOT / "crates/ish-harness/src"
OWNED_DIRS = ["."]
HAND_WRITTEN: tuple[str, ...] = ()
SOURCE_ROOT = ROOT / "crates/ish-harness"


def rustfmt(text: str) -> str:
    """The output as `cargo fmt` writes it (cargo fmt --check is a repository gate)."""
    done = subprocess.run(["rustfmt", "--edition", "2021", "--emit", "stdout"], input=text, capture_output=True, text=True, cwd=ROOT)
    if done.returncode:
        raise SystemExit(f"rustfmt failed on generated Rust: {done.stderr[:2000]}")
    out = done.stdout
    return out[out.index("// Code generated"):] if "// Code generated" in out else out


def render(spec):
    return {name: rustfmt(text) for name, text in emitter.render_files(build.build()).items()}
