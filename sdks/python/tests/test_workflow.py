import asyncio

import pytest
from ish import (
    Agent,
    workflow,
    step,
    ApprovalRequired,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
    WorkflowAdapterPersistence,
    DurableWorkflow,
)


@pytest.mark.asyncio
async def test_workflow_adapter_registered_handle_replays_and_closes():
    from ish import _ish_core

    class Store:
        def __init__(self):
            self.rows = {}

        async def get_step_result(self, workflow_id, step_name, step_key=None):
            return self.rows.get((workflow_id, step_name, step_key))

        async def claim_workflow_step(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            if key in self.rows:
                return False
            await self.save_step_result(**kwargs, status="running")
            return True

        async def save_step_result(self, **kwargs):
            self.rows[(kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])] = {
                **kwargs,
                "input": kwargs.get("input_payload"),
                "output": kwargs.get("output_payload"),
            }

    persistence = WorkflowAdapterPersistence(Store())
    executions = 0

    @step
    async def work(value):
        nonlocal executions
        executions += 1
        return value + 1

    @workflow(name="adapter_handle", persistence=persistence)
    async def run(value):
        return await work(value)

    assert await run.run(3, workflow_id="registered-workflow") == 4
    assert await run.run(3, workflow_id="registered-workflow") == 4
    assert executions == 1
    handle = persistence.handle
    await persistence.close()
    import json
    envelope = json.loads(_ish_core.ish_invoke_json_py(
        "workflow.callback_step.prepare",
        json.dumps({"handle": handle, "workflow_id": "registered-workflow", "step_name": "work", "step_key": "k", "input": {}}),
    ))
    assert envelope["ok"] is False


def test_workflow_decisions_use_shared_rust_policy():
    import json

    from ish import _ish_core

    same_input = '{"args":[1],"kwargs":{}}'
    changed_input = '{"args":[2],"kwargs":{}}'

    replay = json.loads(
        _ish_core.workflow_step_decision_py(
            "completed", same_input, '"saved"', same_input, False
        )
    )
    assert replay == {"decision": "replay", "output": "saved"}

    changed = json.loads(
        _ish_core.workflow_step_decision_py(
            "completed", same_input, '"saved"', changed_input, False
        )
    )
    assert changed == {"decision": "execute"}

    pending = json.loads(
        _ish_core.workflow_step_decision_py(
            "approved", same_input, None, changed_input, True
        )
    )
    assert pending == {"decision": "pending_approval"}

    approved = json.loads(
        _ish_core.workflow_step_decision_py(
            "approved", same_input, None, same_input, True
        )
    )
    assert approved == {"decision": "execute"}

    for status in ("running", "uncertain", "interrupted"):
        unresolved = json.loads(
            _ish_core.workflow_step_decision_py(
                status, same_input, None, same_input, False
            )
        )
        assert unresolved == {"decision": "unresolved", "status": status}

    first_key = _ish_core.workflow_step_cache_key_py(
        "lookup", "stable", '{"args":[1],"kwargs":{}}'
    )
    assert first_key == _ish_core.workflow_step_cache_key_py(
        "lookup", "stable", '{"kwargs":{},"args":[1]}'
    )
    assert first_key != _ish_core.workflow_step_cache_key_py(
        "lookup", "stable", '{"args":[2],"kwargs":{}}'
    )


def test_native_workflow_runs_sync_python_steps_and_compares_json_inputs():
    from ish import _ish_core

    def increment(state):
        return {**state, "count": state["count"] + 1}

    def label(state):
        return {**state, "label": "complete"}

    native = _ish_core.NativeWorkflow([("increment", increment), ("label", label)])
    assert native.run_sync({"count": 2}) == {"count": 3, "label": "complete"}

    assert (
        _ish_core.workflow_step_input_matches_py(
            '{"args":[1],"kwargs":{"a":2}}',
            '{"kwargs":{"a":2},"args":[1]}',
        )
        is True
    )
    assert (
        _ish_core.workflow_step_input_matches_py('{"args":[1]}', '{"args":[2]}')
        is False
    )
    with pytest.raises(ValueError, match="invalid stored workflow input"):
        _ish_core.workflow_step_input_matches_py("{invalid", "{}")


