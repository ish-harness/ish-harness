"""Rust conformance runner support: the typed dispatch table (sdks/conformance/rust/src/dispatch.rs)."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import rust as emitter  # noqa: E402
from spec import ROOT  # noqa: E402
from targets.rust import rustfmt  # noqa: E402

NAME = "rust-conformance"
OUT = ROOT / "sdks/conformance/rust/src"
OWNED_DIRS: list[str] = []
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return {"dispatch.rs": rustfmt(emitter.Emitter(build.build()).dispatch_rs())}
