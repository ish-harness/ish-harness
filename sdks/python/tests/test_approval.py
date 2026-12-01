import asyncio
import pytest
import json
from ish import (
    Agent,
    tool,
    ApprovalRequired,
    AgentResult,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
)


@tool(requires_approval=True)
async def delete_database(db_name: str) -> str:
    """Dangerous action requiring approval."""
    return f"Database '{db_name}' deleted."


@tool(requires_approval=True)
async def approved_once(value: str) -> str:
    approved_calls.append(value)
    return f"done:{value}"


approved_calls = []


@pytest.mark.asyncio
async def test_approved_action_shape_validation_is_rust_owned():
    agent = Agent(model=MockModel([ModelResponse(content="unused")]))
    with pytest.raises(
        ValueError,
        match="approved_actions entries require a string name and object arguments",
    ):
        await agent.run(
            "ignored",
            approved_actions=[{"name": "write_file", "arguments": []}],
        )


@pytest.mark.asyncio
async def test_rust_resume_inspection_reports_drift_before_claiming(tmp_path):
    source = tmp_path / "source.txt"
    source.write_text("current")
    logger = SQLiteLogger(db_path=str(tmp_path / "inspect.db"))
    snapshot_id = "snap_environment_inspect"
    await logger.save_snapshot(
        snapshot_id=snapshot_id,
        status="pending_approval",
        trace_id="tr_environment_inspect",
        history_json="[]",
        pending_actions_json=json.dumps(
            [{"id": "call-1", "name": "write", "arguments": {}}]
        ),
        environment_json=json.dumps({"file_hashes": {"source.txt": "old-hash"}}),
    )

    inspection = json.loads(
        logger._native.inspect_approval_resume(
            snapshot_id, True, "raise", str(tmp_path)
        )
    )
    assert inspection["blocked"] is True
    assert inspection["drift"]["source.txt"][0] == "old-hash"
    assert inspection["drift"]["source.txt"][1] != "old-hash"
    assert await logger.get_approval_resume_claim(snapshot_id) is None


@pytest.mark.asyncio
async def test_approval_gate_pause_and_resume(tmp_path):
    db_file = str(tmp_path / "approval.db")
    logger = SQLiteLogger(db_path=db_file)

    mock_model = MockModel(
        [
            ModelResponse(
                content="Deleting database...",
                tool_calls=[
                    ToolCall(name="delete_database", arguments={"db_name": "prod_db"})
                ],
            ),
            ModelResponse(
                content="Database operation successfully completed.",
                tool_calls=[],
            ),
        ]
    )

    agent = Agent(
        name="admin_bot",
        model=mock_model,
        tools=[delete_database],
        persistence=logger,
    )

    # 1. Execution should raise ApprovalRequired due to requires_approval
    with pytest.raises(ApprovalRequired) as exc_info:
        await agent.run("Please delete prod_db")

    signal = exc_info.value
    snapshot_id = signal.snapshot_id
    assert snapshot_id.startswith("snap_")

    # 2. State snapshot should be saved in DB
    snap = await logger.get_snapshot(snapshot_id)
    assert snap is not None
    assert snap["status"] == "pending_approval"

    # 3. Resume the agent with manual approval
    resume_result = await agent.resume(snapshot_id=snapshot_id, approved=True)
    assert resume_result.content == "Database operation successfully completed."


@pytest.mark.asyncio
async def test_resume_history_uses_rust_unknown_tool_formatting(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "unknown-tool-resume.db"))
    snapshot_id = "snap_unknown_tool_resume"
    await logger.save_snapshot(
        snapshot_id=snapshot_id,
        snapshot_data={"snapshot_id": snapshot_id},
        status="pending_approval",
        trace_id="tr_unknown_tool_resume",
        history_json=json.dumps([{"role": "user", "content": "continue"}]),
        pending_actions_json=json.dumps(
            [{"id": "call_missing", "name": "missing_tool", "arguments": {}}]
        ),
    )
    agent = Agent(
        model=MockModel([ModelResponse(content="continued", tool_calls=[])]),
        persistence=logger,
    )

    result = await agent.resume(snapshot_id, verify_environment=False)

    saved = await logger.get_snapshot(snapshot_id)
    history = json.loads(saved["history_json"])
    assert result.content == "continued"
    assert history[-1] == {
        "role": "tool",
        "name": "missing_tool",
        "tool_call_id": "call_missing",
        "content": "Unknown tool 'missing_tool'",
    }
    assert (await logger.get_approval_resume_claim(snapshot_id))["status"] == "completed"