@pytest.mark.asyncio
async def test_repeated_same_named_steps_get_distinct_implicit_positions(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "wf_positions.db"))
    calls = 0

    @step(name="repeat")
    async def repeated(state):
        nonlocal calls
        calls += 1
        return state

    @workflow(persistence=logger)
    async def pipeline(state):
        import asyncio

        await repeated(state, _key="explicit-key")
        first, second = await asyncio.gather(repeated(state), repeated(state))
        assert first == second
        return second

    try:
        for _ in range(2):
            result = await pipeline.run({"same": True}, workflow_id="wf_positions")
            assert result == {"same": True}
        assert calls == 3
        steps = await logger.get_workflow_steps("wf_positions")
        assert sorted({item["step_key"].split(":")[0] for item in steps}) == [
            "explicit-key", "repeat#0", "repeat#1"
        ]
        assert len(steps) == 6
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_list_workflow_sequence_is_rust_driven_and_keeps_async_loop_retries_and_replay(tmp_path):
    from ish.primitives.workflows import current_workflow_id

    logger = SQLiteLogger(db_path=str(tmp_path / "sequence.db"))
    caller_loop = asyncio.get_running_loop()
    lock = asyncio.Lock()
    calls = {"first": 0, "second": 0, "retry": 0}

    @step(name="repeat")
    async def first(state):
        assert asyncio.get_running_loop() is caller_loop
        assert current_workflow_id.get() == "list-sequence"
        async with lock:
            calls["first"] += 1
        return {**state, "value": state["value"] + 1}

    @step(name="repeat")
    async def second(state):
        assert asyncio.get_running_loop() is caller_loop
        assert current_workflow_id.get() == "list-sequence"
        async with lock:
            calls["second"] += 1
        return {**state, "value": state["value"] + 1}

    @step(name="retry", retries=1, backoff_seconds=0)
    async def retry_once(state):
        assert asyncio.get_running_loop() is caller_loop
        async with lock:
            calls["retry"] += 1
            if calls["retry"] == 1:
                raise RuntimeError("retry this callback")
        return {**state, "value": state["value"] + 1}

    workflow = DurableWorkflow([first, second, retry_once], persistence=logger)
    try:
        result = await workflow.run({"value": 0}, workflow_id="list-sequence")
        assert result == {"value": 3}
        assert calls == {"first": 1, "second": 1, "retry": 2}

        replay = await workflow.run({"value": 0}, workflow_id="list-sequence")
        assert replay == result
        assert calls == {"first": 1, "second": 1, "retry": 2}
        rows = await logger.get_workflow_steps("list-sequence")
        # Rust stores explicit memoized-replay markers so operators can see
        # that each completed step was reused without invoking its callback.
        original_steps = [
            row for row in rows
            if not row["snapshot_id"].startswith("memoized_replay_hit_")
        ]
        replay_steps = [
            row for row in rows
            if row["snapshot_id"].startswith("memoized_replay_hit_")
        ]
        assert [row["step_name"] for row in original_steps] == ["repeat", "repeat", "retry"]
        assert [row["step_name"] for row in replay_steps] == ["repeat", "repeat", "retry"]
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_list_workflow_sequence_preserves_step_approval_pause_and_resume(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "sequence_approval.db"))
    callback_calls = 0

    @step(name="approval", requires_approval=True)
    async def approved_step(state):
        nonlocal callback_calls
        callback_calls += 1
        return {**state, "approved": True}

    workflow = DurableWorkflow([approved_step], persistence=logger)
    try:
        with pytest.raises(ApprovalRequired) as pending:
            await workflow.run({"value": 1}, workflow_id="list-sequence-approval")
        assert callback_calls == 0
        result = await workflow.resume(pending.value.snapshot_id, {"value": 1})
        assert result == {"value": 1, "approved": True}
        assert callback_calls == 1
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_list_workflow_sequence_reraises_original_python_callback_error(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "sequence_error.db"))

    class StepFailure(LookupError):
        pass

    @step(name="broken")
    async def broken(_state):
        raise StepFailure("original callback exception")

    workflow = DurableWorkflow([broken], persistence=logger)
    try:
        with pytest.raises(StepFailure, match="original callback exception"):
            await workflow.run({}, workflow_id="list-sequence-error")
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_durable_workflow_memoization(tmp_path):
    db_file = str(tmp_path / "wf_test.db")
    logger = SQLiteLogger(db_path=db_file)

    step_1_executions = 0
    step_2_executions = 0

    @step
    async def step_fetch(user_id: str) -> dict:
        nonlocal step_1_executions
        step_1_executions += 1
        return {"user_id": user_id, "status": "active"}

    @step
    async def step_process(user_data: dict) -> str:
        nonlocal step_2_executions
        step_2_executions += 1
        if step_2_executions == 1:
            # Simulate crash on first attempt
            raise RuntimeError("Simulated crash in step_process!")
        return f"Processed user {user_data['user_id']}"

    @workflow(name="onboarding_flow", persistence=logger)
    async def onboarding_pipeline(user_id: str) -> str:
        user_data = await step_fetch(user_id)
        result = await step_process(user_data)
        return result

    wf_id = "wf_run_001"

    # Attempt 1: Should succeed on step_fetch, then crash on step_process
    with pytest.raises(RuntimeError, match="Simulated crash in step_process!"):
        await onboarding_pipeline.run("user_42", workflow_id=wf_id)

    assert step_1_executions == 1
    assert step_2_executions == 1

    # Verify step_fetch was saved to SQLite step_snapshots table
    step_record = await logger.get_step_result(
        workflow_id=wf_id, step_name="step_fetch"
    )
    assert step_record is not None
    assert step_record["status"] == "completed"
    assert step_record["output"]["user_id"] == "user_42"

    # An errored handler may have completed an external side effect before it
    # raised. The native claim therefore blocks an implicit retry until the
    # operator confirms the old process stopped and the action is safe to retry.
    claims = await logger.get_workflow_execution_claims(wf_id)
    failed_claim = next(
        claim for claim in claims if claim["step_name"] == "step_process"
    )
    assert failed_claim["status"] == "uncertain"
    with pytest.raises(RuntimeError, match="active or unresolved prior execution"):
        await onboarding_pipeline.run("user_42", workflow_id=wf_id)
    assert step_2_executions == 1
    assert (
        await logger.reconcile_workflow_execution_claim(
            wf_id,
            failed_claim["step_name"],
            failed_claim["step_key"],
            resolution="retry",
            process_stopped=True,
            safe_to_retry=True,
        )
        is None
    )

    # After explicit reconciliation, the completed first step remains memoized.
    final_result = await onboarding_pipeline.run("user_42", workflow_id=wf_id)

    assert final_result == "Processed user user_42"
    # CRITICAL TEST: step_1_executions MUST still be 1 (never re-executed!)
    assert step_1_executions == 1
    # step_2_executions should now be 2
    assert step_2_executions == 2


