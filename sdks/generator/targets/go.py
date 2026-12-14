"""Go target: the Go SDK (sdks/go), emitted from the one SDK description by sdks/generator/emit/go.py."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import go as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "go"
OUT = ROOT / "sdks/go"
OWNED_DIRS = ("native", "ish")
HAND_WRITTEN: tuple[str, ...] = ()
SOURCE_ROOT = ROOT / "sdks/go"


def gofmt(text: str, name: str) -> str:
    """The output as `gofmt` writes it."""
    if not name.endswith(".go"):
        return text
    done = subprocess.run(["gofmt"], input=text, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"gofmt failed on generated {name}: {done.stderr[:3000]}")
    return done.stdout


def render(spec):
    files = emitter.render_files(build.build(), spec.header_text)
    return {name: gofmt(text, name) for name, text in files.items()}
