"""The glue gate and the API lock for the generated Go, C#, Java and Python SDKs."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

GEN = Path(__file__).resolve().parents[2] / "generator"


def load(name: str):
    spec = importlib.util.spec_from_file_location(name, GEN / f"{name}.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def test_glue_gate_passes() -> None:
    assert load("check_glue").main([]) == 0


def test_api_lock_matches() -> None:
    assert load("api_lock").main([]) == 0


def test_api_lock_flags_removed_and_added_declarations(tmp_path: Path, capsys) -> None:
    api_lock = load("api_lock")
    current = api_lock.extract("go")
    (tmp_path / "go.txt").write_text("\n".join(current[1:] + ["func ish.Gone()"]) + "\n", encoding="utf-8")
    api_lock.LOCK_DIR = tmp_path
    assert api_lock.main(["--lang", "go"]) == 1
    out = capsys.readouterr().out
    assert "BREAKING (major)" in out and "- func ish.Gone()" in out and f"+ {current[0]}" in out


def _glue_fixture(tmp_path: Path, files: dict[str, str], declared: dict):
    """check_glue pointed at a fake Java tree under tmp_path holding the given files and glue.json entries."""
    check_glue = load("check_glue")
    base = tmp_path / "sdks/java/src/main/java/io/github/ishharness"
    for rel, text in files.items():
        (base / rel).parent.mkdir(parents=True, exist_ok=True)
        (base / rel).write_text(text, encoding="utf-8")
    manifest = tmp_path / "glue.json"
    prefix = "sdks/java/src/main/java/io/github/ishharness/"
    manifest.write_text(json.dumps({"java": {prefix + rel: entry for rel, entry in declared.items()}}), encoding="utf-8")
    check_glue.ROOT = tmp_path
    check_glue.MANIFEST = manifest
    check_glue.SOURCES = {"java": (base, ("**/*.java",))}
    return check_glue


def test_glue_gate_scans_java_subpackages(tmp_path: Path, capsys) -> None:
    files = {"ffi/Loader.java": "package x;\nimport java.nio.file.Path;\nclass Loader {}\n"}
    assert _glue_fixture(tmp_path, files, {}).main([]) == 1
    assert "schema-derived file sdks/java/src/main/java/io/github/ishharness/ffi/Loader.java" in capsys.readouterr().err
    declared = {"ffi/Loader.java": {"purpose": "library loader", "budget": 10}}
    assert _glue_fixture(tmp_path, files, declared).main([]) == 0


def test_glue_gate_always_banned_applies_to_declared_glue(tmp_path: Path, capsys) -> None:
    planted = {
        "retry/backoff loop": "for (int attempt = 0; attempt < 3; attempt++) { call(); }",
        "regular expression": 'boolean ok = name.matches("[a-z]+");',
        "path traversal or normalisation": "Object p = root.resolve(name).normalize();",
    }
    for what, line in planted.items():
        files = {"ffi/Glue.java": f"package x;\nclass Glue {{\n  void f() {{\n    {line}\n  }}\n}}\n"}
        gate = _glue_fixture(tmp_path, files, {"ffi/Glue.java": {"purpose": "declared glue", "budget": 100}})
        assert gate.main([]) == 1, what
        assert what in capsys.readouterr().err


def test_glue_gate_status_decisions_only_in_the_http_adapter(tmp_path: Path, capsys) -> None:
    files = {"Server.java": "package x;\nclass Server {\n  int f(int status) {\n    if (status == 404) return 1;\n    return 0;\n  }\n}\n"}
    assert _glue_fixture(tmp_path, files, {"Server.java": {"purpose": "glue", "budget": 100}}).main([]) == 1
    assert "outside an HTTP adapter" in capsys.readouterr().err
    adapter = {"Server.java": {"purpose": "adapter", "budget": 100, "http_adapter": True}}
    assert _glue_fixture(tmp_path, files, adapter).main([]) == 0


def test_api_lock_removing_an_interface_method_is_breaking(tmp_path: Path, capsys) -> None:
    api_lock = load("api_lock")
    src = tmp_path / "src"
    src.mkdir()
    source = "package x;\npublic interface Sink {\n  void frame(String data);\n  void close();\n}\n"
    (src / "Sink.java").write_text(source, encoding="utf-8")
    api_lock.ROOT = tmp_path
    api_lock.SOURCES = {"java": [src]}
    api_lock.LOCK_DIR = tmp_path / "api"
    assert api_lock.main(["--update", "--lang", "java"]) == 0
    assert "Sink: interface-member Sink: void close()" in (tmp_path / "api/java.txt").read_text(encoding="utf-8")
    (src / "Sink.java").write_text(source.replace("  void close();\n", ""), encoding="utf-8")
    capsys.readouterr()
    assert api_lock.main(["--lang", "java"]) == 1
    out = capsys.readouterr().out
    assert "BREAKING (major)" in out and "- Sink: interface-member Sink: void close()" in out


def test_java_record_component_addition_is_additive_and_removal_breaking() -> None:
    api_lock = load("api_lock")
    before = api_lock.expand_record("X: public record Req( String a, Map<String, Object> b )")
    after = api_lock.expand_record("X: public record Req( String a, Map<String, Object> b, Long c )")
    assert set(before) < set(after)
    assert "X: record-component Req: Map<String, Object> b" in before
    assert not set(api_lock.expand_record("X: public record Req( String a )")) >= set(before)


def _python_glue_fixture(tmp_path: Path, text: str, declared: dict):
    """check_glue pointed at a fake generated Python module under tmp_path."""
    check_glue = load("check_glue")
    base = tmp_path / check_glue.PYTHON
    base.mkdir(parents=True, exist_ok=True)
    (base / "mod.py").write_text(text, encoding="utf-8")
    manifest = tmp_path / "glue.json"
    manifest.write_text(json.dumps({"python": {f"{check_glue.PYTHON}/{rel}": e for rel, e in declared.items()}}),
                        encoding="utf-8")
    check_glue.ROOT = tmp_path
    check_glue.MANIFEST = manifest
    check_glue.SOURCES = {}
    return check_glue


def test_glue_gate_python_derived_code_may_not_do_io_and_glue_must_be_declared(tmp_path: Path, capsys) -> None:
    banner = "# Code generated by sdks/generator/generate.py; DO NOT EDIT.\n"
    derived = banner + "import threading\n\ndef f():\n    threading.Thread(target=print).start()\n"
    assert _python_glue_fixture(tmp_path, derived, {}).main([]) == 1
    assert "schema-derived code in" in capsys.readouterr().err
    glued = banner + "# glue:begin f\ndef f():\n    return 1\n# glue:end\n"
    assert _python_glue_fixture(tmp_path, glued, {}).main([]) == 1
    assert "but no glue.json entry" in capsys.readouterr().err
    assert _python_glue_fixture(tmp_path, glued, {"mod.py": {"purpose": "glue", "budget": 2}}).main([]) == 0


def test_glue_gate_python_always_banned_applies_to_declared_glue(tmp_path: Path, capsys) -> None:
    banner = "# Code generated by sdks/generator/generate.py; DO NOT EDIT.\n"
    text = banner + "# glue:begin f\nimport re\ndef f(name):\n    return re.match('[a-z]+', name)\n# glue:end\n"
    assert _python_glue_fixture(tmp_path, text, {"mod.py": {"purpose": "glue", "budget": 100}}).main([]) == 1
    assert "regular expression" in capsys.readouterr().err
