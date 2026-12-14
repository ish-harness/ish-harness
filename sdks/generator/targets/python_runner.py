"""Python conformance runner support: the typed dispatch table (sdks/conformance/runners/python_dispatch.py)."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import python_sdk as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "python-conformance"
OUT = ROOT / "sdks/conformance/runners"
OWNED_DIRS: list[str] = []
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return {"python_dispatch.py": emitter.dispatch_py(build.build())}
