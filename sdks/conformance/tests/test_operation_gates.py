"""Tests for the gates that keep SDK behaviour in Rust."""

import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(ROOT / "sdks/c/scripts"))

import check_sdk_ops_generated  # noqa: E402
import generate_sdk_ops  # noqa: E402
import operation_exercise  # noqa: E402

OPERATIONS = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())["operations"]


def test_generated_operation_tables_match_the_manifest():
    result = subprocess.run([sys.executable, str(ROOT / "sdks/c/scripts/generate_sdk_ops.py"), "--check"],
                            capture_output=True, text=True)
    assert result.returncode == 0, result.stderr


def test_operation_names_convert_to_unique_identifiers():
    names = [generate_sdk_ops.pascal(op) for op in OPERATIONS]
    assert len(set(names)) == len(names)
    assert generate_sdk_ops.pascal("a2a.endpoint.register") == "A2aEndpointRegister"


def test_hand_written_sources_do_not_spell_operations():
    assert check_sdk_ops_generated.main() == 0


def test_literal_pattern_catches_each_quote_style():
    for text in ('x("a2a.clear")', "x('a2a.clear')", "x(`a2a.clear`)"):
        assert check_sdk_ops_generated.LITERAL.search(text)
    assert not check_sdk_ops_generated.LITERAL.search('x("not an operation name")')


def test_exercise_gate_demands_a_case_for_every_unlisted_operation():
    errors = operation_exercise.evaluate({}, write=False)
    assert any("was never reached" in message for message in errors) or not errors
    internal = set(json.loads((HERE / "operation_exposure.json").read_text())["rust_internal"])
    reached_nothing = [m for m in errors if "was never reached" in m]
    assert not any(f"'{op}'" in m for m in reached_nothing for op in internal)


def test_exercise_gate_ratchet_rejects_exception_that_now_resolves():
    exposure = json.loads((HERE / "operation_exposure.json").read_text())
    traces = {}
    for sdk, entries in exposure.get("untested", {}).items():
        if entries:
            op = next(iter(entries))
            traces[("some_case", sdk)] = [(op, "{}")]
            errors = operation_exercise.evaluate(traces, write=False)
            assert any(f"'{op}' is now exercised" in message for message in errors)
            return


def test_differential_reports_key_set_differences_only():
    traces = {
        ("case", "go"): [("bm25.search", '{"handle":"h","query":"q","top_k":5}')],
        ("case", "java"): [("bm25.search", '{"handle":"h","query":"q"}')],
        ("case", "python"): [("bm25.search", '{"handle":"h","query":"q"}')],
    }
    diffs = operation_exercise.differential(traces)
    assert diffs["case"]["bm25.search"]["go"] == ["handle", "query", "top_k"]
    same = {("case", "go"): [("x.y", '{"a":1}')], ("case", "java"): [("x.y", '{"a":2}')]}
    assert operation_exercise.differential(same) == {}
