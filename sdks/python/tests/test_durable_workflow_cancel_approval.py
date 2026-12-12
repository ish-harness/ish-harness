import asyncio

import pytest

from ish import DurableWorkflow, PersistenceStore
from ish.errors import ApprovalRequiredError


def _graph(store, workflow_id):
    wf = DurableWorkflow.with_persistence_store(store, workflow_id).entry("first")
    return wf.add_step("first", "first").add_step("second", "second").add_edge("first", "second").add_edge("second", "END")


@pytest.mark.asyncio
async def test_cancelling_a_graph_run_during_step_one_stops_before_step_two():
    store = PersistenceStore(mode="Memory")
    started, cancelled, calls = asyncio.Event(), asyncio.Event(), []

    async def handler(name, state):
        calls.append(name)
        if name == "first":
            started.set()
            try:
                await asyncio.sleep(30)
            except asyncio.CancelledError:
                cancelled.set()
                raise
        return state

    wf = _graph(store, "py-graph-cancel")
    task = asyncio.create_task(wf.run_async({}, handler))
    await asyncio.wait_for(started.wait(), 5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    await asyncio.wait_for(cancelled.wait(), 5)
    await asyncio.sleep(0.1)
    assert calls == ["first"]
    store.close()


def _approval_graph(store, workflow_id, raise_on_pending_approval=False):
    wf = DurableWorkflow.with_persistence_store(store, workflow_id).entry("deploy")
    wf.raise_on_pending_approval(raise_on_pending_approval)
    return wf.add_step("deploy", "deploy", requires_approval=True).add_edge("deploy", "END")


@pytest.mark.asyncio
async def test_graph_pending_approval_returns_the_status_unless_raise_on_pending_approval():
    store = PersistenceStore(mode="Memory")

    async def handler(name, state):
        return state

    outcome = await _approval_graph(store, "py-graph-approval").run_async({}, handler)
    assert outcome["status"] == "pending_approval"
    approval = outcome["approval"]

    with pytest.raises(ApprovalRequiredError) as raised:
        await _approval_graph(store, "py-graph-approval-raise", raise_on_pending_approval=True).run_async({}, handler)
    assert raised.value.reason == approval["reason"]
    assert raised.value.snapshot_id.startswith("snap_") or raised.value.snapshot_id
    assert raised.value.action["name"] == "deploy"
    store.close()


@pytest.mark.asyncio
async def test_inline_step_pending_approval_returns_the_status_unless_raise_on_pending_approval():
    store = PersistenceStore(mode="Memory")

    async def deploy(state):
        return state

    def build(workflow_id):
        return DurableWorkflow.with_persistence_store(store, workflow_id).entry("deploy").add_step(
            "deploy", deploy, requires_approval=True).add_edge("deploy", "END")

    outcome = await build("py-inline-approval-status").run_async({})
    assert outcome["status"] == "pending_approval"
    assert outcome["approval"]["action"] == {"name": "deploy", "arguments": {}}

    with pytest.raises(ApprovalRequiredError) as raised:
        await build("py-inline-approval").raise_on_pending_approval(True).run_async({})
    assert raised.value.action["name"] == "deploy"
    assert outcome["approval"]["reason"] == raised.value.reason
    store.close()
