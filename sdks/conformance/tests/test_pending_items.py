"""check_pending_items.py: the operations listed as not built are those the session sources answer not_built for."""

import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_pending_items as gate  # noqa: E402

OPERATIONS = ["session.fork", "session.info"]
CASES = ["a_fork_works"]


def check(pending, cases=(), operations=OPERATIONS, stubs=None):
    document = {"schema_version": 1, "pending": list(pending), "cases": list(cases)}
    return gate.check(document, operations, CASES, set(pending) if stubs is None else set(stubs))


def test_the_committed_list_passes():
    assert gate.main([]) == 0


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
    assert gate.check(document, OPERATIONS, CASES, set())


def test_the_list_and_the_stubs_must_be_equal_both_ways():
    assert check(["session.fork"], stubs=[]) == ["'session.fork' is listed, but no session source answers not_built for it: delete the entry"]
    assert check([], stubs=["session.fork"]) == ["'session.fork' answers not_built, but is not listed"]


def test_the_stubs_are_read_from_every_source_but_comments_and_tests(tmp_path):
    (tmp_path / "deep").mkdir()
    (tmp_path / "operations.rs").write_text('Err(UiError::not_built("session.fork"))\n    // not_built("session.gone")\n', encoding="utf-8")
    (tmp_path / "deep" / "more.rs").write_text('UiError::not_built(\n        "session.info",\n    )', encoding="utf-8")
    for name in ("tests.rs", "queue_tests.rs"):
        (tmp_path / name).write_text('not_built("session.test")', encoding="utf-8")
    assert gate.stubs(tmp_path) == ({"session.fork", "session.info"}, [])


def test_a_stub_without_a_readable_name_and_a_folder_without_sources_fail(tmp_path):
    assert gate.stubs(tmp_path)[1]
    (tmp_path / "operations.rs").write_text("UiError::not_built(operation)", encoding="utf-8")
    assert gate.stubs(tmp_path) == (set(), ["operations.rs: not_built(operation) does not name its operation as a text"])


def files(tmp_path, monkeypatch, pending, cases=(), stub="session.fork"):
    (tmp_path / "pending.json").write_text(json.dumps({"schema_version": 1, "pending": pending, "cases": list(cases)}), encoding="utf-8")
    (tmp_path / "operations.json").write_text(json.dumps({"operations": OPERATIONS}), encoding="utf-8")
    (tmp_path / "cases.json").write_text(json.dumps({"cases": [{"id": case} for case in CASES]}), encoding="utf-8")
    (tmp_path / "session").mkdir()
    (tmp_path / "session" / "operations.rs").write_text(f'not_built("{stub}")' if stub else "", encoding="utf-8")
    for name, path in (("PENDING", "pending.json"), ("MANIFEST", "operations.json"), ("CASES", "cases.json"), ("SOURCES", "session")):
        monkeypatch.setattr(gate, name, tmp_path / path)


def test_the_check_reads_the_files_it_names(tmp_path, monkeypatch, capsys):
    files(tmp_path, monkeypatch, ["session.gone"])
    assert gate.main([]) == 1
    shown = capsys.readouterr().err
    assert "'session.gone' is no operation" in shown and "'session.fork' answers not_built" in shown


def test_a_release_names_every_entry_and_passes_with_none(tmp_path, monkeypatch, capsys):
    files(tmp_path, monkeypatch, ["session.fork"], CASES)
    assert gate.main([]) == 0
    assert gate.main(["--require-empty"]) == 1
    shown = capsys.readouterr().err
    assert "'session.fork' is not built" in shown and "'a_fork_works' fails" in shown


def test_a_release_with_an_empty_list_passes(tmp_path, monkeypatch):
    files(tmp_path, monkeypatch, [], stub="")
    assert gate.main(["--require-empty"]) == 0
