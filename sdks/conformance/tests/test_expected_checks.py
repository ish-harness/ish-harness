import importlib.util
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location("conformance_run", Path(__file__).resolve().parents[1] / "run.py")
run = importlib.util.module_from_spec(spec)
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
try:
    spec.loader.exec_module(run)
finally:
    sys.path.pop(0)


def test_unknown_expectation_is_rejected():
    case = {"id": "fake", "expected": {"unknown_result": 42}}
    expected = run.CheckedExpectations(case["expected"])
    run.check_result(expected, {}, "durable_state_results")
    with pytest.raises(AssertionError, match="fake.*unknown_result"):
        expected.require_checked(case["id"])


def test_known_result_mismatch_is_rejected():
    expected = run.CheckedExpectations({"durable_state_results": {"count": 1}})
    with pytest.raises(AssertionError, match="durable_state_results differed"):
        run.check_result(expected, {"durable_state_results": {"count": 0}}, "durable_state_results")