@pytest.mark.asyncio
async def test_run_scoped_approved_actions_are_consumed_by_rust():
    approved_calls.clear()
    agent = Agent(
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="approved_once", arguments={"value": "x"})
                    ],
                ),
                ModelResponse(content="done"),
            ]
        ),
        tools=[approved_once],
    )
    result = await agent.run(
        "Run the approved action",
        approved_actions=[{"name": "approved_once", "arguments": {"value": "x"}}],
    )
    assert result.content == "done"
    assert approved_calls == ["x"]


@pytest.mark.asyncio
async def test_agent_accepts_raw_structured_output_schema_and_retry_override():
    agent = Agent(
        model=MockModel([ModelResponse(content='{"answer":42}')]),
        structured_output_schema={
            "type": "object",
            "properties": {"answer": {"type": "integer"}},
            "required": ["answer"],
            "additionalProperties": False,
        },
        structured_output_retries=0,
    )
    result = await agent.run("Return a typed result")
    assert result.content == '{"answer":42}'


@pytest.mark.asyncio
@pytest.mark.parametrize("retry_override", [-1, 6])
async def test_structured_output_retry_bounds_are_normalized_by_rust(retry_override):
    model = MockModel(
        [
            ModelResponse(content='{"answer":42}'),
            ModelResponse(content='{"answer":"ok"}'),
        ]
    )
    agent = Agent(
        model=model,
        structured_output_schema={
            "type": "object",
            "properties": {"answer": {"type": "string"}},
            "required": ["answer"],
        },
        structured_output_retries=retry_override,
    )

    result = await agent.run("Return a typed result")

    assert result.content == '{"answer":"ok"}'
    assert model.index == 2


@pytest.mark.asyncio
async def test_non_object_structured_schema_uses_rust_configuration_error():
    agent = Agent(model=MockModel([]), structured_output_schema="not-an-object")

    with pytest.raises(
        RuntimeError,
        match="StructuredOutputConfigurationError: structured_output_schema must be a JSON object",
    ):
        await agent.run("Return a typed result")


@pytest.mark.asyncio
async def test_resume_that_requests_another_approval_persists_next_snapshot(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "reapproval.db"))
    assert hasattr(logger._native, "persist_approval_reapproval")
    agent = Agent(
        name="reapproval-agent",
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="delete_database", arguments={"db_name": "first"})
                    ],
                ),
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="delete_database", arguments={"db_name": "second"}
                        )
                    ],
                ),
            ]
        ),
        tools=[delete_database],
        persistence=logger,
    )

    with pytest.raises(ApprovalRequired) as first_pause:
        await agent.run("delete the first database")

    with pytest.raises(ApprovalRequired) as second_pause:
        await agent.resume(first_pause.value.snapshot_id, verify_environment=False)

    assert second_pause.value.snapshot_id != first_pause.value.snapshot_id
    next_snapshot = await logger.get_snapshot(second_pause.value.snapshot_id)
    assert next_snapshot["status"] == "pending_approval"
    assert (
        json.loads(next_snapshot["pending_actions_json"])[0]["arguments"]["db_name"]
        == "second"
    )
    claim = await logger.get_approval_resume_claim(first_pause.value.snapshot_id)
    assert claim["status"] == "completed"


@pytest.mark.asyncio
async def test_concurrent_agent_resume_only_executes_approved_action_once(tmp_path):
    approved_calls.clear()
    logger = SQLiteLogger(db_path=str(tmp_path / "concurrent-resume.db"))
    agent = Agent(
        name="resume-race",
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="approved_once", arguments={"value": "payload"})
                    ],
                ),
                ModelResponse(content="continued", tool_calls=[]),
            ]
        ),
        tools=[approved_once],
        persistence=logger,
    )
    with pytest.raises(ApprovalRequired) as exc:
        await agent.run("pause")
    snapshot_id = exc.value.snapshot_id

    outcomes = await asyncio.gather(
        agent.resume(snapshot_id), agent.resume(snapshot_id), return_exceptions=True
    )
    assert sum(isinstance(value, AgentResult) for value in outcomes) == 1
    failures = [value for value in outcomes if isinstance(value, Exception)]
    assert len(failures) == 1
    assert isinstance(failures[0], RuntimeError)
    assert approved_calls == ["payload"]


