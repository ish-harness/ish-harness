"""Rust target: the crate `ish-harness`, emitted from the one SDK description by sdks/generator/emit/rust.py."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import close_tests  # noqa: E402
import codec_tests  # noqa: E402
import redaction_tests  # noqa: E402
import envelope_tests  # noqa: E402
import facade_tests  # noqa: E402
import typing_tests  # noqa: E402
import rust as emitter  # noqa: E402
from spec import ROOT  # noqa: E402

NAME = "rust"
OUT = ROOT / "crates/ish-harness/src"
OWNED_DIRS = ["."]
HAND_WRITTEN: tuple[str, ...] = ()
SOURCE_ROOT = ROOT / "crates/ish-harness"


def rustfmt(text: str) -> str:
    """The output as `cargo fmt` writes it (cargo fmt --check is a repository gate)."""
    done = subprocess.run(["rustfmt", "--edition", "2021", "--emit", "stdout"], input=text, capture_output=True, text=True, cwd=ROOT)
    if done.returncode:
        raise SystemExit(f"rustfmt failed on generated Rust: {done.stderr[:2000]}")
    out = done.stdout
    return out[out.index("// Code generated"):] if "// Code generated" in out else out


def own_home(text: str) -> str:
    """A test program of the crate with a user's folder of its own: after the comments at its head, the module that sets one."""
    lines = text.split("\n")
    head = next(index for index, line in enumerate(lines) if line and not line.startswith(("//", "#![")))
    lines[head:head] = ['#[path = "../../ish-testkit/own_home.rs"]', "mod own_home;", ""]
    return "\n".join(lines)


def render(spec):
    description = build.build()
    files = emitter.render_files(description)
    # The facade construction test runs with the crate's own test command (cargo test).
    files["../tests/generated_facades.rs"] = facade_tests.rust(emitter.Emitter(description), description)
    files["../tests/generated_handles.rs"] = facade_tests.rust_handles(emitter.Emitter(description), description)
    files["../tests/generated_roundtrip.rs"] = facade_tests.rust_roundtrip(description)
    files["../tests/generated_unions.rs"] = facade_tests.rust_unions(description)
    files["../tests/generated_values.rs"] = facade_tests.rust_values()
    files["../tests/generated_typing.rs"] = typing_tests.rust(emitter.Emitter(description), description)
    files["envelope_tests.rs"] = envelope_tests.rust(description)
    files["../tests/generated_codec.rs"] = codec_tests.rust()
    warnings_tests = close_tests.rust_module(description)
    if warnings_tests:
        # Under src/tests, a test root of the crate: a child module of `classes`, whose kept answer is private.
        files["tests/generated_warnings.rs"] = warnings_tests
        files["classes.rs"] += '\n#[cfg(test)]\n#[path = "tests/generated_warnings.rs"]\nmod warnings_tests;\n'
    files["../tests/generated_redaction.rs"] = redaction_tests.rust()
    files = {name: own_home(text) if name.startswith("../tests/") else text for name, text in files.items()}
    return {name: rustfmt(text) for name, text in files.items()}
