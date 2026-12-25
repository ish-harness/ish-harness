"""The split of the suite into parts and the merge of what they wrote: every pair runs exactly once, and a missing,
duplicated or differing result fails."""

import json
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import run  # noqa: E402
import shards  # noqa: E402

SDKS = ["rust", "python", "typescript", "csharp", "java", "go"]
SUITE = json.loads((HERE / "cases.json").read_text(encoding="utf-8"))["cases"]
ORIGIN = {"cases_sha256": "x", "system": "linux", "machine": "x86_64"}
CASES = [{"id": f"case{n}", "kind": "basic"} for n in range(5)] + [
    {"id": "rust_only", "kind": "rust_tests", "sdks": ["rust"]},
    {"id": "other_rust_only", "kind": "rust_tests", "sdks": ["rust"]},
]


def pairs(cases, sdks=SDKS):
    return [(case["id"], sdk) for case in cases for sdk in sdks if sdk in case.get("sdks", sdks)]


@pytest.mark.parametrize("count", [1, 2, 3, 4, 7, 600])
def test_every_pair_of_the_suite_is_in_exactly_one_part(count):
    parts = shards.split(SUITE, SDKS, count)
    ids = [case_id for part in parts for case_id in part]
    assert len(parts) == count
    assert sorted(ids) == sorted(case["id"] for case in SUITE)
    assert parts == shards.split(SUITE, SDKS, count)
    rust_tests = {case["id"] for case in SUITE if case["kind"] == "rust_tests"}
    assert sum(bool(rust_tests & set(part)) for part in parts) == 1


@pytest.mark.parametrize("text", ["0/2", "3/2", "1", "a/b", "1/0", "-1/2"])
def test_a_part_that_is_none_is_refused(text):
    with pytest.raises(SystemExit):
        shards.parse_part(text)


def write_parts(folder, cases, count, change=lambda index, report: None, origin=ORIGIN):
    """The files `count` parts of `cases` write when every pair passes with the same result; `change` edits one."""
    files = []
    for index, ids in enumerate(shards.split(cases, SDKS, count), 1):
        own = [case for case in cases if case["id"] in ids]
        report = {"results": {case["id"]: {sdk: {"content": "done"} for _, sdk in pairs([case])} for case in own},
                  "errors": []}
        traces = {pair: [("agent.run", "{}")] for pair in pairs(own)}
        change(index, report)
        files.append(folder / f"part-{index}.json")
        shards.write_part(files[-1], (index, count), ids, SDKS, origin, report, traces, {pairs(own)[0]: {"b", "a"}})
    return files


def merge(files, count=3, cases=CASES):
    return shards.merge(files, count, cases, SDKS, ORIGIN)


def test_the_parts_join_into_the_whole_suite(tmp_path):
    results, errors, traces, core_calls = merge(write_parts(tmp_path, CASES, 3))
    assert [(case_id, sdk) for case_id, by_sdk in results.items() for sdk in by_sdk] == pairs(CASES)
    assert errors == []
    assert traces == {pair: [("agent.run", "{}")] for pair in pairs(CASES)}
    assert all(calls == {"a", "b"} for calls in core_calls.values())


def test_a_part_that_did_not_run_fails(tmp_path):
    files = write_parts(tmp_path, CASES, 3)
    with pytest.raises(SystemExit, match="part 2 of 3 is missing"):
        merge([files[0], files[2]])
    with pytest.raises(SystemExit, match="not a part file"):
        merge([files[0], tmp_path / "none.json", files[2]])


def test_a_part_given_twice_fails(tmp_path):
    files = write_parts(tmp_path, CASES, 3)
    with pytest.raises(SystemExit, match="part 1 is given twice"):
        merge([*files, files[0]])


def test_parts_of_another_count_fail(tmp_path):
    with pytest.raises(SystemExit, match="is not a part of 3"):
        merge(write_parts(tmp_path, CASES, 2))


def test_a_missing_result_fails(tmp_path):
    def drop(index, report):
        if index == 2:
            next(iter(report["results"].values())).popitem()

    with pytest.raises(SystemExit, match="did not run"):
        merge(write_parts(tmp_path, CASES, 3, drop))


def test_a_duplicated_result_fails(tmp_path):
    other = shards.split(CASES, SDKS, 3)[0][0]

    def add(index, report):
        if index == 2:
            report["results"][other] = {"rust": {"content": "done"}}

    with pytest.raises(SystemExit, match=f"{other} rust ran twice"):
        merge(write_parts(tmp_path, CASES, 3, add))