@pytest.mark.asyncio
async def test_workflow_approval_gate(tmp_path):
    db_file = str(tmp_path / "wf_approval.db")
    logger = SQLiteLogger(db_path=db_file)

    step_1_called = 0

    @step
    async def compute_payload(data: str) -> str:
        nonlocal step_1_called
        step_1_called += 1
        return f"payload_{data}"

    @step(requires_approval=True)
    async def execute_transfer(amount: float) -> str:
        return f"Transferred ${amount:.2f}"

    @workflow(name="wire_transfer", persistence=logger)
    async def transfer_workflow(amount: float) -> str:
        p = await compute_payload("acct")
        res = await execute_transfer(amount=amount)
        return f"{p} -> {res}"

    wf_id = "wf_transfer_77"

    # 1. Run workflow: Should pause at execute_transfer
    with pytest.raises(ApprovalRequired) as exc_info:
        await transfer_workflow.run(5000.0, workflow_id=wf_id)

    signal = exc_info.value
    snapshot_id = signal.snapshot_id
    assert snapshot_id.startswith("snap_step_")

    # Step 1 ran once
    assert step_1_called == 1

    # 2. Resume workflow with approval
    result = await transfer_workflow.resume(snapshot_id=snapshot_id, amount=5000.0)
    assert "payload_acct -> Transferred $5000.00" in result

    # Step 1 was memoized on resume (not re-executed!)
    assert step_1_called == 1


@pytest.mark.asyncio
async def test_native_durable_step_cancellation_persists_uncertain_claim(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "wf_cancel.db"))
    entered = asyncio.Event()
    executions = 0

    @step(retries=3, backoff_seconds=0)
    async def wait_for_signal() -> str:
        nonlocal executions
        executions += 1
        entered.set()
        await asyncio.Future()

    @workflow(name="cancelled_native_workflow", persistence=logger)
    async def cancel_workflow() -> str:
        return await wait_for_signal()

    running = asyncio.create_task(cancel_workflow.run(workflow_id="wf_native_cancel"))
    await entered.wait()
    running.cancel()
    with pytest.raises(asyncio.CancelledError):
        await running

    claims = await logger.get_workflow_execution_claims("wf_native_cancel")
    assert len(claims) == 1
    assert claims[0]["status"] == "uncertain"
    assert await cancel_workflow.execution_claims("wf_native_cancel") == claims
    assert executions == 1
    with pytest.raises(RuntimeError, match="active or unresolved prior execution"):
        await cancel_workflow.run(workflow_id="wf_native_cancel")


@pytest.mark.asyncio
async def test_durable_workflow_atomically_claims_step_across_sqlite_handles(tmp_path):
    database = str(tmp_path / "workflow-claim-race.db")
    logger_a = SQLiteLogger(db_path=database)
    logger_b = SQLiteLogger(db_path=database)
    callback_started = asyncio.Event()
    release_callback = asyncio.Event()
    executions = 0

    @step(name="charge")
    async def charge(amount: int) -> dict:
        nonlocal executions
        executions += 1
        callback_started.set()
        await release_callback.wait()
        return {"charged": amount == 5}

    @workflow(name="shared_claim_race", persistence=logger_a)
    async def workflow_a(amount: int) -> dict:
        return await charge(amount, _key="race-key")

    @workflow(name="shared_claim_race", persistence=logger_b)
    async def workflow_b(amount: int) -> dict:
        return await charge(amount, _key="race-key")

    first = asyncio.create_task(workflow_a.run(5, workflow_id="shared-claim-race"))
    try:
        await callback_started.wait()
        with pytest.raises(RuntimeError, match="active or unresolved prior execution"):
            await workflow_b.run(5, workflow_id="shared-claim-race")
        assert executions == 1
        release_callback.set()
        assert await first == {"charged": True}
        assert executions == 1
    finally:
        release_callback.set()
        await logger_a.close()
        await logger_b.close()


