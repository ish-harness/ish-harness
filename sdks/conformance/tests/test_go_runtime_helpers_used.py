"""The Go runtime packages hold no dead helper: every exported function they declare is used by the generated SDK (another function of
the runtime, a generated class or the conformance runner). A helper nothing calls is hand-written code that does nothing."""

import re
from pathlib import Path

import pytest

GO = Path(__file__).resolve().parents[2] / "go"
RUNTIME = [GO / "internal" / "core", GO / "internal" / "wire", GO / "internal" / "inner"]
DECLARED = re.compile(r"^func ([A-Z]\w*)\s*[\[(]", re.MULTILINE)


def sources() -> dict[Path, str]:
    return {path: path.read_text(encoding="utf-8") for path in GO.rglob("*.go") if "_test.go" not in path.name}


def unused(texts: dict[Path, str]) -> list[str]:
    found = []
    for path, text in texts.items():
        if path.parent not in RUNTIME:
            continue
        for name in DECLARED.findall(text):
            uses = sum(len(re.findall(rf"\b{name}\b", other)) for other in texts.values())
            if uses <= 1:  # its declaration only
                found.append(f"{path.relative_to(GO)}: {name}")
    return found


def test_every_exported_runtime_function_is_used():
    texts = sources()
    if not any(path.parent in RUNTIME for path in texts):
        pytest.skip("the Go SDK is not generated here")
    assert unused(texts) == []


def test_a_planted_helper_nothing_calls_is_found(tmp_path):
    texts = {GO / "internal" / "core" / "core.go": "package core\n\nfunc Used() {}\n\nfunc DerefOr[T any](value *T, otherwise T) T { return otherwise }\n",
             GO / "ish" / "classes.go": "package ish\n\nfunc run() { core.Used() }\n"}
    assert unused(texts) == ["internal/core/core.go: DerefOr"]
