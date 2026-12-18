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
import envelope_tests  # noqa: E402
from targets import native_library  # noqa: E402
import native_tests  # noqa: E402
import go as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "go"
OUT = ROOT / "sdks/go"
OWNED_DIRS = ("internal/native", "ish", *(m["dir"] for m in native_library.go_modules()))
HAND_WRITTEN: tuple[str, ...] = ()
COMMITTED = ("README.md",)  # generated, and kept in git: the Go module README shown on GitHub (generate.py --check compares it)
SOURCE_ROOT = ROOT / "sdks/go"


def gofmt(text: str, name: str) -> str:
    """The output as `gofmt` writes it."""
    if not name.endswith(".go"):
        return text
    if shutil.which("gofmt") is None:
        # No Go toolchain on this machine (a CI job for another language): the Go sources are not built here, so they are
        # written unformatted. Every job that builds or checks Go installs Go before generating, so its output is gofmt's.
        return text
    done = subprocess.run(["gofmt"], input=text, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"gofmt failed on generated {name}: {done.stderr[:3000]}")
    return done.stdout


def render(spec):
    description = build.build()
    files = emitter.render_files(description, spec.header_text)
    # The facade construction test runs with the SDK's own test command (go test ./...).
    files["tests/generated_facades_test.go"] = facade_tests.go(description)
    files["tests/generated_values_test.go"] = facade_tests.go_values()
    # Unions decode through unexported functions: the test sits in package ish.
    files["ish/unions_generated_test.go"] = facade_tests.go_unions(description)
    files["ish/numbers_generated_test.go"] = facade_tests.go_numbers()
    files["ish/library_lookup_generated_test.go"] = native_tests.go(description)
    files["ish/envelope_generated_test.go"] = envelope_tests.go(description)
    files["tests/generated_native_extraction_test.go"] = native_tests.go_extraction()
    files["tests/generated_typing_test.go"] = typing_tests.go(emitter.Emitter(description, spec.header_text), description)
    return {name: gofmt(text, name) for name, text in files.items()}
