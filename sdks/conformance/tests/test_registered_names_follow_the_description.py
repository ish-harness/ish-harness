"""A callback entry is told the names of the host's handlers exactly when the description of the entry names a request member for
them (`dispatch.registered_field`): the same request from every SDK. `Workflow.run_step` names none, `SideEffect.execute` does."""

import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/generator/emit"))
import java  # noqa: E402

DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
CALLS = [(name, m) for name, c in DESCRIPTION["classes"].items() for m in c["methods"] if m["call"]["kind"] in ("callback", "graph_run")]


def registered_field(method: dict) -> "str | None":
    entry = DESCRIPTION["entries"][method["call"]["entry"].removeprefix("ish_ffi_")]
    return (entry["dispatch"] or {}).get("registered_field")


def test_the_description_has_calls_with_and_without_a_registered_member():
    assert {registered_field(m) is None for _, m in CALLS} == {True, False}


def test_java_registers_names_only_where_the_description_names_the_member():
    emitter = java.Emitter(copy.deepcopy(DESCRIPTION), "")
    for name, method in CALLS:
        text = "".join(emitter.entry_serve_lines(DESCRIPTION["classes"][name], copy.deepcopy(method), "null"))
        field = registered_field(method)
        assert ("Session.registered(" in text) == (field is not None), f"{name}.{method['name']}: {text}"
        assert field is None or f'"{field}"' in text


def test_the_generated_java_and_rust_run_step_send_no_names():
    """The sources generate.py wrote (CI generates them first)."""
    java = (ROOT / "sdks/java/src/main/java/io/github/ishharness/Workflow.java").read_text(encoding="utf-8")
    rust = (ROOT / "crates/ish-harness/src/classes.rs").read_text(encoding="utf-8")
    sent = java[: java.index("ish_ffi_workflow_callback_step_run_completion")]
    assert "Session.registered(" not in sent[sent.rindex("  private ") :]
    body = rust[rust.index("fn run_step_run("):]
    assert "registered_request" not in body[: body.index("ish_ffi_workflow_callback_step_run_completion")]
