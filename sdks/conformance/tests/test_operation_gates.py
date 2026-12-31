"""Tests for the gates that keep SDK behaviour in Rust."""

import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))

import check_operation_coverage  # noqa: E402
import check_sdk_ops_generated  # noqa: E402
import generated_sdks  # noqa: E402
import operation_exercise  # noqa: E402

OPERATIONS = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())["operations"]


def test_every_sdk_spells_exactly_the_manifest_operations():
    assert generated_sdks.operation_problems() == []
    assert check_sdk_ops_generated.main() == 0


def test_literal_pattern_catches_each_quote_style():
    for text in ('x("a2a.clear")', "x('a2a.clear')", "x(`a2a.clear`)"):
        assert generated_sdks.LITERAL.search(text)
    assert not generated_sdks.LITERAL.search('x("not an operation name")')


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


def test_a_null_member_one_sdk_states_and_another_leaves_out_fails_the_run_as_it_is_recorded():
    traces = {("case", "go"): [("agent.stream.advance", '{"stream": 1, "after": null}')],
              ("case", "python"): [("agent.stream.advance", '{"stream": 1}')]}
    assert operation_exercise.differential(traces)["case"]["agent.stream.advance"] == {"go": ["after", "stream"], "python": ["stream"]}
    assert operation_exercise.differential_errors(traces) == ["request keys differ between SDKs: case/agent.stream.advance: go=['after', 'stream']; python=['stream']"]


def test_an_operation_that_loses_its_sdks_fails_whoever_calls_it():
    matrix = json.loads(operation_exercise.MATRIX.read_text())
    internal = json.loads((HERE / "operation_exposure.json").read_text())["rust_internal"]
    assert operation_exercise.matrix_problems(matrix, OPERATIONS, internal) == []
    for kind, op in (("operations", "context.create"), ("core_operations", "otel.lifecycle_span")):
        assert operation_exercise.matrix_problems({**matrix, kind: {**matrix[kind], op: []}}, OPERATIONS, internal) != []
        one_less = {**matrix, kind: {**matrix[kind], op: [sdk for sdk in matrix[kind][op] if sdk != "go"]}}
        problems = operation_exercise.matrix_problems(one_less, OPERATIONS, internal)
        assert len(problems) == 1 and f"'{op}'" in problems[0] and problems[0].endswith("in the runs of go"), problems


def test_the_cores_own_calls_count_for_operations_no_sdk_calls_only():
    text = "context.create\t{}\n~core:otel.lifecycle_span\t{}\n~core:context.create\t{}\n"
    assert operation_exercise.core_calls(text) == {"otel.lifecycle_span", "context.create"}
    lost = "operation 'otel.lifecycle_span'"
    everywhere = {("case", sdk): {"otel.lifecycle_span", "context.create"} for sdk in operation_exercise.HOST_SDKS}
    errors = operation_exercise.evaluate({}, everywhere, write=False)
    assert not any(lost in message for message in errors)
    assert any("operation 'context.create' was never reached" in message for message in errors)
    assert any(lost in message for message in operation_exercise.evaluate({}, write=False))


def test_coverage_names_a_baseline_exception_that_now_resolves(monkeypatch, capsys):
    exposure = check_operation_coverage.load_exposure()
    texts = {sdk: check_operation_coverage.read_sources(sdk) for sdk in check_operation_coverage.SDK_SOURCES}
    op = next(op for op in OPERATIONS if check_operation_coverage.referenced(texts["python"], op, "python"))
    exposure["exceptions"]["python"][op] = check_operation_coverage.BASELINE
    monkeypatch.setattr(check_operation_coverage, "load_exposure", lambda: exposure)
    assert check_operation_coverage.main([]) == 1
    assert f"python: baseline exception for '{op}' now resolves" in capsys.readouterr().err
