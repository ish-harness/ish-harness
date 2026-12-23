"""The hand-written ratchet of check_sdk_size_budget.py: the text the SDKs are generated from (the runtime templates and the emitter
modules under sdks/generator/emit) is counted and held to the recorded numbers. A line planted in a template or an emitter fails the
gate, and `--update` never raises a number."""

from __future__ import annotations

import importlib.util
import json
import shutil
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]


@pytest.fixture()
def gate():
    spec = importlib.util.spec_from_file_location("check_sdk_size_budget_ratchet", HERE / "check_sdk_size_budget.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    yield module
    del sys.modules[spec.name]


def _copy_of_emit(gate, tmp_path: Path) -> Path:
    emit = tmp_path / "emit"
    shutil.copytree(HERE.parent / "generator/emit", emit, ignore=shutil.ignore_patterns("__pycache__"))
    return emit


def test_a_line_planted_in_a_template_or_an_emitter_fails_the_gate(gate, tmp_path: Path, capsys, monkeypatch) -> None:
    assert gate.main([]) == 0, "the committed tree is within its recorded numbers"
    capsys.readouterr()
    measured = gate.measure()
    monkeypatch.setattr(gate, "measure", lambda: measured)  # the SDK files do not change below: only the text under emit/ does
    planted = {
        "python/runtime.py.txt": ("python", "templates", "\nPLANTED = 1\n"),
        "typescript/runtime.ts": ("typescript", "templates", "\nexport const planted = 1;\n"),
        "go/core.go.txt": ("go", "templates", "\nvar planted = 1\n"),
        "csharp/Runtime.cs": ("csharp", "templates", "\ninternal static class Planted { }\n"),
        "java/Session.java": ("java", "templates", "\nfinal class Planted { }\n"),
        "rust/runtime.rs": ("rust", "templates", "\nconst PLANTED: u8 = 1;\n"),
        "go_agent.py": ("go", "emitters", "\nPLANTED = 1\n"),
        "client_name.py": ("shared", "emitters", "\nPLANTED = 1\n"),
        "native_tests.py": ("tests", "emitters", "\nPLANTED = 1\n"),
        "go_tests.py": ("tests", "emitters", "\nPLANTED = 1\n"),
    }
    for rel, (owner, kind, line) in planted.items():
        emit = _copy_of_emit(gate, tmp_path / rel.replace("/", "_"))
        with (emit / rel).open("a", encoding="utf-8") as handle:
            handle.write(line)
        monkeypatch.setattr(gate, "EMIT", emit, raising=False)
        assert gate.main([]) == 1, rel
        assert f"{owner}: " in (err := capsys.readouterr().err) and f"hand-written {kind} lines under sdks/generator/emit exceed the recorded" in err, rel


def test_comments_and_blank_lines_are_not_counted_and_every_source_file_is(gate, tmp_path: Path) -> None:
    emit = tmp_path / "emit"
    for rel, text in {
        "python/a.py.txt": '"""doc"""\n# comment\n\nx = 1\n',
        "typescript/a.ts": "// comment\nexport const x = 1;\n",
        "typescript/build.mjs.txt": "const y = 2;\n",
        "typescript/README.md.txt": "words\nwords\n",
        "go/a.go.txt": "package a\n\n// comment\nvar x = 1\n",
        "csharp/A.cs": "/// doc\nclass A { }\n",
        "csharp/A.csproj": "<Project />\n",
        "java/A.java": "/** doc */\nclass A { }\n",
        "java/sub/B.java": "class B { }\n",
        "rust/a.rs": "//! doc\nfn a() {}\n",
        "python_x.py": "# comment\nA = 1\nB = 2\n",
        "python_tests.py": "D = 4\n",
        "any_tests.py": "E = 5\n",
        "common.py": '"""doc"""\nC = 3\n',
    }.items():
        (emit / rel).parent.mkdir(parents=True, exist_ok=True)
        (emit / rel).write_text(text, encoding="utf-8")
    assert gate.hand_written_emit(emit) == {
        "templates": {"python": 1, "typescript": 2, "go": 2, "csharp": 1, "java": 2, "rust": 1},
        "emitters": {"python": 2, "typescript": 0, "go": 0, "csharp": 0, "java": 0, "rust": 0, "shared": 1, "tests": 2},
    }


def test_the_ratchet_refuses_a_higher_count_a_missing_number_and_an_empty_count(gate) -> None:
    current = {"templates": {"go": 10, "rust": 5}, "emitters": {"go": 7, "shared": 3}}
    assert gate.ratchet_failures(current, current) == []
    assert gate.ratchet_failures(current, {"templates": {"go": 12, "rust": 5}, "emitters": {"go": 7, "shared": 3}}) == []
    above = gate.ratchet_failures(current, {"templates": {"go": 9, "rust": 5}, "emitters": {"go": 7, "shared": 2}})
    assert len(above) == 2 and "go: 10 hand-written templates lines" in above[0] and "shared: 3 hand-written emitters lines" in above[1]
    assert any("no hand-written emitters budget recorded" in f for f in gate.ratchet_failures(current, {"templates": current["templates"]}))
    empty = {"templates": {"go": 0, "rust": 5}, "emitters": {"go": 7, "shared": 3}}
    assert any("the budget measures nothing" in f for f in gate.ratchet_failures(empty, current))


def test_update_lowers_a_number_and_never_raises_one(gate, tmp_path: Path, capsys, monkeypatch) -> None:
    # on the committed tree: a number recorded one below the count stays below after --update, and the gate still fails
    document = json.loads(gate.BUDGET.read_text(encoding="utf-8"))
    document["hand_written"]["templates"]["rust"] -= 1
    budget = tmp_path / "sdk_size_budget.json"
    budget.write_text(json.dumps(document), encoding="utf-8")
    monkeypatch.setattr(gate, "BUDGET", budget)
    measured = gate.measure()
    monkeypatch.setattr(gate, "measure", lambda: measured)
    assert gate.main([]) == 1
    assert "rust: " in capsys.readouterr().err
    assert gate.main(["--update"]) == 0
    written = json.loads(budget.read_text(encoding="utf-8"))
    assert written["hand_written"] == document["hand_written"]
    assert written["hand_written_raised"] == document["hand_written_raised"], "the reason of a raised number is kept"
    assert gate.main([]) == 1
    recorded = {"templates": {"go": 9}, "emitters": {"go": 20}}
    assert gate.lowered({"templates": {"go": 10}, "emitters": {"go": 7}}, recorded) == {"templates": {"go": 9}, "emitters": {"go": 7}}
