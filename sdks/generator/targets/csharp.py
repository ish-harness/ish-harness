"""C# target: the whole SDK (sdks/csharp), emitted from the one SDK description by sdks/generator/emit/csharp.py."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import csharp as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "csharp"
OUT = ROOT / "sdks/csharp"
OWNED_DIRS = ["ish", "native"]  # every file here must be generated
HAND_WRITTEN: tuple[str, ...] = ()
SOURCE_ROOT = ROOT / "sdks/csharp"


def render(spec):
    # conformance/Dispatch.g.cs sits next to the hand-written conformance runner; only ish/ and native/ are wholly generated.
    return emitter.render_files(build.build(), spec.header_text)
