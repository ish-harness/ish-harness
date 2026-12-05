import asyncio

import pytest
from ish import (
    step,
    SQLiteLogger,
    DurableWorkflow,
)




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
async def test_list_workflow_sequence_is_rust_driven_and_keeps_async_loop_retries_and_replay(tmp_path):
    logger = SQLiteLogger(db_path=str(tmp_path / "sequence.db"))
    caller_loop = asyncio.get_running_loop()
    lock = asyncio.Lock()
    calls = {"first": 0, "second": 0, "retry": 0}

    @step(name="repeat")
    async def first(state):
        assert asyncio.get_running_loop() is caller_loop
        async with lock:
            calls["first"] += 1
        return {**state, "value": state["value"] + 1}

    @step(name="repeat")
    async def second(state):
        assert asyncio.get_running_loop() is caller_loop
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
