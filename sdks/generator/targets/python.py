"""Python target: the package `ish` (sdks/python/src/ish), emitted from the one SDK description by sdks/generator/emit/python.py."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import python_sdk as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "python"
OUT = ROOT / "sdks/python/src/ish"
OWNED_DIRS = ["."]
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return emitter.render_files(build.build())
