from mock_model import MockModel
import asyncio
import pytest
import json
from ish import (
    Agent,
    tool,
    ApprovalRequired,
    AgentResult,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
)


@tool(requires_approval=True, name='delete_database', description='Dangerous action requiring approval.')
async def delete_database(db_name: str) -> str:
    """Dangerous action requiring approval."""
    return f"Database '{db_name}' deleted."


@tool(requires_approval=True, name='approved_once', description='Test helper for approved_once.')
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
