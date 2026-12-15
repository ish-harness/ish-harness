"""Java conformance runner support: the typed dispatch table (sdks/java/conformance/src/io/github/ishharness/Dispatch.java)."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import java as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "java-conformance"
OUT = ROOT / "sdks/java/conformance/src/io/github/ishharness"
OWNED_DIRS: list[str] = []
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return {"Dispatch.java": emitter.dispatch_java(build.build())}
