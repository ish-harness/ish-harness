"""The table of the case kind `session_entries`: every event kind of the core has a row, and a log with a fault is refused."""

import json
import re
import sys
import threading
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import session_entries  # noqa: E402

CASES = {case["id"]: case for case in json.loads((HERE / "cases.json").read_text(encoding="utf-8"))["cases"]}
EVENTS = CASES["every_session_event_kind_is_the_same_through_the_sdk_http_and_acp"]
def test_every_event_kind_of_the_core_has_a_row():
    source = (HERE.parents[1] / "crates/ish-data-plane/src/events.rs").read_text(encoding="utf-8")
    kinds = set(re.findall(r'pub const [A-Z_]+: &str = "([a-z_]+)";', source.split("pub mod kind", 1)[1].split("pub const ALL", 1)[0]))
    rows = {row["row"] for row in EVENTS["rows"]}
    assert "turn_start" in kinds
    assert rows == kinds, "a new event kind is one more row of the case"


def test_a_resume_may_repeat_exactly_the_kinds_rust_says_hold_now():
    source = (HERE.parents[1] / "crates/ish-data-plane/src/acp/mapping.rs").read_text(encoding="utf-8")
    listed = re.findall(r"kind::([A-Z_]+)", re.search(r"pub const STATE_KINDS: \[&str; \d+\] = \[(.*?)\];", source, re.S)[1])
    assert session_entries.STATE_KINDS == tuple(name.lower() for name in listed)


def test_every_row_shows_its_own_kind_and_says_why_an_entry_point_is_left_out():
    for case in CASES.values():
        if case["kind"] != "session_entries":
            continue
        assert set(case["expected"]["rows"]) == {row["row"] for row in case["rows"]}
        for row in case["rows"]:
            assert ("entries" in row) == bool(row.get("why")), row["row"]
            assert "forms" not in row or row.get("entries") == ["acp"], f"{row['row']}: only ACP has client capabilities"
            seen = case["expected"]["rows"][row["row"]]
            assert {kind for kind, _ in seen["shown"]} == set(row["shows"]), f"{row['row']} names a kind that its log does not have"
    for name, seen in EVENTS["expected"]["rows"].items():
        assert name in {kind for kind, _ in seen["shown"]}


def test_windows_has_its_own_end_of_a_job(monkeypatch):
    import run

    ended = "rows/background_job_ended/shown/0/1"
    on_windows = {path: value for path, value in EVENTS["expected_on"]["windows"].items() if path.startswith(ended)}
    assert on_windows == {f"{ended}/exit_code": 1, f"{ended}/signal": "TERMINATE"}
    monkeypatch.setattr(run, "this_system", lambda: "linux")
    linux = run.expected_on_this_system(EVENTS)
    monkeypatch.setattr(run, "this_system", lambda: "windows")
    windows = run.expected_on_this_system(EVENTS)
    assert linux["rows"]["background_job_ended"]["shown"][0][1] == {"job_id": "<job>", "exit_code": 137, "signal": "SIGKILL"}
    assert windows["rows"]["background_job_ended"]["shown"][0][1] == {"job_id": "<job>", "exit_code": 1, "signal": "TERMINATE"}
    on_windows, wrong = run.platform_independent(windows, EVENTS), run.platform_independent(linux, EVENTS)
    monkeypatch.setattr(run, "this_system", lambda: "linux")
    assert run.platform_independent(linux, EVENTS) == on_windows != wrong


class Asked:
    def __init__(self, *prompts):
        self.lock, self.requests = threading.Lock(), [{"messages": [{"role": "user", "content": prompt}]} for prompt in prompts]


def test_only_a_request_of_this_row_with_the_whole_prompt_counts_as_asked(monkeypatch):
    monkeypatch.setattr(session_entries, "WAIT_SECONDS", 0)
    entry = session_entries.Entry(None, Asked("wait", "wait again"), "/storage")
    entry.model_asked("wait")
    entry.requests_before = 1
    with pytest.raises(AssertionError, match="was not asked"):
        entry.model_asked("wait")


def test_a_permission_requests_paths_as_written_win_over_the_absolute_ones():
    meta = {"event_id": "e", "sequence": 1, "time_ms": 1, "kind": "permission_requested",
            "extra": {"request_id": "r", "locations": [{"path": "note.txt"}]}}
    update = {"toolCallId": "c", "name": "write", "title": "t", "kind": "edit", "rawInput": {}, "locations": [{"path": "/storage/note.txt"}]}
    assert session_entries.core_event(meta, update, [])["payload"]["locations"] == [{"path": "note.txt"}]


def test_how_a_call_ended_is_the_outcome_and_not_the_status_of_acp():
    meta = {"event_id": "e", "sequence": 1, "time_ms": 1, "kind": "tool_end", "extra": {"name": "bash"}}
    update = {"toolCallId": "c", "status": "failed", "locations": []}
    assert session_entries.core_event(meta, update, outcome="cancelled")["payload"]["status"] == "cancelled"


