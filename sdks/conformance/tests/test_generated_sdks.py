"""The generated Go, C# and Java SDKs are covered by generated_sdks.verify() in place of the hand-written-SDK gates."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "generated_sdks.py"
SPEC = importlib.util.spec_from_file_location("generated_sdks", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
generated_sdks = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = generated_sdks
SPEC.loader.exec_module(generated_sdks)


def test_generated_sdks_pass() -> None:
    assert generated_sdks.verify() == []


def test_a_missing_operation_in_a_generated_table_is_reported(tmp_path: Path, monkeypatch) -> None:
    table = tmp_path / "ops_const_gen.go"
    original = generated_sdks.OP_TABLES["go"].read_text(encoding="utf-8")
    table.write_text(original.replace('"a2a.clear"', '"a2a.not_an_operation"'), encoding="utf-8")
    monkeypatch.setitem(generated_sdks.OP_TABLES, "go", table)
    problems = generated_sdks.verify()
    assert any("go: operation table differs from the Rust manifest" in problem and "a2a.clear" in problem for problem in problems)


def test_an_unbannered_generated_file_is_reported(tmp_path: Path, monkeypatch) -> None:
    rogue = generated_sdks.ROOT / "sdks/go/ish/zz_handwritten.go"
    rogue.write_text("package ish\n\nfunc Handwritten() {}\n", encoding="utf-8")
    try:
        problems = generated_sdks.verify()
    finally:
        rogue.unlink()
    assert any("zz_handwritten.go is not generated" in problem for problem in problems)
