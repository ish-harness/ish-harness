"""Go conformance runner support: the typed dispatch table (sdks/go/cmd/conformance/dispatch_gen.go)."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import go as emitter  # noqa: E402
from spec import ROOT  # noqa: E402
from targets.go import gofmt  # noqa: E402

NAME = "go-conformance"
OUT = ROOT / "sdks/go/cmd/conformance"
OWNED_DIRS: list[str] = []
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return {"dispatch_gen.go": gofmt(emitter.dispatch_go(build.build()), "dispatch_gen.go")}