def test_a_part_of_another_suite_or_system_fails(tmp_path):
    with pytest.raises(SystemExit, match="another suite or on another system"):
        merge(write_parts(tmp_path, CASES, 3, origin={**ORIGIN, "system": "macos"}))


def test_a_part_with_other_cases_than_the_split_gives_it_fails(tmp_path):
    with pytest.raises(SystemExit, match="does not hold the cases"):
        shards.merge(write_parts(tmp_path, CASES, 3), 3, CASES[::-1], SDKS, ORIGIN)


def test_a_failed_pair_stays_failed(tmp_path):
    def fail(index, report):
        if index == 1:
            case_id = next(iter(report["results"]))
            report["results"][case_id].popitem()
            sdk = SDKS[len(report["results"][case_id])]
            report["errors"].append({"case": case_id, "sdk": sdk, "error": "boom"})

    cases = CASES[:5]
    assert [row["error"] for row in merge(write_parts(tmp_path, cases, 3, fail), cases=cases)[1]] == ["boom"]


def test_the_merge_compares_the_sdks_again(tmp_path):
    def differ(index, report):
        if index == 3:
            next(iter(report["results"].values()))["go"] = {"content": "other"}

    results, errors, _, _ = merge(write_parts(tmp_path, CASES[:5], 3, differ), cases=CASES[:5])
    report = {"results": results, "errors": errors}
    run.compare_sdks(report, CASES[:5])
    assert [row["error"] for row in report["errors"]] == [run.DIFFERS]


# run.py --merge itself, on two cases of the real suite
TWO = [case["id"] for case in SUITE if case["kind"] == "basic" and "sdks" not in case and not case.get("expected_on")][:2]


def merged_run(tmp_path, monkeypatch, change=lambda index, report: None, drop=None):
    cases = [case for case in SUITE if case["id"] in TWO]
    monkeypatch.setattr(run, "TRACES", {})
    monkeypatch.setattr(run, "CORE_CALLS", {})
    monkeypatch.setattr(run.os, "environ", dict(run.os.environ))
    origin = shards.origin(HERE / "cases.json", run.this_system())
    files = write_parts(tmp_path, cases, 2, change, origin=origin)
    arguments = ["run.py", "--merge", *[str(path) for path in files if path.name != drop], "--expect-parts", "2",
                 "--results", str(tmp_path / "report.json")]
    for case_id in TWO:
        arguments += ["--case", case_id]
    monkeypatch.setattr(sys, "argv", arguments)
    run.main()
    return json.loads((tmp_path / "report.json").read_text(encoding="utf-8"))


def test_run_merge_writes_the_report_of_the_whole_run(tmp_path, monkeypatch):
    report = merged_run(tmp_path, monkeypatch)
    assert report["errors"] == []
    assert not {row["case"] for row in report["coverage"]["missing_pairs"]} & set(TWO)
    assert report["coverage"]["completed_pair_count"] == 12
    assert set(report["canonical"]) == set(TWO)


def test_run_merge_fails_on_a_difference(tmp_path, monkeypatch):
    def differ(index, report):
        if index == 2:
            next(iter(report["results"].values()))["go"] = {"content": "other"}

    with pytest.raises(SystemExit) as failed:
        merged_run(tmp_path, monkeypatch, differ)
    assert failed.value.code == 1
    assert [row["sdk"] for row in json.loads((tmp_path / "report.json").read_text())["errors"]] == ["go"]


def test_run_merge_fails_without_a_part(tmp_path, monkeypatch):
    with pytest.raises(SystemExit, match="part 2 of 2 is missing"):
        merged_run(tmp_path, monkeypatch, drop="part-2.json")


def test_gates_of_another_run_are_refused(tmp_path):
    here, kept = tmp_path / "here", tmp_path / "kept"
    here.mkdir()
    for name in shards.GATE_FILES:
        (here / name).write_text(name)
    with pytest.raises(SystemExit, match="did not pass"):
        shards.load_gates(kept, here, ORIGIN)
    shards.save_gates(kept, here, ORIGIN)
    with pytest.raises(SystemExit, match="another run"):
        shards.load_gates(kept, here, {**ORIGIN, "cases_sha256": "y"})
    (here / shards.GATE_FILES[0]).write_text("stale")
    shards.load_gates(kept, here, ORIGIN)
    assert (here / shards.GATE_FILES[0]).read_text() == shards.GATE_FILES[0]
