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


def _ensure_python_loader(tmp_path: Path) -> None:
    loader = tmp_path / "sdks/python/src/ish/_loader.py"
    loader.parent.mkdir(parents=True, exist_ok=True)
    if not loader.exists():
        loader.write_text("# placeholder loader for fixture\n", encoding="utf-8")


def _glue_fixture(tmp_path: Path, files: dict[str, str], declared: dict):
    """check_glue pointed at a fake Java tree under tmp_path holding the given files and glue.json entries."""
    check_glue = load("check_glue")
    _ensure_python_loader(tmp_path)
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
    files = {"ffi/Loader.java": "package x;\nclass Loader { void f() { Thread.sleep(1); } }\n"}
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


def _glue_fixture_for(tmp_path: Path, lang: str, ext: str, files: dict[str, str]):
    """check_glue pointed at a fake tree of one language (TypeScript, Rust, ...) under tmp_path, with no declared glue."""
    check_glue = load("check_glue")
    _ensure_python_loader(tmp_path)
    base = tmp_path / "src"
    for rel, text in files.items():
        (base / rel).parent.mkdir(parents=True, exist_ok=True)
        (base / rel).write_text(text, encoding="utf-8")
    manifest = tmp_path / "glue.json"
    manifest.write_text(json.dumps({lang: {}}), encoding="utf-8")
    check_glue.ROOT = tmp_path
    check_glue.MANIFEST = manifest
    check_glue.SOURCES = {lang: (base, (f"*.{ext}",))}
    return check_glue


def test_glue_gate_bans_a_timer_in_every_sdk_language(tmp_path: Path, capsys) -> None:
    planted = {
        "typescript": ("ts", "export function f(): void {\n  setTimeout(() => g(), 5000);\n}\n", "setTimeout"),
        "rust": ("rs", "pub fn f() {\n    std::thread::sleep(std::time::Duration::from_secs(1));\n}\n", "std::thread::sleep"),
    }
    for lang, (ext, text, hit) in planted.items():
        assert _glue_fixture_for(tmp_path, lang, ext, {f"timer.{ext}": text}).main([]) == 1, lang
        assert hit in capsys.readouterr().err, lang


def test_glue_gate_allows_only_the_callers_own_timeout_timer_in_typescript(tmp_path: Path, capsys) -> None:
    waits = (
        "export class Cancellation {\n  wait(timeout?: number): Promise<boolean> {\n    return new Promise<boolean>((resolve) => {\n"
        "      const timer = setTimeout(() => settle(), {delay});\n      const settle = (): void => {\n        clearTimeout(timer);\n"
        "        resolve(true);\n      };\n    });\n  }\n}\n"
    )
    for delay in ("limit.milliseconds",):  # positive: only the delay Rust answered
        assert _glue_fixture_for(tmp_path, "typescript", "ts", {"c.ts": waits.replace("{delay}", delay)}).main([]) == 0, delay
    capsys.readouterr()
    # negative: a fixed delay (even with a comment naming timeout), arithmetic, or the caller's timer outside `wait(timeout)`
    for bad_delay in ("5000", "5000 /* timeout */", "Math.max(0, timeout * 1000)"):
        assert _glue_fixture_for(tmp_path, "typescript", "ts", {"c.ts": waits.replace("{delay}", bad_delay)}).main([]) == 1, bad_delay
        assert "setTimeout" in capsys.readouterr().err
    elsewhere = waits.replace("wait(timeout?: number)", "poll(timeout?: number)").replace("{delay}", "timeout * 1000")
    assert _glue_fixture_for(tmp_path, "typescript", "ts", {"c.ts": elsewhere}).main([]) == 1
    assert "setTimeout" in capsys.readouterr().err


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
    assert "Sink: interface-member void close()" in (tmp_path / "api/java.txt").read_text(encoding="utf-8")
    (src / "Sink.java").write_text(source.replace("  void close();\n", ""), encoding="utf-8")
    capsys.readouterr()
    assert api_lock.main(["--lang", "java"]) == 1
    out = capsys.readouterr().out
    assert "BREAKING (major)" in out and "- Sink: interface-member void close()" in out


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
    _ensure_python_loader(tmp_path)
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


def test_glue_gate_checks_python_kernel_and_go_bridge_c(tmp_path: Path, capsys) -> None:
    check_glue = _python_glue_fixture(tmp_path, "# ok\n", {})
    kernel = tmp_path / check_glue.LOADER_FILES["python"]
    kernel.write_text("import time\ndef f():\n    time.sleep(1)\n", encoding="utf-8")
    assert check_glue.main([]) == 1
    assert "time.sleep" in capsys.readouterr().err
    kernel.write_text("import threading\ndef f():\n    return threading.Lock()\n", encoding="utf-8")
    assert check_glue.main([]) == 0
    capsys.readouterr()
    bridge_dir = tmp_path / "sdks/go/internal/native"
    bridge_dir.mkdir(parents=True, exist_ok=True)
    (bridge_dir / "bridge.c").write_text("void f(void) { sleep(1); }\n", encoding="utf-8")
    check_glue.SOURCES = {"go-c": (bridge_dir, ("bridge.c", "bridge.h"))}
    assert check_glue.main([]) == 1
    assert "sleep(" in capsys.readouterr().err


def test_a_functional_typeddict_contributes_its_keys():
    """`ConditionNot = TypedDict("ConditionNot", {"not": ...})` (a key that is a Python keyword) is a class with its keys, and its
    `__doc__` assignment declares no name."""
    api_lock = load("api_lock")
    lines = api_lock.python_api(Path(__file__).resolve().parents[2] / "python/src/ish/types.py")
    assert "ish.types: class ConditionNot(TypedDict, total=False)" in lines
    assert "ish.types: field ConditionNot.not: Required[Condition]" in lines
    assert "ish.types: name ConditionNot" not in lines


def test_the_python_native_loader_is_a_kernel_module_like_every_other_sdks_loader() -> None:
    """The loader holds the load-once lock (threading) and the ctypes binding: kernel plumbing, as the loader is in the five other SDKs. It is
    counted as kernel (check_generated.KERNEL_FILES) and not scanned as schema-derived code; any other module that uses threading still is."""
    check_glue = load("check_glue")
    assert "_loader.py" in check_glue.PYTHON_HAND_WRITTEN
    root = Path(__file__).resolve().parents[3]
    generated = load("check_generated")
    matched = {p.name for p in root.glob(generated.KERNEL_FILES["python"])}
    assert {"_kernel.py", "_loader.py"} <= matched
    assert "_ops.py" not in matched and "_operations.py" not in matched


def test_rust_lock_declares_an_unexported_handler_enum_as_a_callback(tmp_path: Path) -> None:
    (tmp_path / "lib.rs").write_text("mod handlers;\npub mod types;\n", encoding="utf-8")
    (tmp_path / "types.rs").write_text("pub struct Req {\n    pub handler: Option<ModelHandler>,\n}\n", encoding="utf-8")
    (tmp_path / "handlers.rs").write_text(
        "pub enum ModelHandler {\n    Blocking(Arc<dyn Fn(String) -> Result<Json, Error> + Send + Sync>),\n    Async(Arc<dyn Fn(String) -> Result<Json, Error> + Send + Sync>),\n}\n\n"
        "pub enum Hidden {\n    A,\n    B,\n}\n", encoding="utf-8")
    lock = load("api_lock").rust_api(tmp_path)
    assert "callback ish.ModelHandler = Arc<dyn Fn(String) -> Result<Json, Error> + Send + Sync>" in lock
    assert not any("Hidden" in line for line in lock)  # not a handler, and named by no public declaration: not part of the API
