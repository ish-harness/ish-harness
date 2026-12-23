"""check_pending_items.py: every operation listed as not built exists."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_pending_items as gate  # noqa: E402

OPERATIONS = ["session.fork", "session.info"]
CASES = ["a_fork_works"]


def check(pending, cases=(), operations=OPERATIONS):
    return gate.check({"schema_version": 1, "pending": list(pending), "cases": list(cases)}, operations, CASES)


def test_the_committed_list_passes():
    assert gate.main() == 0


def test_a_listed_operation_that_exists_passes_and_so_does_an_empty_list():
    assert check(["session.fork"], ["a_fork_works"]) == []
    assert check([]) == []


def test_an_operation_that_does_not_exist_fails():
    assert check(["session.frok"]) == ["'session.frok' is no operation of the ABI manifest"]


def test_a_repeated_operation_and_an_empty_manifest_fail():
    assert check(["session.fork"] * 2) == ["'session.fork' is listed twice"]
    assert check([], operations=[]) == ["the ABI manifest lists no operation"]


def test_a_case_that_does_not_exist_and_a_repeated_one_fail():
    assert check([], ["a_frok_works"]) == ["'a_frok_works' is no case of cases.json"]
    assert check([], ["a_fork_works"] * 2) == ["'a_fork_works' is listed twice"]


@pytest.mark.parametrize("document", [[], {}, {"schema_version": 2, "pending": [], "cases": []}, {"schema_version": 1, "pending": "session.fork", "cases": []},
                                      {"schema_version": 1, "pending": [1], "cases": []}, {"schema_version": 1, "pending": [], "cases": [1]}, {"schema_version": 1, "pending": []},
                                      {"schema_version": 1, "pending": [], "cases": [], "skip": []}])
def test_a_malformed_file_fails(document):
    assert gate.check(document, OPERATIONS, CASES)


def test_the_check_reads_the_files_it_names(tmp_path, monkeypatch, capsys):
    (tmp_path / "pending.json").write_text('{"schema_version": 1, "pending": ["session.gone"], "cases": []}', encoding="utf-8")
    (tmp_path / "operations.json").write_text('{"operations": ["session.fork"]}', encoding="utf-8")
    monkeypatch.setattr(gate, "PENDING", tmp_path / "pending.json")
    monkeypatch.setattr(gate, "MANIFEST", tmp_path / "operations.json")
    assert gate.main() == 1
    assert "session.gone" in capsys.readouterr().err
