"""Public Python wrappers whose Rust ABI operations were not yet reached."""

from ish.functions import model_supports_temperature
import asyncio
import json

import pytest
from ish.errors import IshError

from ish import (
    AsyncDelegationFleet,
    ContextStore,
    PersistenceStore,
)
from ish.context import ContextCompactor
from ish.context.document import ProgressiveContext
from ish.integrations import ApprovalResumeSession
from ish.integrations.server import HttpServerPolicy
from ish.primitives.agent import RemoteAgent
from ish.primitives.types import ChatMessage


def test_model_supports_temperature_is_answered_by_rust():
    assert model_supports_temperature(model="gpt-4o") is True
    assert model_supports_temperature(model="o1") is False


def test_context_document_inspect_stats_and_clear():
    context = ContextStore()
    context.set("doc", "# Title\nline one\nline two\n")
    inspected = context.inspect_document("doc")
    assert "format=markdown" in inspected
    assert "characters=26" in inspected
    stats = context.document_stats("doc")
    assert stats["format"] == "markdown"
    assert stats["source_characters"] == 26
    assert stats["inspect_calls"] == 1
    context.clear()
    assert "doc" not in context.list_formatted()


def test_progressive_context_document_inspect_stats_and_clear():
    context = ContextStore()
    progressive = ProgressiveContext(context, default_key="manual")
    context.set("manual", "alpha\nbeta\n")
    assert progressive.default_key == "manual"
    assert "format=" in context.inspect_document("manual")
    stats = context.document_stats("manual")
    assert stats["source_characters"] == len("alpha\nbeta\n")
    context.clear()
    assert "manual" not in context.list_formatted()


def test_context_compactor_archives_middle_messages():
    messages = [ChatMessage(role="user", content=f"m{i}") for i in range(10)]
    compacted = ContextCompactor().compact(
        messages=[dict(m) for m in messages], max_messages=4, keep_first=1, keep_last=2
    )
    assert [m["content"] for m in compacted][0] == "m0"
    assert [m["content"] for m in compacted][-2:] == ["m8", "m9"]
    assert len(compacted) == 4
    assert "Context Compaction: 7 messages archived" in compacted[1]["content"]


def test_http_server_policy_frames_and_bodies():
    policy = HttpServerPolicy()
    assert policy.sse_frame(event_type="msg", data={"a": 1}) == 'event: msg\ndata: {"a":1}\n\n'
    assert policy.sse_frame(comment="hi") == ": hi\n\n"
    assert json.loads(policy.json_body({"b": [1, 2]})["body"]) == {"b": [1, 2]}
    assert policy.configure_webhooks()["max_in_flight"] >= 1


def test_approval_resume_session_begin_and_finish_against_persistence():
    logger = PersistenceStore(path=":memory:")
    logger.save_snapshot(snapshot_id="snap-1", payload={
        "snapshot_id": "snap-1", "trace_id": "tr-1", "status": "pending_approval",
        "history_json": "[]", "pending_actions_json": "[{\"id\":\"c1\",\"name\":\"w\",\"arguments\":{}}]",
    })
    session = ApprovalResumeSession("snap-1", persistence=logger)
    state = session.state()
    assert state["revision"] == 1
    assert state["finished"] is False
    assert session.finish(status="completed") is True
    assert logger.get_resume_claim("snap-1")["status"] == "completed"


@pytest.mark.asyncio
async def test_fleet_close_cancels_running_jobs_through_rust():
    gate, started, cancelled = asyncio.Event(), asyncio.Event(), asyncio.Event()

    async def worker(prompt: str) -> str:
        started.set()
        try:
            await gate.wait()
        except asyncio.CancelledError:
            cancelled.set()
            raise
        return prompt

    fleet = AsyncDelegationFleet({"worker": worker})
    tools = {item.name: item for item in fleet.get_tools()}
    text = await tools["launch_subagent"](subagent_name="worker", prompt="p")
    assert "launched in background" in text
    await asyncio.wait_for(started.wait(), 5)
    (job,) = fleet.list()
    assert job["status"] == "running"
    await fleet.close_async()
    await asyncio.wait_for(cancelled.wait(), 5)


@pytest.mark.asyncio
async def test_remote_agent_run_is_dispatched_to_rust():
    with pytest.raises(IshError, match=r"error sending request for url \(http://127\.0\.0\.1:1/run\)"):
        await RemoteAgent("http://127.0.0.1:1", timeout=1).run("hi")
