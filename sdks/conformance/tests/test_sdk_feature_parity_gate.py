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
    assert "a2aclearrequest" in features and "handle" in features["a2aclearrequest"]["fields"]  # a described request and its field
    assert "a2aclear" in features["ishclient"]["calls"] and "a2aclear" not in features["ishclient"]["once"]  # a client call has two forms
    assert "error:invalidargument" in features and "error:ish" in features  # one error class per type, and the base
    assert "fromname" in features["modelconfig"]["once"]  # a string shorthand has its constructor from the string
    assert "extra" in features["a2aclearresponse"]["fields"]  # an open struct keeps unknown members in `extra`
    assert "modelchunks" in features and "toolhandler" in features  # the runtime's own types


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
    have["a2aclearrequest"]["fields"].discard("handle")
    assert gate.gaps_for("java", expected, have, set()) == ["A2aClearRequest.handle / java / field missing"]


def test_a_missing_async_form_is_a_gap() -> None:
    expected = want()
    have = have_from(expected)
    have["ishclient"]["calls"]["a2aclear"] = {"blocking"}
    assert gate.gaps_for("csharp", expected, have, set()) == ["IshClient.a2aclear / csharp / async form missing"]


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
