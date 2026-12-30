"""The feature-parity gate derives the feature list from the Rust-owned description and holds every SDK to it."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check_sdk_feature_parity.py"
sys.path.insert(0, str(SCRIPT.parent))
SPEC = importlib.util.spec_from_file_location("check_sdk_feature_parity", SCRIPT)
gate = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = gate
SPEC.loader.exec_module(gate)

ROOT = SCRIPT.parents[2]
DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
RUNTIME = json.loads((ROOT / "sdks/generator/describe/runtime.json").read_text(encoding="utf-8"))
CODES = json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))["codes"]


def want() -> dict:
    return gate.expected(DESCRIPTION, RUNTIME, CODES)


def have_from(expected: dict) -> dict:
    """An SDK that declares exactly the described features, in both forms."""
    return {k: {"name": v["name"], "fields": set(v["fields"]), "calls": {c: {"blocking"} if c in v["once"] else {"blocking", "async"} for c in v["calls"]}}
            for k, v in expected.items()}


def test_the_gate_passes_on_the_sdks() -> None:
    assert gate.main([]) == 0


def test_the_description_yields_every_kind_of_feature() -> None:
    features = want()
    assert "a2aclearrequest" in features and features["a2aclearrequest"]["fields"] == set()  # a described request; its `handle` is the class's, hidden
    assert "clear" in features["a2arouter"]["calls"] and "clear" not in features["a2arouter"]["once"]  # a class method has two forms
    assert "close" in features["a2arouter"]["calls"]  # a handle class closes
    assert "kernelisolationbackend" in features["sandbox"]["once"]  # a read-only property is one declaration, as a field or a call
    assert "ishclient" not in features and "agenthandlers" not in features and "toolhandler" not in features  # 0.2.0 has no client and no handler table
    assert "error:invalidargument" in features and "error:ish" in features  # one error class per type, and the base
    assert "fromname" in features["modelconfig"]["once"]  # a string shorthand has its constructor from the string
    # contract section 23: `extra` only where api.json says "send"; a type that only keeps unknown members must not declare it
    assert "extra" in features["planstepupdate"]["fields"]
    assert "extra" not in features["a2aendpointregisterrequest"]["fields"]  # a request is closed
    assert "extra" not in features["a2aclearresponse"]["fields"]
    assert "modelchunks" in features and "agentstream" in features  # the runtime's own types


def test_an_sdk_with_exactly_the_described_features_has_no_gap() -> None:
    expected = want()
    assert gate.gaps_for("python", expected, have_from(expected), set()) == []


def test_a_missing_type_is_a_gap() -> None:
    expected = want()
    have = have_from(expected)
    del have["a2aclearrequest"]
    assert gate.gaps_for("go", expected, have, set()) == ["A2aClearRequest / go / type missing"]


def test_a_missing_field_is_a_gap() -> None:
    expected = want()
    have = have_from(expected)
    have["sandboxexecuterequest"]["fields"].discard("command")
    assert gate.gaps_for("java", expected, have, set()) == ["SandboxExecuteRequest.command / java / field missing"]


def test_a_member_the_class_fills_is_not_a_field() -> None:
    expected = want()
    assert "handle" not in expected["a2aclearrequest"]["fields"]  # `render: filled`: the class that holds the handle sends it


def test_a_missing_async_form_is_a_gap() -> None:
    expected = want()
    have = have_from(expected)
    have["a2arouter"]["calls"]["clear"] = {"blocking"}
    assert gate.gaps_for("csharp", expected, have, set()) == ["A2aRouter.clear / csharp / async form missing"]


def test_go_and_rust_may_hold_async_tool_in_the_tool_struct() -> None:
    expected = want()
    have = have_from(expected)
    del have["asynctool"]
    have["tool"]["fields"].add("isasync")
    assert gate.gaps_for("go", expected, have, set()) == []
    assert gate.gaps_for("rust", expected, have, set()) == []
    assert gate.gaps_for("python", expected, have, set()) == ["AsyncTool / python / type missing"]  # any other SDK has the type itself


def test_a_feature_the_description_does_not_declare_is_a_gap() -> None:
    expected = want()
    have = have_from(expected)
    have["a2aclearrequest"]["fields"].add("sneaky")
    have["a2aclearrequest"]["calls"]["flush"] = {"blocking"}
    have["widget"] = {"name": "Widget", "fields": set(), "calls": {}}
    gaps = gate.gaps_for("typescript", expected, have, set())
    assert "A2aClearRequest.sneaky / typescript / field not in the description" in gaps
    assert "A2aClearRequest.flush / typescript / call not in the description" in gaps
    assert "Widget / typescript / type not in the description" in gaps


def test_the_language_protocol_members_are_not_features() -> None:
    expected = want()
    have = have_from(expected)
    have["a2aclearrequest"]["calls"]["iter"] = {"blocking"}
    assert gate.gaps_for("python", expected, have, {"iter"}) == []


def test_future_is_not_excluded_by_native_types() -> None:
    assert "future" not in gate.NATIVE_TYPES
    expected = want()
    have = have_from(expected)
    have["future"] = {"name": "Future", "fields": set(), "calls": {}}
    assert "Future / python / type not in the description" in gate.gaps_for("python", expected, have, set())


# ---- the private `_<Request>Options` types of Python are exempt only when verified ------------------------------------------------------

import tempfile  # noqa: E402


def python_private_gaps(edit) -> list[str]:
    """The gate's python gaps that concern private options types, with the committed Python lock edited by `edit(text)`."""
    real = ROOT / "sdks/generator/api"
    import contextlib
    import io
    with tempfile.TemporaryDirectory() as directory:
        for lock in real.glob("*.txt"):
            text = lock.read_text(encoding="utf-8")
            (Path(directory) / lock.name).write_text(edit(text) if lock.stem == "python" else text, encoding="utf-8")
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            gate.main(["--locks", directory, "--only", "python"])
    return [line for line in out.getvalue().splitlines() if "Options" in line]


def test_a_private_options_type_that_is_a_methods_options_is_not_a_type_gap() -> None:
    assert python_private_gaps(lambda text: text) == []


def test_a_private_options_type_with_other_keys_than_api_json_is_a_gap() -> None:
    gaps = python_private_gaps(lambda text: text + "ish.types: field _A2aHistoryRequestOptions.bogus: int\n")
    assert any("_A2aHistoryRequestOptions" in g and "not verified" in g and "bogus" in g for g in gaps), gaps


def test_a_private_options_type_used_other_than_as_an_options_value_is_a_gap() -> None:
    gaps = python_private_gaps(lambda text: text + "ish.facades: field A2aRouter.stash: _A2aHistoryRequestOptions\n")
    assert any("_A2aHistoryRequestOptions" in g and "used other than as an options value" in g for g in gaps), gaps


def test_a_private_options_type_nothing_takes_is_a_gap_whatever_it_is_called() -> None:
    gaps = python_private_gaps(lambda text: text + "ish.types: class _StrayOptions(TypedDict, total=False)\nish.types: field _StrayOptions.x: int\n")
    assert any("_StrayOptions" in g and "no described method or constructor takes it" in g for g in gaps), gaps
