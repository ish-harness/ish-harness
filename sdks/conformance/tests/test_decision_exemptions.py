"""What the decision gate sets aside is read from the construct, never from a word that happens to stand on the line.

Two exemptions of sdks/generator/check_template_decisions.py were by word: a line that mentioned `err`, `error`, `handle`, `token` or
`status` was no VALIDATE finding, and a line that mentioned `extra` was no DEFAULT finding. A validation of any value passed beside
such a word. Now a test is excused only when its own operand is the native status, pointer or error value, and no word excuses a
default (test_template_decisions.py holds the `extra` cases beside the other DEFAULT ones)."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

GENERATOR = Path(__file__).resolve().parents[2] / "generator"
SPEC = importlib.util.spec_from_file_location("check_template_decisions_exemptions", GENERATOR / "check_template_decisions.py")
gate = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = gate
SPEC.loader.exec_module(gate)


def validations(lang: str, source: str) -> set[int]:
    return {f.line for f in gate.scan_code(lang, source, "template") if f.rule == "VALIDATE"}


# a value that crosses the boundary is probed on a line that also names an error, a token, a handle or a status
BESIDE_A_NATIVE_WORD = [
    ("python", 2, "def relay(value, token):\n    if isinstance(value, str) and not token.cancelled:\n        send(value)\n"),
    ("python", 2, "def relay(request, handle):\n    if request.name == \"\" and handle:\n        send(handle)\n"),
    ("typescript", 2, "function relay(value: unknown, error: unknown): void {\n  if (typeof value === \"string\") report(value, error);\n}\n"),
    ("typescript", 2, "function relay(items: unknown, status: number): void {\n  if (Array.isArray(items)) report(items, status);\n}\n"),
    ("go", 4, "package ish\n\nfunc relay(value any, err error) {\n\tif text, ok := value.(string); ok && err == nil {\n\t\treport(text)\n\t}\n}\n"),
    ("csharp", 3, "class Calls {\n  void Relay(object value, Exception error) {\n    if (value is string) Report(value, error);\n  }\n}\n"),
    ("java", 3, "class Calls {\n  void relay(Object value, Throwable error) {\n    if (value instanceof String) report(value, error);\n  }\n}\n"),
    ("rust", 2, "fn relay(value: &Json, status: i32) {\n    if value.is_string() { report(value, status); }\n}\n"),
    # a member of another object, and a bare parameter, are the caller's whatever they are called
    ("typescript", 2, "function relay(session: Session, value: Json): void {\n  if (typeof session.status === \"number\") send(value);\n}\n"),
    ("go", 4, "package ish\n\nfunc relay(handle string, value any) {\n\tif handle == \"\" {\n\t\tsend(value)\n\t}\n}\n"),
]


@pytest.mark.parametrize("lang,line,source", BESIDE_A_NATIVE_WORD, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(BESIDE_A_NATIVE_WORD)])
def test_a_validation_beside_a_native_word_is_a_finding(lang: str, line: int, source: str) -> None:
    assert line in validations(lang, source), f"the probed value is not the native one ({lang}):\n{source}"


# the probed operand IS the native status, pointer or error value
OF_THE_NATIVE_VALUE = [
    ("python", "def relay(error, value):\n    if isinstance(error, IshError):\n        send(value)\n"),
    ("typescript", "const messageOf = (error: unknown): string => (error instanceof Error ? error.message : String(error));\n"),
    ("csharp", "class Calls {\n  void Relay(object error, object value) {\n    if (error is string) Send(value);\n  }\n}\n"),
    ("java", "class Calls {\n  void relay(Throwable error, Object value) {\n    if (error.getCause() instanceof Error) send(value);\n  }\n}\n"),
    ("rust", "fn relay(err: &str, value: &Json) {\n    if err.is_empty() { send(value); }\n}\n"),
]


@pytest.mark.parametrize("lang,source", OF_THE_NATIVE_VALUE, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(OF_THE_NATIVE_VALUE)])
def test_a_test_of_the_native_value_itself_is_no_validation(lang: str, source: str) -> None:
    assert validations(lang, source) == set(), f"the probed value is the native one ({lang}):\n{source}"


def test_the_operand_is_what_the_test_probes() -> None:
    import re

    def operand(code: str, pattern: str) -> str:
        return gate.tested_operand(code, re.search(pattern, code))

    assert operand("if isinstance(value, str) and error:", r"\bisinstance\(") == "value"
    assert operand("if (typeof this.status === \"…\") {", r"\btypeof\s+[\w.\[\]]+\s*[!=]==?\s*\"…?\"") == "this.status"
    assert operand("if (error.details().get(0) instanceof String) {", r"\binstanceof\b") == "error.details().get(0)"
    assert operand("if text, ok := value.(string); ok && err == nil {", r"\.\((?:string|bool)\)") == "value"
