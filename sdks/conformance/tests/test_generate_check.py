"""`generate.py --check` fails when a generated file on disk no longer matches what the emitter writes now, for every target (Rust included)."""

from __future__ import annotations

import sys
import types
from pathlib import Path

GEN = Path(__file__).resolve().parents[2] / "generator"
sys.path.insert(0, str(GEN))

import generate  # noqa: E402


def target(out: Path, files: dict[str, str]) -> types.SimpleNamespace:
    return types.SimpleNamespace(NAME="rust", OUT=out, OWNED_DIRS=("src",), COMMITTED=(), render=lambda spec: files)


def test_a_changed_emitter_makes_check_fail_and_the_regenerated_tree_passes(tmp_path, monkeypatch):
    monkeypatch.setattr(generate, "ROOT", tmp_path)
    out = tmp_path / "crate"
    (out / "src").mkdir(parents=True)
    old = {"src/classes.rs": "fn register_entry() {}\n"}
    assert generate.run_target(target(out, old), None, False) == 0  # generated
    assert generate.run_target(target(out, old), None, True) == 0, "an unchanged emitter matches"
    changed = {"src/classes.rs": "fn register_entry() { /* input_schema */ }\n"}
    assert generate.run_target(target(out, changed), None, True) == 1, "the emitter now writes something else: the tree is stale"
    assert (out / "src/classes.rs").read_text() == old["src/classes.rs"], "--check writes nothing"
    assert generate.run_target(target(out, changed), None, False) == 0
    assert generate.run_target(target(out, changed), None, True) == 0


def test_a_generated_file_that_does_not_exist_yet_is_not_stale(tmp_path, monkeypatch):
    monkeypatch.setattr(generate, "ROOT", tmp_path)
    out = tmp_path / "crate"
    (out / "src").mkdir(parents=True)
    assert generate.run_target(target(out, {"src/classes.rs": "x\n"}), None, True) == 0
