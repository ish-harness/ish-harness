"""TypeScript target: the whole SDK (sdks/typescript: src/*.ts, package.json, tsconfig.json), emitted from the one SDK
description by sdks/generator/emit/typescript.py. Nothing in src/ is written by hand."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import typescript as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "typescript"
OUT = ROOT / "sdks/typescript"
OWNED_DIRS = ["src"]
HAND_WRITTEN: tuple[str, ...] = ()


def render(spec):
    return emitter.render_files(build.build(), spec.header_text)
