"""Go target: the Go SDK (sdks/go), emitted from the one SDK description by sdks/generator/emit/go.py."""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import facade_tests  # noqa: E402
import typing_tests  # noqa: E402
import close_tests  # noqa: E402
import codec_tests  # noqa: E402
import redaction_tests  # noqa: E402
import envelope_tests  # noqa: E402
from targets import native_library  # noqa: E402
import native_tests  # noqa: E402
import go as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "go"
OUT = ROOT / "sdks/go"
OWNED_DIRS = ("internal/native", "internal/wire", "internal/core", "internal/inner", "ish", *(m["dir"] for m in native_library.go_modules()))
HAND_WRITTEN: tuple[str, ...] = ()
COMMITTED = ("README.md",)  # generated, and kept in git: the Go module README shown on GitHub (generate.py --check compares it)
SOURCE_ROOT = ROOT / "sdks/go"


def gofmt(text: str, name: str) -> str:
    """The output as `gofmt` writes it."""
    if not name.endswith(".go"):
        return text
    if shutil.which("gofmt") is None:
        # The Go sources are written exactly as gofmt writes them, so the same inputs always give the same bytes. A machine without Go cannot
        # produce them: say so instead of writing unformatted sources. Generating the other targets does not need Go (generate.py --skip-target go
        # --skip-target go-conformance).
        raise SystemExit(f"cannot format generated {name}: gofmt is not on PATH. Install Go to generate the Go targets, "
                         "or leave them out with `generate.py --skip-target go --skip-target go-conformance`.")
    done = subprocess.run(["gofmt"], input=text, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"gofmt failed on generated {name}: {done.stderr[:3000]}")
    return done.stdout


def generated_tests(description: dict, header_text: str) -> dict[str, str]:
    """The tests generated beside the SDK, run by its own test command (go test ./...). A test of an unexported name sits in that package
    (unions decode through ish/types' unexported decoders); the rest use the public packages and the internal layer as tests of the module."""
    return {
        "tests/generated_facades_test.go": facade_tests.go(description),
        "tests/generated_values_test.go": facade_tests.go_values(),
        "ish/types/unions_generated_test.go": facade_tests.go_unions(description),
        "ish/numbers_generated_test.go": facade_tests.go_numbers(),
        "tests/generated_library_lookup_test.go": native_tests.go(description),
        "ish/envelope_generated_test.go": envelope_tests.go(description),
        "tests/generated_codec_test.go": codec_tests.go(),
        "internal/wire/members_generated_test.go": codec_tests.go_members(),
        **{"ish/generated_warnings_test.go": text for text in [close_tests.go(description)] if text},
        **{"tests/generated_warnings_test.go": text for text in [close_tests.go_fleet(description)] if text},
        "tests/generated_redaction_test.go": redaction_tests.go(),
        "tests/generated_native_extraction_test.go": native_tests.go_extraction(),
        "tests/generated_typing_test.go": typing_tests.go(emitter.Emitter(description, header_text), description),
    }


def render(spec):
    description = build.build()
    files = emitter.render_files(description, spec.header_text)
    files.update(generated_tests(description, spec.header_text))
    return {name: gofmt(text, name) for name, text in files.items()}
