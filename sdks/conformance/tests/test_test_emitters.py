"""A module sdks/generator/emit/*_tests.py is counted under `tests` in the size budget, so what it writes must be test files only: SDK code written
there would hide from the SDK's own number. Every text such a module hands to another module is marked, and the mark may appear in test files alone."""

from __future__ import annotations

import functools
import importlib
import inspect
import re
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
EMIT = ROOT / "sdks/generator/emit"
sys.path[:0] = [str(ROOT / "sdks/generator"), str(EMIT)]
import check_generated  # noqa: E402

MODULES = sorted(path.stem for path in EMIT.glob("*_tests.py"))
TEST_FILE = {
    "python": re.compile(r"^sdks/python/tests/"),
    "typescript": re.compile(r"^sdks/typescript/test/"),
    "go": re.compile(r"^sdks/go/.*_test\.go$"),
    "csharp": re.compile(r"^sdks/csharp/tests/"),
    "java": re.compile(r"^sdks/java/src/test/"),
    "rust": re.compile(r"^crates/ish-harness/(?:tests/|src/tests/|src/envelope_tests\.rs$)"),
}
# What a test module hands on that is no text of a file: the cases another test module writes out.
CASES = {"typing_tests.plan", "facade_tests.union_cases", "envelope_tests._rows"}


def marked(sdk: str, module: str, value: object) -> object:
    """The text (or the texts of a tuple or a table of files) with the module's mark in a comment, which every formatter keeps (at the end: Rust's drops
    what is before the banner)."""
    if isinstance(value, str):
        return value + (f"\n# emitted by {module}\n" if sdk == "python" else f"/* emitted by {module} */")
    if isinstance(value, tuple):
        return tuple(marked(sdk, module, part) for part in value)
    if isinstance(value, dict):
        return {name: marked(sdk, module, text) for name, text in value.items()}
    assert value is None, f"{module} hands on a {type(value).__name__}"
    return value


def written_by_test_modules(monkeypatch: pytest.MonkeyPatch, sdk: str) -> dict[str, set[str]]:
    """{file the generator writes for the SDK: the test modules whose text is in it}."""

    def watch(module: str, function):
        @functools.wraps(function)
        def call(*args, **kwargs):
            value = function(*args, **kwargs)
            inside = sys._getframe(1).f_globals["__name__"].endswith("_tests")
            return value if inside or f"{module}.{function.__name__}" in CASES else marked(sdk, module, value)

        return call

    for name in MODULES:
        module = importlib.import_module(name)
        for owner in (module, *(c for c in vars(module).values() if inspect.isclass(c) and c.__module__ == name)):
            for attribute, function in list(vars(owner).items()):
                if inspect.isfunction(function) and function.__module__ == name:
                    monkeypatch.setattr(owner, attribute, watch(name, function))
    target = check_generated.generate.TARGETS[sdk]
    abi = check_generated.c_abi.render()
    files = target.render(check_generated.Spec(header_text=abi[check_generated.c_abi.HEADER], ops_text=abi[check_generated.c_abi.MANIFEST]))
    return {(target.OUT / path).resolve().relative_to(ROOT).as_posix(): set(re.findall(r"emitted by (\w+_tests)\b", text)) for path, text in files.items()}


def misplaced(sdk: str, written: dict[str, set[str]]) -> dict[str, set[str]]:
    return {path: modules for path, modules in written.items() if modules and not TEST_FILE[sdk].match(path)}


@pytest.mark.parametrize("sdk", TEST_FILE)
def test_a_module_that_writes_tests_writes_test_files_only(sdk: str, monkeypatch: pytest.MonkeyPatch) -> None:
    written = written_by_test_modules(monkeypatch, sdk)
    assert misplaced(sdk, written) == {}
    assert {"codec_tests", "redaction_tests"} <= set().union(*written.values()), "the marks reach the files"
    assert any(modules == set() and not TEST_FILE[sdk].match(path) for path, modules in written.items())


def test_sdk_code_written_by_a_test_module_is_found(monkeypatch: pytest.MonkeyPatch) -> None:
    import codec_tests
    from targets import go

    render = go.render
    monkeypatch.setattr(go, "render", lambda spec: {**render(spec), "ish/hidden.go": codec_tests.go()})
    assert misplaced("go", written_by_test_modules(monkeypatch, "go")) == {"sdks/go/ish/hidden.go": {"codec_tests"}}


def test_every_test_module_is_known() -> None:
    """A module that no target asks for would write nothing, or be counted for nothing."""
    text = "".join(path.read_text(encoding="utf-8") for path in (*(ROOT / "sdks/generator/targets").glob("*.py"), EMIT / "go.py"))
    assert MODULES and [name for name in MODULES if f"import {name}" not in text and f"from {name}" not in text] == []
