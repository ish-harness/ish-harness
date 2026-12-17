"""Which cases the fault-injection and mutation sweeps try for an SDK/operation, and when an operation counts as detected."""

import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import check_wrapper_fault_injection as sweep  # noqa: E402

CASES = {name: {} for name in ("alpha", "beta", "gamma", "portable_rust_helper_apis")}


def trace(**rows: list[str]) -> dict:
    return {f"{key}|go": [[op, 0] for op in ops] for key, ops in rows.items()}


def test_case_that_detects_is_found_when_not_alphabetically_first():
    tried = []

    def attempt(case_id: str) -> str:
        tried.append(case_id)
        return "killed" if case_id == "gamma" else "survived"

    assert sweep.detect(["alpha", "beta", "gamma"], attempt) == ("killed", "gamma")
    assert tried == ["alpha", "beta", "gamma"]


def test_search_stops_at_the_first_detecting_case():
    tried = []

    def attempt(case_id: str) -> str:
        tried.append(case_id)
        return "killed"

    assert sweep.detect(["alpha", "beta"], attempt) == ("killed", "alpha")
    assert tried == ["alpha"]


def test_operation_no_case_detects_is_reported_as_surviving():
    assert sweep.detect(["alpha", "beta"], lambda case_id: "survived") == ("survived", "alpha")


def test_operation_with_nothing_to_poison_is_vacuous_only_when_no_case_survived():
    assert sweep.detect(["alpha", "beta"], lambda case_id: "vacuous") == ("vacuous", "alpha")
    outcomes = {"alpha": "vacuous", "beta": "survived"}
    assert sweep.detect(["alpha", "beta"], outcomes.get) == ("survived", "beta")


def test_candidates_do_not_depend_on_case_names():
    data = trace(alpha=["op.x", "a", "b"], beta=["op.x"], gamma=["op.x", "a"])
    assert sweep.candidate_cases(data, CASES, "go", "op.x") == ["beta", "gamma", "alpha"]
    renamed = trace(zzz=["op.x", "a", "b"], yyy=["op.x"], xxx=["op.x", "a"])
    cases = {name: {} for name in ("zzz", "yyy", "xxx")}
    assert sweep.candidate_cases(renamed, cases, "go", "op.x") == ["yyy", "xxx", "zzz"]


def test_candidates_cover_only_cases_that_reached_the_operation_in_that_sdk():
    data = trace(alpha=["op.x"], beta=["op.y"])
    data["gamma|java"] = [["op.x", 0]]
    assert sweep.candidate_cases(data, CASES, "go", "op.x") == ["alpha"]


def test_helper_probe_case_is_tried_last_even_when_smallest():
    data = trace(alpha=["op.x", "a", "b"], portable_rust_helper_apis=["op.x"])
    assert sweep.candidate_cases(data, CASES, "go", "op.x") == ["alpha", "portable_rust_helper_apis"]


def test_helper_probe_case_is_swept_when_it_is_the_only_case_reaching_an_operation():
    data = trace(alpha=["op.y"], portable_rust_helper_apis=["op.x"])
    assert sweep.candidate_cases(data, CASES, "go", "op.x") == ["portable_rust_helper_apis"]
