"""The typed IshClient reaches the operations no other Python facade calls (same behaviour as the Go/C#/Java typed
clients: sdks/go/tests/conveniences_test.go, port_protocols_test.go)."""

import json
from pathlib import Path

import pytest

import ish


def test_approval_resume_session_is_held_in_rust(tmp_path):
    client = ish.IshClient()
    store = client.persistence_resolve(path=str(tmp_path / "session.sqlite"))["handle"]
    snapshot = {
        "snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
        "history_json": "[]", "pending_actions_json": json.dumps([{"id": "call_1", "name": "write", "arguments": {}}]),
    }
    client.persistence_snapshot_save(handle=store, snapshot_id="snap_session", payload=snapshot)
    session = client.approval_resume_session_begin(persistence_handle=store, snapshot_id="snap_session")["handle"]
    first = client.approval_resume_session_state(handle=session)
    assert first["claim_token"] and first["snapshot_id"] == "snap_session" and not first["finished"]
    with pytest.raises(Exception):
        client.approval_resume_session_begin(persistence_handle=store, snapshot_id="snap_session")
    saved = client.approval_resume_session_save_progress(handle=session, history=[{"role": "user", "content": "go"}])
    assert saved["saved"] and saved["revision"] == first["revision"] + 1
    assert client.approval_resume_session_state(handle=session)["revision"] == first["revision"] + 1
    assert client.approval_resume_session_finish(handle=session, status="completed")["finished"]
    with pytest.raises(Exception, match="already finished"):
        client.approval_resume_session_finish(handle=session)
    client.handle_close(handle=session)
    with pytest.raises(Exception, match="Invalid approval session handle"):
        client.approval_resume_session_state(handle=session)
    client.handle_close(handle=store)



def test_handle_free_approval_resume_steps_reach_rust(tmp_path):
    """approval.resume.inspect/begin/save_progress/settle/finish through the typed client, as the Go/C#/Java typed
    clients do (sdks/go/tests/port_agent_async_workflow_test.go TestPortApprovalResumeInspectBeginFinish)."""
    client = ish.IshClient()
    store = client.persistence_resolve(path=str(tmp_path / "steps.sqlite"))["handle"]
    for snapshot_id in ("snap_steps", "snap_settle"):
        client.persistence_snapshot_save(handle=store, snapshot_id=snapshot_id, payload={
            "snapshot_id": snapshot_id, "trace_id": "tr_steps", "status": "pending_approval", "step_index": 0,
            "history_json": "[]", "pending_actions_json": json.dumps([{"id": "call_1", "name": "write", "arguments": {}}]),
        })
    inspected = client.approval_resume_inspect(handle=store, snapshot_id="snap_steps")
    assert inspected["snapshot"]["status"] == "pending_approval" and not inspected["blocked"]
    with pytest.raises(Exception):
        client.approval_resume_inspect(handle=store, snapshot_id="absent")
    begun = client.approval_resume_begin(handle=store, snapshot_id="snap_steps")
    assert begun["claim_token"]
    saved = client.approval_resume_save_progress(handle=store, snapshot_id="snap_steps", expected_revision=begun["revision"],
                                                 claim_token=begun["claim_token"], history=[{"role": "user", "content": "go"}])
    assert saved["saved"] and saved["revision"] == begun["revision"] + 1
    assert client.approval_resume_finish(handle=store, snapshot_id="snap_steps", claim_token=begun["claim_token"],
                                         status="completed")["finished"]
    claim = client.persistence_snapshot_get_resume_claim(handle=store, snapshot_id="snap_steps")["claim"]
    assert claim["status"] == "completed"
    begun = client.approval_resume_begin(handle=store, snapshot_id="snap_settle")
    settled = client.approval_resume_settle(handle=store, snapshot_id="snap_settle", claim_token=begun["claim_token"],
                                            outcome="completed", history=[{"role": "assistant", "content": "done"}])
    assert settled["settled"] and settled["status"] == "completed"
    client.handle_close(handle=store)


def test_context_storage_create_makes_the_directory_in_rust(tmp_path):
    client = ish.IshClient()
    target = tmp_path / "nested" / "context"
    created = client.context_storage_create(storage_dir=str(target))
    assert target.is_dir()
    assert Path(created["path"]).resolve() == target.resolve()

def test_plan_agent_tools_matches_the_markdown_descriptor():
    client = ish.IshClient()
    plan = client.plan_create()["handle"]
    tools = client.plan_agent_tools(handle=plan)["tools"]
    assert [t["name"] for t in tools] == ["update_plan"]
    assert tools[0]["operation"] == "plan.update" and tools[0]["base_payload"]["handle"] == plan
    assert [t["name"] for t in client.plan_markdown(handle=plan)["tools"]] == ["update_plan"]
    client.handle_close(handle=plan)


def test_mcp_server_dispatch_and_complete_result():
    client = ish.IshClient()
    tools = [{"name": "same", "inputSchema": {"type": "object"}}, {"name": "same", "inputSchema": {"type": "object"}}]
    listed = client.mcp_server_dispatch(request={"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, tools=tools)
    assert [t["name"] for t in listed["response"]["result"]["tools"]] == ["same", "same"]  # definition order
    planned = client.mcp_server_dispatch(
        request={"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "same", "arguments": {}}}, tools=tools)
    assert planned["action"] == "call_tool" and planned["callback_id"] == "tool:same"
    done = client.mcp_server_complete_result(id=2, result="first", action=planned)
    assert done["result"]["content"] == [{"type": "text", "text": "first"}]


def test_server_json_body_frames_json():
    body = ish.IshClient().server_json_body(data={"a": 1})
    assert json.loads(body["body"]) == {"a": 1}


def test_sandbox_process_execute_runs_under_rust_limits(tmp_path):
    client = ish.IshClient()
    sandbox = client.sandbox_create(root_dir=str(tmp_path))["handle"]
    result = client.sandbox_process_execute(handle=sandbox, command="echo process-ready")
    assert result["exit_code"] == 0
    assert "process-ready" in result["stdout"]
    import sys

    # Double quotes only, none leading: the command runs under /bin/sh or cmd.exe.
    sleeper = f'{sys.executable} -c "import time; time.sleep(5)"'
    assert client.sandbox_process_execute(handle=sandbox, command=sleeper, timeout_ms=50)["timed_out"] is True
    with pytest.raises(Exception, match="timeout must be greater than zero"):
        client.sandbox_process_execute(handle=sandbox, command="sleep 5", timeout_ms=0)
