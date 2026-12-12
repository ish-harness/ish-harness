import asyncio

import pytest
from ish.errors import HostCallbackFailedError, IshError
from ish import (
    PersistenceStore,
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
    with pytest.raises(IshError, match="invalid stored workflow input: key must be a string at line 1 column 2"):
        _ish_core.workflow_step_input_matches_py("{invalid", "{}")




@pytest.mark.asyncio
async def test_graph_workflow_is_rust_driven_and_keeps_async_loop_retries_and_replay(tmp_path):
    store = PersistenceStore(path=str(tmp_path / "sequence.db"))
    caller_loop = asyncio.get_running_loop()
    lock = asyncio.Lock()
    calls = {"first": 0, "second": 0, "retry": 0}

    async def first(state):
        assert asyncio.get_running_loop() is caller_loop
        async with lock:
            calls["first"] += 1
        return {**state, "value": state["value"] + 1}

    async def second(state):
        assert asyncio.get_running_loop() is caller_loop
        async with lock:
            calls["second"] += 1
        return {**state, "value": state["value"] + 1}

    async def retry_once(state):
        assert asyncio.get_running_loop() is caller_loop
        async with lock:
            calls["retry"] += 1
            if calls["retry"] == 1:
                raise RuntimeError("retry this callback")
        return {**state, "value": state["value"] + 1}

    def graph():
        workflow = DurableWorkflow.with_persistence_store(store, "graph-sequence").entry("first")
        workflow.add_step("first", first).add_step("second", second)
        return workflow.add_edge("first", "second").add_edge("second", "END")

    try:
        result = await graph().run_async({"value": 0})
        assert result["state"] == {"value": 2}
        replay = await graph().run_async({"value": 0})
        assert replay["state"] == result["state"]
        assert calls == {"first": 1, "second": 1, "retry": 0}
        rows = store.get_workflow_steps(workflow_id="graph-sequence")["steps"]
        # Rust stores explicit memoized-replay markers so operators can see
        # that each completed step was reused without invoking its callback.
        original_steps = [row for row in rows if not row["snapshot_id"].startswith("memoized_replay_hit_")]
        replay_steps = [row for row in rows if row["snapshot_id"].startswith("memoized_replay_hit_")]
        assert [row["step_name"] for row in original_steps] == ["first", "second"]
        assert [row["step_name"] for row in replay_steps] == ["first", "second"]

        # Rust's retry policy re-runs a failed host step on the caller loop; a completed step replays.
        retry = DurableWorkflow.with_persistence_store(store, "graph-sequence")
        done = await retry.run_host_step_async("retry", "retry-1", retry_once, input={"value": 2}, retries=1, backoff_seconds=0)
        assert done["output"] == {"value": 3}
        again = await retry.run_host_step_async("retry", "retry-1", retry_once, input={"value": 2}, retries=1, backoff_seconds=0)
        assert again["output"] == {"value": 3}
        assert calls["retry"] == 2
    finally:
        store.close()




@pytest.mark.asyncio
async def test_graph_workflow_reports_original_python_callback_error_as_cause(tmp_path):
    store = PersistenceStore(path=str(tmp_path / "sequence_error.db"))

    class StepFailure(LookupError):
        pass

    original = StepFailure("original callback exception")

    async def broken(_state):
        raise original

    workflow = DurableWorkflow.with_persistence_store(store, "graph-error").entry("broken")
    workflow.add_step("broken", broken).add_edge("broken", "END")
    try:
        with pytest.raises(HostCallbackFailedError, match="^original callback exception$") as raised:
            await workflow.run_async({})
        assert raised.value.__cause__ is original
    finally:
        store.close()


@pytest.mark.asyncio
async def test_subprocess_crash_claim_reconciles_and_replays_without_handler(tmp_path):
    import asyncio
    import subprocess
    import sys

    database = tmp_path / "workflow_crash.db"
    crash_script = r"""
import os, sys
import asyncio
from ish import DurableWorkflow
workflow = DurableWorkflow("wf_crash", path=sys.argv[1])
def stop_after_claim(_state):
    os._exit(23)
asyncio.run(workflow.run_host_step_async("persisted_effect", "effect-1", stop_after_claim, input={"id": 42}))
"""
    crashed = subprocess.run(
        [sys.executable, "-c", crash_script, str(database)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert crashed.returncode == 23, crashed.stderr

    workflow = DurableWorkflow("wf_crash", path=str(database))
    claims = workflow.execution_claims()
    assert len(claims) == 1
    assert claims[0]["status"] == "running"
    assert claims[0]["input"] == {"id": 42}

    reconciled = workflow.reconcile_claim(
        "persisted_effect", "effect-1", "completed", True, output={"receipt": "reconciled"})
    assert reconciled["resolved"]
    callbacks = []
    replay = await workflow.run_host_step_async(
        "persisted_effect", "effect-1", lambda _state: callbacks.append("replayed"), input={"id": 42})
    assert replay["output"] == {"receipt": "reconciled"}
    assert callbacks == []
    workflow.close()