def test_resume_plan_deduplicates_actions_already_recorded_in_history():
    from ish import _ish_core

    snapshot = {
        "snapshot_id": "snap_replay",
        "trace_id": "tr_replay",
        "status": "resumed",
        "step_index": 3,
        "history_json": json.dumps(
            [
                {
                    "role": "tool",
                    "tool_call_id": "call_1",
                    "name": "write",
                    "content": "done",
                }
            ]
        ),
        "pending_actions_json": json.dumps(
            [{"id": "call_1", "name": "write", "arguments": {"path": "x"}}]
        ),
    }
    plan = json.loads(_ish_core.plan_agent_resume_py(json.dumps(snapshot)))

    assert plan["actions"] == []
    assert plan["history"][0]["tool_call_id"] == "call_1"
    assert plan["step_index"] == 3


def test_transactional_approval_intent_returns_completed_result_without_replay(
    tmp_path,
):
    db_path = str(tmp_path / "intent.db")
    logger = SQLiteLogger(db_path=db_path)
    calls = []
    params = {
        "intent_id": "approval:snapshot:call",
        "step_id": "call",
        "idempotency_key": "approval:snapshot:call",
        "tool_name": "delete_database",
        "arguments": {"db_name": "prod_db"},
        "capability_tier": "Neither",
    }

    first = logger.execute_transactional_side_effect_sync(
        **params,
        execute_fn=lambda args: calls.append(args["db_name"]) or "deleted",
    )
    # A fresh SQLite connection models a restarted worker resuming the snapshot.
    reopened_logger = SQLiteLogger(db_path=db_path)
    replay = reopened_logger.execute_transactional_side_effect_sync(
        **params,
        execute_fn=lambda _args: calls.append("replayed") or "wrong result",
    )

    assert first == replay == "deleted"
    assert calls == ["prod_db"]


@pytest.mark.asyncio
async def test_approval_snapshot_uses_invocation_registers_not_runner_latest():
    class SnapshotCapture:
        def __init__(self):
            self.snapshot = None

        async def save_snapshot(self, **kwargs):
            self.snapshot = kwargs

    persistence = SnapshotCapture()
    agent = Agent(
        name="approval_snapshot",
        model=MockModel([]),
        persistence=persistence,
    )
    # Simulate another overlapping invocation having since replaced the
    # runner's most recent public register view.
    agent.runner.source_data = {"record": "later invocation"}
    agent.runner.inherited_source_data = {"parent": "later invocation"}
    signal = ApprovalRequired(
        "needs confirmation",
        "snap_invocation",
        ToolCall(name="delete_database", arguments={"db_name": "prod_db"}, id="call-1"),
    )
    signal.source_data = {"record": "approving invocation"}
    signal.inherited_source_data = {"parent": "approving invocation"}

    await agent._persist_approval(signal, "tr_approval", [])

    import json

    assert json.loads(persistence.snapshot["source_data_json"]) == {
        "record": "approving invocation"
    }
    assert json.loads(persistence.snapshot["inherited_source_data_json"]) == {
        "parent": "approving invocation"
    }