def test_the_status_and_the_text_a_plain_acp_client_reads_of_a_call_are_checked():
    def ended(status, outcome, **members):
        meta = {"event_id": "e", "sequence": 1, "time_ms": 1, "kind": "tool_end", "extra": {"name": "bash"}}
        return session_entries.core_event(meta, {"toolCallId": "c", "status": status, "locations": [], "kind": "other", **members}, outcome=outcome)

    def text(said):
        return [{"type": "content", "content": {"type": "text", "text": said}}]

    assert ended("completed", "completed", rawOutput="done", content=text("done"))["payload"]["result"] == "done"
    assert ended("completed", "completed", rawOutput={"n": 1}, content=text('{"n":1}'))["payload"]["result"] == {"n": 1}
    for status, outcome in (("failed", "completed"), ("completed", "failed"), ("completed", "cancelled"), ("cancelled", "cancelled")):
        with pytest.raises(AssertionError, match="has the status"):
            ended(status, outcome)
    for members in ({"rawOutput": "done", "content": text("other")}, {"rawOutput": "done"}, {"content": text("done")}):
        with pytest.raises(AssertionError, match="is not its result"):
            ended("completed", "completed", **members)


def test_the_stop_reason_of_a_prompts_answer_is_the_turns():
    def answer(stop_reason, ended):
        session_entries.check_stop_reason({"stopReason": stop_reason, "_meta": {"ish": {"event": {"payload": {"stop_reason": ended}}}}})

    answer("max_turn_requests", "max_turns")
    answer("end_turn", "empty_final")
    for stop_reason, ended in (("end_turn", "cancelled"), ("max_turns", "max_turns"), ("end_turn", "error")):
        with pytest.raises(AssertionError, match="answers its prompt with stopReason"):
            answer(stop_reason, ended)


@pytest.mark.parametrize("place", ["what the entry point sent", "a model request", "the runner's standard error"])
def test_a_secret_is_found_wherever_the_row_left_it(tmp_path, place):
    class Quiet(session_entries.Entry):
        def start(self):
            self.session_id = SESSION
            self.raw.append(f"a frame {leaked['what the entry point sent']}".encode())
            self.state.requests.append({"messages": [leaked["a model request"]]})

    (tmp_path / "workspace").mkdir()
    errors = tmp_path / "sdk.stderr"
    row, case = {"row": "quiet", "steps": [], "shows": []}, {"secret": "open-sesame"}
    leaked = dict.fromkeys(["what the entry point sent", "a model request", "the runner's standard error"], "nothing")
    errors.write_text("a warning")
    assert session_entries.run_row(Quiet(None, Asked(), str(tmp_path)), row, case, errors) == ([], {"model_requests": 1})
    leaked[place] = "open-sesame"
    errors.write_text(leaked["the runner's standard error"])
    with pytest.raises(AssertionError, match=f"the secret is in {place}"):
        session_entries.run_row(Quiet(None, Asked(), str(tmp_path)), row, case, errors)


def test_a_row_starts_its_session_only_with_what_every_runner_hands_on(tmp_path):
    with pytest.raises(AssertionError, match="hands on the options .'title'."):
        session_entries.run_row(session_entries.Entry(None, Asked(), str(tmp_path)), {"options": {"interactive": False, "title": "t"}}, {}, None)


SESSION = "s" * 8


def event(sequence, kind, turn_id="t"):
    return {"event_id": f"{SESSION}:{sequence:016x}", "session_id": SESSION, "sequence": sequence, "turn_id": turn_id, "kind": kind, "payload": {}}


@pytest.mark.parametrize("sequences", [[1, 3], [1, 1], [2, 3]])
def test_a_log_with_a_gap_or_a_repeat_is_refused(sequences):
    with pytest.raises(AssertionError, match="gap or a repeat"):
        session_entries.check_log([event(sequence, "token") for sequence in sequences], SESSION)


def test_a_call_is_waited_for_in_the_file_the_functions_write(tmp_path, monkeypatch):
    monkeypatch.setattr(session_entries, "WAIT_SECONDS", 0)
    entry = session_entries.Entry(None, None, str(tmp_path))
    assert entry.calls() == []
    with pytest.raises(AssertionError, match="no call 'use_key A1'"):
        entry.called("use_key A1")
    (tmp_path / "calls").write_text("read_key A1\nuse_key A1\n", encoding="utf-8")
    entry.called("use_key A1")
    assert entry.calls() == ["read_key A1", "use_key A1"]
    entry.release()
    assert (tmp_path / "calls.release").exists()


def test_a_secrets_token_is_compared_as_one_and_a_secret_is_not():
    shown = session_entries.comparable({"result": "the key is [SECRET:0a1b2c]"}, "/storage")
    assert shown == {"result": "the key is [SECRET:<token>]"}
    assert session_entries.comparable("the key is open-sesame-1f0c", "/storage") == "the key is open-sesame-1f0c"


def test_every_function_of_an_agent_is_offered_and_every_row_goes_through_http():
    for case in CASES.values():
        if case["kind"] != "session_entries" or "tools" not in case or "model" in case:
            continue
        seen = [case["expected"]["rows"][row["row"]] for row in case["rows"]]
        offered = {name for row in seen for name in row["offered"]}
        assert offered == {tool["name"] for tool in case["tools"]}
        assert all("http" in row.get("entries", session_entries.ENTRIES) for row in case["rows"])
