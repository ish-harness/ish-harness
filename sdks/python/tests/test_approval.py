from ish import AgentRequest
from mock_model import host_model, with_request, MockModel
import asyncio
import pytest
import json
from ish.errors import IshError
from ish import (
    Agent,
    tool,
    ApprovalRequiredError,
    AgentResult,
    ModelResponse,
    PersistenceStore,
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
    agent = Agent(request=AgentRequest(model_provider=host_model(MockModel([ModelResponse(content="unused")]))))
    # Rust's agent.run refuses the shape (the same error in every SDK).
    with pytest.raises(
        IshError,
        match="approved_actions entries require a string name and object arguments",
    ):
        await with_request(agent, approved_actions=[{"name": "write_file", "arguments": []}]).run_async("ignored")


@pytest.mark.asyncio
async def test_rust_resume_inspection_reports_drift_before_claiming(tmp_path):
    source = tmp_path / "source.txt"
    source.write_text("current")
    logger = PersistenceStore(path=str(tmp_path / "inspect.db"))
    snapshot_id = "snap_environment_inspect"
    logger.save_snapshot(
        snapshot_id=snapshot_id,
        payload={
            "status": "pending_approval",
            "trace_id": "tr_environment_inspect",
            "history_json": "[]",
            "pending_actions_json": json.dumps(
                [{"id": "call-1", "name": "write", "arguments": {}}]
            ),
            "environment_json": json.dumps({"file_hashes": {"source.txt": "old-hash"}}),
        },
    )

    from ish import _kernel

    inspection = _kernel.call(
        "approval.resume.inspect",
        {
            "handle": logger.handle,
            "snapshot_id": snapshot_id,
            "verify_environment": True,
            "on_drift": "raise",
            "base_dir": str(tmp_path),
        },
    )
    assert inspection["blocked"] is True
    assert inspection["drift"]["source.txt"][0] == "old-hash"
    assert inspection["drift"]["source.txt"][1] != "old-hash"
    assert logger.get_resume_claim(snapshot_id) is None






@pytest.mark.asyncio
async def test_run_scoped_approved_actions_are_consumed_by_rust():
    approved_calls.clear()
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="approved_once", arguments={"value": "x"})
                    ],
                ),
                ModelResponse(content="done"),
            ]
        )),
        tools=[approved_once],
    ))
    result = await with_request(agent, approved_actions=[{"name": "approved_once", "arguments": {"value": "x"}}]).run_async("Run the approved action")
    assert result.content == "done"
    assert approved_calls == ["x"]


@pytest.mark.asyncio
async def test_agent_accepts_raw_structured_output_schema_and_retry_override():
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel([ModelResponse(content='{"answer":42}')])),
        structured_output_schema={
            "type": "object",
            "properties": {"answer": {"type": "integer"}},
            "required": ["answer"],
            "additionalProperties": False,
        },
        structured_output_retries=0,
    ))
    result = await agent.run_async("Return a typed result")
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
    agent = Agent(request=AgentRequest(
        model_provider=host_model(model),
        structured_output_schema={
            "type": "object",
            "properties": {"answer": {"type": "string"}},
            "required": ["answer"],
        },
        structured_output_retries=retry_override,
    ))

    result = await agent.run_async("Return a typed result")

    assert result.content == '{"answer":"ok"}'
    assert model.index == 2


@pytest.mark.asyncio
async def test_non_object_structured_schema_uses_rust_configuration_error():
    agent = Agent(request=AgentRequest(model_provider=host_model(MockModel([])), structured_output_schema="not-an-object"))

    with pytest.raises(
        RuntimeError,
        match="StructuredOutputConfigurationError: structured_output_schema must be a JSON object",
    ):
        await agent.run_async("Return a typed result")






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


async def test_transactional_approval_intent_returns_completed_result_without_replay(
    tmp_path,
):
    db_path = str(tmp_path / "intent.db")
    logger = PersistenceStore(path=db_path)
    calls = []
    params = {
        "intent_id": "approval:snapshot:call",
        "step_id": "call",
        "idempotency_key": "approval:snapshot:call",
        "tool_name": "delete_database",
        "arguments": {"db_name": "prod_db"},
        "capability_tier": "Neither",
    }

    from ish import TransactionalSideEffect

    first = await TransactionalSideEffect(logger).execute_async(
        **params,
        execute=lambda args: calls.append(args["db_name"]) or "deleted",
    )
    # A fresh SQLite connection models a restarted worker resuming the snapshot.
    reopened_logger = PersistenceStore(path=db_path)
    replay = await TransactionalSideEffect(reopened_logger).execute_async(
        **params,
        execute=lambda _args: calls.append("replayed") or "wrong result",
    )

    assert first == replay == "deleted"
    assert calls == ["prod_db"]




