"""All six SDKs are generated; generated_sdks.verify() proves it (banners, no hand-written code, the operation set of the Rust manifest)."""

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


def test_an_operation_outside_the_manifest_is_reported(tmp_path: Path, monkeypatch) -> None:
    (tmp_path / "ops.go").write_text('package ish\n\nvar x = "a2a.not_an_operation"\n', encoding="utf-8")
    monkeypatch.setitem(generated_sdks.SOURCES, "go", (str(tmp_path), "*.go"))
    problems = generated_sdks.operation_problems()
    assert any("go: spells operation 'a2a.not_an_operation', which is not in the Rust manifest" in problem for problem in problems)
    assert any("go: operation 'a2a.clear' is in the manifest, is not internal and is not spelled by the SDK" in problem for problem in problems)


def test_an_unbannered_generated_file_is_reported(tmp_path: Path, monkeypatch) -> None:
    rogue = generated_sdks.ROOT / "sdks/go/ish/zz_handwritten.go"
    rogue.write_text("package ish\n\nfunc Handwritten() {}\n", encoding="utf-8")
    try:
        problems = generated_sdks.verify()
    finally:
        rogue.unlink()
    assert any("zz_handwritten.go is not generated" in problem for problem in problems)
