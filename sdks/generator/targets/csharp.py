"""C# target: the whole SDK (sdks/csharp), emitted from the one SDK description by sdks/generator/emit/csharp.py."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import facade_tests  # noqa: E402
import typing_tests  # noqa: E402
import envelope_tests  # noqa: E402
import native_tests  # noqa: E402
import csharp as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "csharp"
OUT = ROOT / "sdks/csharp"
OWNED_DIRS = ["ish", "native"]  # every file here must be generated
HAND_WRITTEN: tuple[str, ...] = ()
SOURCE_ROOT = ROOT / "sdks/csharp"


def render(spec):
    # conformance/Dispatch.g.cs sits next to the hand-written conformance runner; only ish/ and native/ are wholly generated.
    description = build.build()
    files = emitter.render_files(description, spec.header_text)
    # The facade construction test runs with the SDK's own test command (dotnet run --project tests).
    files["tests/GeneratedFacadeTests.g.cs"] = facade_tests.csharp(description)
    files["tests/GeneratedUnionTests.g.cs"] = facade_tests.csharp_unions(description)
    files["tests/GeneratedValueTests.g.cs"] = facade_tests.csharp_values()
    files["tests/GeneratedLibraryLookupTests.g.cs"] = native_tests.csharp(description)
    files["tests/GeneratedEnvelopeTests.g.cs"] = envelope_tests.csharp(description)
    files["tests/GeneratedTypingTests.g.cs"] = typing_tests.csharp(description)
    return files