def test_approval_resume_claim_is_one_shot_across_logger_instances(tmp_path):
    db_path = str(tmp_path / "resume-claim.db")
    first = PersistenceStore(path=db_path)
    second = PersistenceStore(path=db_path)
    first.save_snapshot(snapshot_id="snap_claim", payload={"status": "pending_approval"})

    revision = first.get_snapshot("snap_claim")["revision"]
    second.save_snapshot(
        snapshot_id="snap_claim", payload={"status": "pending_approval", "refreshed": True}
    )
    assert first.claim_resume("snap_claim", "stale-owner", revision) is False
    revision = first.get_snapshot("snap_claim")["revision"]
    assert first.claim_resume("snap_claim", "owner-a", revision) is True
    assert second.claim_resume("snap_claim", "owner-b", revision) is False
    with pytest.raises(RuntimeError):
        second.save_snapshot(
            snapshot_id="snap_claim", payload={"status": "pending_approval", "overwritten": True}
        )
    rejected_save = first.save_snapshot_claimed(
        "snap_claim", revision + 1, "owner-a", {"status": "resumed"}
    )
    assert rejected_save == {"saved": False, "revision": None}
    saved = first.save_snapshot_claimed("snap_claim", revision, "owner-a", {"status": "resumed"})
    assert saved == {"saved": True, "revision": revision + 1}
    next_revision = saved["revision"]
    assert second.finish_resume("snap_claim", "owner-b", "completed") is False
    assert first.finish_resume("snap_claim", "owner-a", "completed") is True
    assert second.claim_resume("snap_claim", "owner-c", next_revision) is False


def test_approval_resume_claim_reconciliation_requires_operator_assertions(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "resume-reconcile.db"))
    logger.save_snapshot(snapshot_id="snap_reconcile", payload={"status": "pending_approval"})
    revision = logger.get_snapshot("snap_reconcile")["revision"]
    assert logger.claim_resume("snap_reconcile", "owner", revision)
    assert logger.finish_resume("snap_reconcile", "owner", "uncertain")

    claim = logger.get_resume_claim("snap_reconcile")
    assert claim["status"] == "uncertain"
    assert logger.reconcile_resume("snap_reconcile", "retry", False) is False
    assert logger.reconcile_resume("snap_reconcile", "retry", True) is False
    # An unknown resolution is refused by Rust (invalid_argument), never a silent no-op.
    with pytest.raises(IshError) as refused:
        logger.reconcile_resume("snap_reconcile", "not-a-resolution", True, safe_to_retry=True)
    assert refused.value.code == "invalid_argument"
    assert logger.reconcile_resume("snap_reconcile", "retry", True, safe_to_retry=True)
    assert logger.get_resume_claim("snap_reconcile")["status"] == "retry_authorized"


async def test_an_approval_pause_is_persisted_and_loadable_by_snapshot_id(tmp_path):
    # 0.1.0 saved the pause; 0.1.1 and 0.1.2 returned a snapshot_id that get_snapshot could not find.
    @tool(requires_approval=True)
    async def restart_cluster(cluster_name: str) -> str:
        """Restart a cluster."""
        return f"restarted {cluster_name}"

    logger = PersistenceStore(path=str(tmp_path / "pause.db"))
    agent = Agent(request=AgentRequest(
        agent_name="ops",
        model_provider=host_model(MockModel([ModelResponse(tool_calls=[ToolCall(id="call-restart", name="restart_cluster", arguments={"cluster_name": "prod"})])])),
        tools=[restart_cluster],
        persistence_handle=logger,
    ))
    with pytest.raises(ApprovalRequiredError) as gate:
        await agent.run_async("restart prod")
    snapshot = logger.get_snapshot(gate.value.snapshot_id)
    assert snapshot is not None
    payload = snapshot["payload"]
    assert payload["status"] == "pending_approval"
    assert json.loads(payload["pending_actions_json"])[0]["name"] == "restart_cluster"
