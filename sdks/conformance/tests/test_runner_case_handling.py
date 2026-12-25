"""run.py: a positional mock script entry with `repeats`, and how a case with `killed_process` reaches its runner."""

import json
import sys
import tempfile
import urllib.request
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import run  # noqa: E402


def test_a_positional_script_entry_repeats_text_of_the_request():
    case = {"kind": "plain", "mock_script": [{"repeats": "call-[0-9]+", "body": {"echo": "$repeated"}}]}
    server, _state, url = run.start_mock(case)
    try:
        request = urllib.request.Request(f"{url}/v1/chat/completions", data=json.dumps({"id": "call-41"}).encode(),
                                         headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(request, timeout=10) as response:
            assert json.load(response) == {"echo": "call-41"}
    finally:
        server.shutdown()
        server.server_close()


class Stop(Exception):
    pass


def left_over():
    return {path.name for path in Path(tempfile.gettempdir()).glob("ish-*")}


@pytest.mark.parametrize("padding", [0, 70_000], ids=["in the environment", "in a file"])
def test_the_runner_of_a_killed_process_case_gets_the_session_id(monkeypatch, tmp_path, padding):
    seen = {}

    def runner(*_args, env, **_kwargs):
        file = env.get("ISH_CONFORMANCE_CASE_FILE")
        seen["case"] = Path(file).read_text(encoding="utf-8") if file else env["ISH_CONFORMANCE_CASE_JSON"]
        seen["both"] = bool(file) and "ISH_CONFORMANCE_CASE_JSON" in env
        raise Stop

    monkeypatch.setattr(run, "case_library", lambda case: tmp_path / "library")
    monkeypatch.setattr(run, "command_for", lambda sdk, case: ["runner"])
    monkeypatch.setattr(run, "_tool_run", runner)
    monkeypatch.setattr(run, "run_killed_process", lambda sdk, case, env: "session-7")
    monkeypatch.setattr(tempfile, "tempdir", str(tmp_path))
    case = {"id": "x", "kind": "plain", "killed_process": {}, "session": run.KILLED_SESSION, "padding": "a" * padding}
    with pytest.raises(Stop):
        run.run_one("python", case)
    assert json.loads(seen["case"])["session"] == "session-7"
    assert not seen["both"]
    assert left_over() == set()


def test_a_failed_first_process_leaves_no_temporary_files(monkeypatch, tmp_path):
    def fail(*_args):
        raise Stop

    monkeypatch.setattr(run, "case_library", lambda case: tmp_path / "library")
    monkeypatch.setattr(run, "run_killed_process", fail)
    monkeypatch.setattr(tempfile, "tempdir", str(tmp_path))
    with pytest.raises(Stop):
        run.run_one("python", {"id": "x", "kind": "plain", "killed_process": {}, "padding": "a" * 70_000})
    assert left_over() == set()