@pytest.mark.asyncio
async def test_agent_invoking_durable_workflow(tmp_path):
    db_file = str(tmp_path / "wf_agent.db")
    logger = SQLiteLogger(db_path=db_file)

    step_executed = 0

    @step
    async def process_account(account_id: str) -> str:
        nonlocal step_executed
        step_executed += 1
        return f"Account {account_id} upgraded."

    @workflow(name="upgrade_pipeline", persistence=logger)
    async def upgrade_workflow(account_id: str) -> str:
        return await process_account(account_id)

    mock_model = MockModel(
        [
            ModelResponse(
                content="Upgrading account...",
                tool_calls=[
                    ToolCall(
                        name="upgrade_pipeline", arguments={"account_id": "acc_99"}
                    )
                ],
            ),
            ModelResponse(content="Upgrade completed successfully.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="ops_agent",
        model=mock_model,
        workflows=[upgrade_workflow],
        persistence=logger,
    )

    result = await agent.run("Please upgrade account acc_99")
    assert "Upgrade completed" in result.content
    assert step_executed == 1
    assert result.tool_calls_count == 1


@pytest.mark.asyncio
async def test_workflow_loops_and_repeated_steps(tmp_path):
    """Verifies that executing the same step repeatedly in a loop is properly disambiguated by invocation counter."""
    db_file = str(tmp_path / "wf_loop.db")
    logger = SQLiteLogger(db_path=db_file)

    call_counts = {}

    @step
    async def transform_item(val: int) -> int:
        call_counts[val] = call_counts.get(val, 0) + 1
        return val * 10

    @workflow(name="loop_wf", persistence=logger)
    async def process_batch(items: list[int]) -> list[int]:
        out = []
        for x in items:
            out.append(await transform_item(x))
        return out

    wf_id = "wf_loop_100"
    res1 = await process_batch.run([1, 2, 3], workflow_id=wf_id)
    assert res1 == [10, 20, 30]
    assert call_counts == {1: 1, 2: 1, 3: 1}

    # Re-running the exact same workflow run must memoize all 3 iterations
    res2 = await process_batch.run([1, 2, 3], workflow_id=wf_id)
    assert res2 == [10, 20, 30]
    # No new executions
    assert call_counts == {1: 1, 2: 1, 3: 1}


@pytest.mark.asyncio
async def test_workflow_step_retries_with_backoff(tmp_path):
    """Verifies that transient errors in steps are automatically retried before failing."""
    db_file = str(tmp_path / "wf_retry.db")
    logger = SQLiteLogger(db_path=db_file)

    attempts = 0

    @step(retries=2, backoff_seconds=0.01, backoff_factor=1.0)
    async def flaky_api_call(target: str) -> str:
        nonlocal attempts
        attempts += 1
        if attempts < 3:
            raise ConnectionError("Temporary network blip")
        return f"Connected to {target}"

    @workflow(name="retry_wf", persistence=logger)
    async def retry_pipeline(target: str) -> str:
        return await flaky_api_call(target)

    wf_id = "wf_retry_01"
    res = await retry_pipeline.run("db.prod.internal", workflow_id=wf_id)
    assert res == "Connected to db.prod.internal"
    assert attempts == 3

    # On replay, it should be memoized
    res_cached = await retry_pipeline.run("db.prod.internal", workflow_id=wf_id)
    assert res_cached == "Connected to db.prod.internal"
    assert attempts == 3


@pytest.mark.asyncio
async def test_class_based_workflow_with_branching(tmp_path):
    """Verifies OOP class-based workflows with method descriptors and conditional branching."""
    db_file = str(tmp_path / "wf_class.db")
    logger = SQLiteLogger(db_path=db_file)

    @workflow(name="order_pipeline", persistence=logger)
    class OrderPipeline:
        def __init__(self):
            self.multiplier = 2

        @step
        async def evaluate_risk(self, amount: float) -> str:
            return "high" if amount > 1000.0 else "low"

        @step
        async def fast_track(self, amount: float) -> str:
            return f"Auto-approved ${amount:.2f}"

        @step(requires_approval=True)
        async def manual_review(self, amount: float) -> str:
            return f"Manually cleared ${amount:.2f}"

        async def run(self, amount: float) -> str:
            risk = await self.evaluate_risk(amount)
            # Branching logic in standard Python
            if risk == "high":
                return await self.manual_review(amount)
            else:
                return await self.fast_track(amount)

    # 1. Low risk path (branch A)
    wf_low = "wf_order_low"
    res_low = await OrderPipeline.run(500.0, workflow_id=wf_low)
    assert res_low == "Auto-approved $500.00"

    # 2. High risk path (branch B) -> requires approval
    wf_high = "wf_order_high"
    with pytest.raises(ApprovalRequired) as exc_info:
        await OrderPipeline.run(2500.0, workflow_id=wf_high)

    snap_id = exc_info.value.snapshot_id
    assert snap_id.startswith("snap_step_")

    # Resume branch B
    res_high = await OrderPipeline.resume(snapshot_id=snap_id, amount=2500.0)
    assert res_high == "Manually cleared $2500.00"


@pytest.mark.asyncio
async def test_nested_workflows(tmp_path):
    """Verifies that workflows can call child workflows with hierarchical IDs and step scoping."""
    db_file = str(tmp_path / "wf_nested.db")
    logger = SQLiteLogger(db_path=db_file)

    @step
    async def sub_step(val: int) -> int:
        return val + 10

    @workflow(name="child_flow", persistence=logger)
    async def child_flow(val: int) -> int:
        return await sub_step(val)

    @step
    async def parent_step(val: int) -> int:
        return val * 2

    @workflow(name="parent_flow", persistence=logger)
    async def parent_flow(val: int) -> int:
        p = await parent_step(val)
        c = await child_flow(p)
        return c

    wf_id = "wf_parent_01"
    res = await parent_flow.run(5, workflow_id=wf_id)
    assert res == 20  # (5 * 2) + 10

    # Verify both workflows recorded steps in DB
    parent_steps = await logger.get_workflow_steps(wf_id)
    assert len(parent_steps) == 1
    assert parent_steps[0]["step_name"] == "parent_step"
    parent_claims = await logger.get_workflow_execution_claims(wf_id)
    assert len(parent_claims) == 1
    assert parent_claims[0]["step_name"] == "parent_step"
    assert parent_claims[0]["status"] == "completed"

    all_wfs = await logger.list_workflows()
    wf_ids = [w["workflow_id"] for w in all_wfs]
    assert wf_id in wf_ids
    # There should also be a nested child workflow entry
    assert any(w.startswith(f"{wf_id}/child_flow_") for w in wf_ids)


@pytest.mark.asyncio
async def test_parallel_nodes_fan_out_fan_in(tmp_path):
    """Verifies concurrent parallel steps (fan-out) followed by aggregation (fan-in)."""
    import asyncio

    db_file = str(tmp_path / "wf_parallel.db")
    logger = SQLiteLogger(db_path=db_file)

    @step
    async def fetch_user(user_id: str) -> dict:
        await asyncio.sleep(0.01)
        return {"id": user_id, "name": "Alice"}

    @step
    async def fetch_credit(user_id: str) -> dict:
        await asyncio.sleep(0.01)
        return {"score": 750}

    @step
    async def fetch_fraud_score(user_id: str) -> dict:
        await asyncio.sleep(0.01)
        return {"risk": "low"}

    @step
    async def aggregate_decision(user: dict, credit: dict, fraud: dict) -> str:
        return f"Approved {user['name']}: score={credit['score']}, risk={fraud['risk']}"

    @workflow(name="underwriting", persistence=logger)
    async def underwriting_flow(user_id: str) -> str:
        # Fan-out: Parallel execution of 3 independent steps
        user, credit, fraud = await asyncio.gather(
            fetch_user(user_id),
            fetch_credit(user_id),
            fetch_fraud_score(user_id),
        )
        # Fan-in: Join and aggregate results
        return await aggregate_decision(user, credit, fraud)

    wf_id = "wf_underwrite_123"
    result = await underwriting_flow.run("usr_001", workflow_id=wf_id)
    assert result == "Approved Alice: score=750, risk=low"

    # Verify all 4 steps were logged to the persistence layer
    steps = await logger.get_workflow_steps(wf_id)
    assert len(steps) == 4
    step_names = [s["step_name"] for s in steps]
    assert "fetch_user" in step_names
    assert "fetch_credit" in step_names
    assert "fetch_fraud_score" in step_names
    assert "aggregate_decision" in step_names

    # On replay: All parallel steps must be memoized instantly (0.1ms)
    t0 = asyncio.get_event_loop().time()
    replay_result = await underwriting_flow.run("usr_001", workflow_id=wf_id)
    elapsed = asyncio.get_event_loop().time() - t0

    assert replay_result == result
    # In-memory memoized replay should take significantly less than original sleep delays
    assert elapsed < 0.05


@pytest.mark.asyncio
async def test_parallel_nodes_crash_and_memoized_recovery(tmp_path):
    """Verifies that if one branch of a parallel fan-out fails, completed parallel branches are preserved on restart."""
    import asyncio

    db_file = str(tmp_path / "wf_parallel_crash.db")
    logger = SQLiteLogger(db_path=db_file)

    step_a_executions = 0
    step_b_executions = 0

    @step
    async def branch_a(val: int) -> str:
        nonlocal step_a_executions
        step_a_executions += 1
        return f"A_{val}"

    @step
    async def branch_b(val: int) -> str:
        nonlocal step_b_executions
        await asyncio.sleep(0.02)
        step_b_executions += 1
        if step_b_executions == 1:
            raise RuntimeError("Branch B network failure")
        return f"B_{val}"

    @workflow(name="parallel_crash_wf", persistence=logger)
    async def parallel_flow(val: int) -> list[str]:
        res_a, res_b = await asyncio.gather(
            branch_a(val),
            branch_b(val),
        )
        return [res_a, res_b]

    wf_id = "wf_par_crash_99"

    # Attempt 1: Branch B throws, branch A succeeds
    with pytest.raises(RuntimeError, match="Branch B network failure"):
        await parallel_flow.run(42, workflow_id=wf_id)

    assert step_a_executions == 1
    assert step_b_executions == 1

    claims = await logger.get_workflow_execution_claims(wf_id)
    failed_claim = next(claim for claim in claims if claim["step_name"] == "branch_b")
    assert failed_claim["status"] == "uncertain"
    with pytest.raises(RuntimeError, match="active or unresolved prior execution"):
        await parallel_flow.run(42, workflow_id=wf_id)
    assert step_b_executions == 1
    assert (
        await logger.reconcile_workflow_execution_claim(
            wf_id,
            failed_claim["step_name"],
            failed_claim["step_key"],
            resolution="retry",
            process_stopped=True,
            safe_to_retry=True,
        )
        is None
    )

    # Branch A remains memoized; the reconciled branch can run one time.
    final_res = await parallel_flow.run(42, workflow_id=wf_id)
    assert final_res == ["A_42", "B_42"]
    assert step_a_executions == 1  # Branch A was NOT re-run!
    assert step_b_executions == 2  # Branch B recovered!


@pytest.mark.asyncio
async def test_parallel_bounded_batch_fan_out(tmp_path):
    """Verifies fan-out over a batch of items using asyncio.gather with Semaphore concurrency limiting."""
    import asyncio

    db_file = str(tmp_path / "wf_sem.db")
    logger = SQLiteLogger(db_path=db_file)

    @step
    async def process_task(task_id: int) -> str:
        return f"result_{task_id}"

    @workflow(name="batch_sem_wf", persistence=logger)
    async def batch_workflow(task_ids: list[int]) -> list[str]:
        sem = asyncio.Semaphore(4)

        async def worker(tid: int):
            async with sem:
                return await process_task(tid)

        return await asyncio.gather(*(worker(tid) for tid in task_ids))

    wf_id = "wf_sem_batch_01"
    tasks = list(range(20))
    res = await batch_workflow.run(tasks, workflow_id=wf_id)
    assert len(res) == 20
    assert res[0] == "result_0"
    assert res[19] == "result_19"

    # Replay should instantly memoize all 20 results
    res_cached = await batch_workflow.run(tasks, workflow_id=wf_id)
    assert res_cached == res


@pytest.mark.asyncio
async def test_bound_steps_work_with_custom_persistence_adapter():
    class MemoryPersistence:
        def __init__(self):
            self.steps = {}

        async def initialize(self):
            pass

        async def get_step_result(self, workflow_id, step_name, step_key=None):
            return self.steps.get((workflow_id, step_name, step_key))

        async def claim_workflow_step(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            if key in self.steps:
                return False
            await self.save_step_result(**kwargs, status="running")
            return True

        async def save_step_result(
            self,
            *,
            snapshot_id,
            workflow_id,
            step_name,
            step_key=None,
            status="completed",
            input_payload=None,
            output_payload=None,
            error=None,
            duration_ms=0.0,
        ):
            self.steps[(workflow_id, step_name, step_key)] = {
                "snapshot_id": snapshot_id,
                "workflow_id": workflow_id,
                "step_name": step_name,
                "step_key": step_key,
                "status": status,
                "input": input_payload,
                "output": output_payload,
                "error": error,
                "duration_ms": duration_ms,
            }

    persistence = MemoryPersistence()

    @workflow(name="bound_custom_persistence", persistence=persistence)
    class BoundWorkflow:
        def __init__(self):
            self.offset = 10
            self.executions = 0

        @step
        async def add_offset(self, value):
            self.executions += 1
            return self.offset + value

        async def run(self, value):
            return await self.add_offset(value)

    first = await BoundWorkflow.run(5, workflow_id="wf-bound-custom")
    second = await BoundWorkflow.run(5, workflow_id="wf-bound-custom")

    assert first == second == 15
    assert BoundWorkflow._target_func.__self__.executions == 1


@pytest.mark.asyncio
async def test_custom_persistence_step_cache_is_bound_to_input():
    class MemoryPersistence:
        def __init__(self):
            self.steps = {}

        async def initialize(self):
            pass

        async def get_step_result(self, workflow_id, step_name, step_key=None):
            return self.steps.get((workflow_id, step_name, step_key))

        async def claim_workflow_step(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            if key in self.steps:
                return False
            await self.save_step_result(**kwargs, status="running")
            return True

        async def save_step_result(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            self.steps[key] = {
                **kwargs,
                "input": kwargs.get("input_payload"),
                "output": kwargs.get("output_payload"),
            }

    persistence = MemoryPersistence()
    calls = []

    @step
    async def echo(value):
        calls.append(value)
        return value

    @workflow(name="input_bound_cache", persistence=persistence)
    async def run_workflow():
        first = await echo(1, _key="same-key")
        second = await echo(2, _key="same-key")
        return first, second

    with pytest.raises(RuntimeError, match="different input; use a new step_key"):
        await run_workflow.run(workflow_id="wf-input-bound")
    assert calls == [1]


@pytest.mark.asyncio
async def test_custom_persistence_requires_atomic_workflow_claim_before_callback():
    class LegacyPersistence:
        async def initialize(self):
            pass

        async def get_step_result(self, **kwargs):
            return None

        async def save_step_result(self, **kwargs):
            pass

    calls = 0

    @step
    async def side_effect():
        nonlocal calls
        calls += 1

    @workflow(name="legacy_custom_persistence", persistence=LegacyPersistence())
    async def run_workflow():
        await side_effect()

    with pytest.raises(TypeError, match="must implement atomic claim_workflow_step"):
        await run_workflow.run(workflow_id="wf-legacy-custom")
    assert calls == 0


@pytest.mark.asyncio
async def test_custom_persistence_atomic_claim_blocks_racing_first_executions():
    class AtomicMemoryPersistence:
        def __init__(self):
            self.rows = {}
            self.lock = asyncio.Lock()
            self.read_count = 0
            self.both_read = asyncio.Event()

        async def initialize(self):
            pass

        async def get_step_result(self, workflow_id, step_name, step_key=None):
            row = self.rows.get((workflow_id, step_name, step_key))
            self.read_count += 1
            if self.read_count == 2:
                self.both_read.set()
            await self.both_read.wait()
            return row

        async def claim_workflow_step(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            async with self.lock:
                if key in self.rows:
                    return False
                self.rows[key] = {
                    "snapshot_id": kwargs["snapshot_id"],
                    "status": "running",
                    "input": kwargs["input_payload"],
                }
                return True

        async def save_step_result(self, **kwargs):
            key = (kwargs["workflow_id"], kwargs["step_name"], kwargs["step_key"])
            async with self.lock:
                self.rows[key] = {
                    "snapshot_id": kwargs["snapshot_id"],
                    "status": kwargs["status"],
                    "input": kwargs.get("input_payload"),
                    "output": kwargs.get("output_payload"),
                }

    persistence = AtomicMemoryPersistence()
    callback_started = asyncio.Event()
    callback_release = asyncio.Event()
    calls = 0

    @step
    async def do_side_effect():
        nonlocal calls
        calls += 1
        callback_started.set()
        await callback_release.wait()
        return "done"

    @workflow(name="custom_atomic_claim", persistence=persistence)
    async def run_workflow():
        return await do_side_effect()

    first = asyncio.create_task(run_workflow.run(workflow_id="wf-custom-race"))
    second = asyncio.create_task(run_workflow.run(workflow_id="wf-custom-race"))
    try:
        await asyncio.wait_for(callback_started.wait(), timeout=5)
        done, pending = await asyncio.wait(
            {first, second}, return_when=asyncio.FIRST_COMPLETED, timeout=5
        )
        assert len(done) == 1 and len(pending) == 1
        loser = next(iter(done))
        winner = next(iter(pending))
        result = await asyncio.wait_for(
            asyncio.gather(loser, return_exceptions=True), timeout=5
        )
        assert isinstance(result[0], RuntimeError)
        assert "unresolved execution status 'running'" in str(result[0])
        callback_release.set()
        assert await asyncio.wait_for(winner, timeout=5) == "done"
        assert calls == 1
    finally:
        persistence.both_read.set()
        callback_release.set()
        for task in (first, second):
            if not task.done():
                task.cancel()
        await asyncio.gather(first, second, return_exceptions=True)


@pytest.mark.asyncio
async def test_custom_persistence_awaits_non_coroutine_awaitable_step_result():
    import inspect

    class NonCoroutineAwaitable:
        def __await__(self):
            async def resolve():
                return "resolved by custom awaitable"

            return resolve().__await__()

    class MemoryPersistence:
        _native = None

        def __init__(self):
            self.saved = []

        async def initialize(self):
            pass

        async def get_step_result(self, **kwargs):
            return next(
                (
                    entry
                    for entry in reversed(self.saved)
                    if entry.get("workflow_id") == kwargs["workflow_id"]
                    and entry.get("step_name") == kwargs["step_name"]
                    and entry.get("step_key") == kwargs.get("step_key")
                ),
                None,
            )

        async def claim_workflow_step(self, **kwargs):
            if await self.get_step_result(**kwargs):
                return False
            await self.save_step_result(**kwargs, status="running")
            return True

        async def save_step_result(self, **kwargs):
            self.saved.append(kwargs)

    awaitable = NonCoroutineAwaitable()
    assert inspect.isawaitable(awaitable)
    assert not inspect.iscoroutine(awaitable)
    persistence = MemoryPersistence()

    @step
    def produce_awaitable():
        return awaitable

    @workflow(name="custom_awaitable", persistence=persistence)
    async def run_workflow():
        return await produce_awaitable()

    result = await run_workflow.run(workflow_id="wf-custom-awaitable")

    assert result == "resolved by custom awaitable"
    assert [entry["status"] for entry in persistence.saved] == ["running", "completed"]
    assert persistence.saved[-1]["output_payload"] == result


@pytest.mark.asyncio
async def test_custom_persistence_failure_after_handler_does_not_retry_side_effect():
    class FailingCompletionPersistence:
        _native = None

        def __init__(self):
            self.row = None

        async def initialize(self):
            pass

        async def get_step_result(self, **kwargs):
            return self.row

        async def claim_workflow_step(self, **kwargs):
            if self.row is not None:
                return False
            self.row = {
                "status": "running",
                "input": kwargs.get("input_payload"),
                "snapshot_id": kwargs.get("snapshot_id"),
            }
            return True

        async def save_step_result(self, **kwargs):
            if kwargs["status"] == "completed":
                raise OSError("completion snapshot unavailable")
            self.row = {
                "status": kwargs["status"],
                "input": kwargs.get("input_payload"),
                "output": kwargs.get("output_payload"),
            }

    persistence = FailingCompletionPersistence()
    side_effects = 0

    @step(retries=2, backoff_seconds=0)
    async def charge_card():
        nonlocal side_effects
        side_effects += 1
        return "charged"

    @workflow(name="persistence_failure_after_side_effect", persistence=persistence)
    async def run_workflow():
        return await charge_card()

    with pytest.raises(OSError, match="completion snapshot unavailable"):
        await run_workflow.run(workflow_id="wf-persistence-failure")

    assert side_effects == 1
    assert persistence.row["status"] == "running"
    with pytest.raises(RuntimeError, match="reconcile its external effects"):
        await run_workflow.run(workflow_id="wf-persistence-failure")
    assert side_effects == 1


@pytest.mark.asyncio
async def test_subprocess_crash_claim_reconciles_and_replays_without_handler(tmp_path):
    import asyncio
    import subprocess
    import sys

    database = tmp_path / "workflow_crash.db"
    crash_script = r"""
import os, sys
from ish.integrations.persistence import SQLiteLogger
logger = SQLiteLogger(db_path=sys.argv[1])
def stop_after_claim(_state):
    os._exit(23)
logger._native.run_durable_step(
    "wf_crash", "persisted_effect", "effect-1", '{"id":42}',
    stop_after_claim, False, 0, 0.0, 1.0,
)
"""
    crashed = subprocess.run(
        [sys.executable, "-c", crash_script, str(database)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert crashed.returncode == 23, crashed.stderr

    logger = SQLiteLogger(db_path=str(database))
    claims = await logger.get_workflow_execution_claims("wf_crash")
    assert len(claims) == 1
    assert claims[0]["status"] == "running"
    assert claims[0]["input"] == {"id": 42}

    snapshot_id = await logger.reconcile_workflow_execution_claim(
        "wf_crash",
        "persisted_effect",
        "effect-1",
        resolution="completed",
        output={"receipt": "reconciled"},
        process_stopped=True,
    )
    assert snapshot_id
    callbacks = []
    replay = await asyncio.to_thread(
        logger._native.run_durable_step,
        "wf_crash",
        "persisted_effect",
        "effect-1",
        '{"id":42}',
        lambda _state: callbacks.append("replayed"),
        False,
        0,
        0.0,
        1.0,
    )
    assert replay["output"] == {"receipt": "reconciled"}
    assert callbacks == []