@pytest.mark.asyncio
async def test_approval_resume_claim_is_one_shot_across_logger_instances(tmp_path):
    db_path = str(tmp_path / "resume-claim.db")
    first = SQLiteLogger(db_path=db_path)
    second = SQLiteLogger(db_path=db_path)
    await first.save_snapshot("snap_claim", status="pending_approval")

    (_, revision) = await first.get_snapshot_with_revision("snap_claim")
    await second.save_snapshot("snap_claim", status="pending_approval", refreshed=True)
    assert (
        await first.claim_approval_resume("snap_claim", revision, "stale-owner")
        is False
    )
    (_, revision) = await first.get_snapshot_with_revision("snap_claim")
    assert await first.claim_approval_resume("snap_claim", revision, "owner-a") is True
    assert (
        await second.claim_approval_resume("snap_claim", revision, "owner-b") is False
    )
    with pytest.raises(RuntimeError):
        await second.save_snapshot(
            "snap_claim", status="pending_approval", overwritten=True
        )
    rejected_save = await first.save_snapshot_claimed(
        "snap_claim", revision + 1, "owner-a", status="resumed"
    )
    assert rejected_save == {"saved": False, "revision": None}
    saved = await first.save_snapshot_claimed(
        "snap_claim", revision, "owner-a", status="resumed"
    )
    assert saved == {"saved": True, "revision": revision + 1}
    next_revision = saved["revision"]
    assert (
        await second.finish_approval_resume("snap_claim", "owner-b", "completed")
        is False
    )
    assert (
        await first.finish_approval_resume("snap_claim", "owner-a", "completed") is True
    )
    assert (
        await second.claim_approval_resume("snap_claim", next_revision, "owner-c")
        is False
    )


@pytest.mark.asyncio
async def test_approval_resume_claim_reconciliation_requires_operator_assertions(
    tmp_path,
):
    logger = SQLiteLogger(db_path=str(tmp_path / "resume-reconcile.db"))
    await logger.save_snapshot("snap_reconcile", status="pending_approval")
    _, revision = await logger.get_snapshot_with_revision("snap_reconcile")
    assert await logger.claim_approval_resume("snap_reconcile", revision, "owner")
    assert await logger.finish_approval_resume("snap_reconcile", "owner", "uncertain")

    claim = await logger.get_approval_resume_claim("snap_reconcile")
    assert claim["status"] == "uncertain"
    assert await logger.reconcile_approval_resume("snap_reconcile", "retry") is False
    assert (
        await logger.reconcile_approval_resume(
            "snap_reconcile", "retry", process_stopped=True
        )
        is False
    )
    assert (
        await logger.reconcile_approval_resume(
            "snap_reconcile",
            "not-a-resolution",
            process_stopped=True,
            safe_to_retry=True,
        )
        is False
    )
    assert await logger.reconcile_approval_resume(
        "snap_reconcile", "retry", process_stopped=True, safe_to_retry=True
    )
    assert (await logger.get_approval_resume_claim("snap_reconcile"))[
        "status"
    ] == "retry_authorized"


@pytest.mark.asyncio
async def test_subprocess_crash_during_approved_callback_requires_reconciliation(
    tmp_path,
):
    import subprocess
    import sys

    database = tmp_path / "approval-resume-crash.db"
    marker = tmp_path / "external-effect.txt"
    logger = SQLiteLogger(db_path=str(database))
    agent = Agent(
        name="approval-crash",
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="delete_database", arguments={"db_name": "prod_db"}
                        )
                    ],
                )
            ]
        ),
        tools=[delete_database],
        persistence=logger,
    )
    with pytest.raises(ApprovalRequired) as paused:
        await agent.run("delete prod_db")
    snapshot_id = paused.value.snapshot_id

    crash_script = r"""
import asyncio, os, sys
from pathlib import Path
from ish import Agent, MockModel, SQLiteLogger, tool

@tool(requires_approval=True)
async def delete_database(db_name: str) -> str:
    Path(sys.argv[3]).write_text(db_name)
    os._exit(27)

agent = Agent(
    name="approval-crash",
    model=MockModel([]),
    tools=[delete_database],
    persistence=SQLiteLogger(db_path=sys.argv[1]),
)
asyncio.run(agent.resume(sys.argv[2], approved=True, verify_environment=False))
"""
    crashed = subprocess.run(
        [sys.executable, "-c", crash_script, str(database), snapshot_id, str(marker)],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert crashed.returncode == 27, crashed.stderr
    assert marker.read_text() == "prod_db"

    claim = await logger.get_approval_resume_claim(snapshot_id)
    assert claim["status"] == "running"
    # The process stopped after the external callback began but before the
    # snapshot CAS and claim finalization. The operator must inspect the effect
    # and consume the claim rather than replaying the action automatically.
    assert await agent.reconcile_resume(snapshot_id, "completed", process_stopped=True)
    assert (await logger.get_approval_resume_claim(snapshot_id))[
        "status"
    ] == "completed"
