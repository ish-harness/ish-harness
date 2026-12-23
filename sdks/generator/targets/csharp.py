"""C# target: the whole SDK (sdks/csharp), emitted from the one SDK description by sdks/generator/emit/csharp.py."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import csharp_tests  # noqa: E402
import typing_tests  # noqa: E402
import close_tests  # noqa: E402
import codec_tests  # noqa: E402
import redaction_tests  # noqa: E402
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
    e = emitter.Emitter(description)
    # The tests run with the SDK's own test command (dotnet run --project tests).
    files["tests/GeneratedFacadeTests.g.cs"] = csharp_tests.facades(e)
    files["tests/GeneratedUnionTests.g.cs"] = csharp_tests.unions(e, description)
    files["tests/GeneratedLibraryLookupTests.g.cs"] = csharp_tests.with_usings(native_tests.csharp(description))
    files["tests/GeneratedEnvelopeTests.g.cs"] = csharp_tests.with_usings(envelope_tests.csharp(description))
    files["tests/GeneratedCodecTests.g.cs"] = csharp_tests.with_usings(codec_tests.csharp())
    files.update({"tests/GeneratedWarningsTests.g.cs": text for text in [close_tests.csharp(description)] if text})
    files["tests/GeneratedRedactionTests.g.cs"] = csharp_tests.with_usings(redaction_tests.csharp())
    files["tests/GeneratedTypingTests.g.cs"] = csharp_tests.with_usings(typing_tests.csharp(description))
    return files
