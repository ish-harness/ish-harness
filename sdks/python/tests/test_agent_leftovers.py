"""The agent surface every SDK exposes the same way (sdks/conformance cases agent_*): per-run `history`, `workflows`,
the resume claim on the agent's persistence store, the SSE stream and the client's stream_with_policy[_async]."""
from ish import AgentRequest

import asyncio
import json

import pytest

from ish import (
    Agent,
    ApprovalResumeSession,
    ChatMessage,
    HostModelProvider,
    IshClient,
    ModelResponse,
    PersistenceStore,
    ToolCall,
    Workflow,
    tool,
    workflow,
)
from ish.errors import BlockingCallInAsyncContextError, IshError
from mock_model import host_model, host_of, with_request

VALUE = {"type": "object", "properties": {"value": {"type": "string"}}}


def scripted(responses, requests=None, synchronous=False):
    requests = [] if requests is None else requests

    def answer(request):
        requests.append(request)
        return responses[len(requests) - 1] if len(requests) <= len(responses) else ModelResponse(content="done")

    async def generate(request):
        return answer(request)
    return HostModelProvider(answer if synchronous else generate)


def call(name, value):
    return ModelResponse(content=None, tool_calls=[ToolCall(id="call_1", name=name, arguments={"value": value})])


@pytest.mark.asyncio
async def test_run_and_stream_take_the_agent_run_history_field():
    requests = []
    history = [ChatMessage(role="user", content="earlier question"), ChatMessage(role="assistant", content="earlier answer")]
    agent = Agent(request=AgentRequest(agent_name="history", model_provider=host_model(scripted([ModelResponse(content="continued")] * 2, requests))))
    assert (await with_request(agent, history=history).run_async("and now?")).content == "continued"
    events = [event.event_type async for event in with_request(agent, history=history).stream_async("and now?")]
    assert events[-1] == "done"
    for request in requests:
        assert [(m.role, m.content) for m in request.messages if m.role != "system"] == [
            ("user", "earlier question"), ("assistant", "earlier answer"), ("user", "and now?")]
    with pytest.raises(TypeError):
        await agent.run_async("and now?", existing_history=history)


@pytest.mark.asyncio
async def test_stream_sse_takes_streams_options_and_frames_each_event():
    requests = []
    agent = Agent(request=AgentRequest(agent_name="sse", model_provider=host_model(scripted([ModelResponse(content="continued")], requests))))
    frames = [frame async for frame in with_request(agent, history=[ChatMessage(role="user", content="before")]).stream_sse_async("and now?")]
    assert [m.content for m in requests[0].messages if m.role != "system"] == ["before", "and now?"]
    for frame in frames:
        head, data = frame.split("\n", 1)
        payload = json.loads(data.removeprefix("data: "))
        assert head == f"event: {payload['event']}" and "data" in payload and frame.endswith("\n\n")
    assert frames[-1].startswith("event: done")


@pytest.mark.asyncio
async def test_workflows_are_model_tools_whose_lifecycle_is_a_workflows():
    requests, events, published = [], [], []

    def publish(value: str) -> str:
        """Publish a report."""
        published.append(value)
        return "published"

    @workflow(name="archive", description="Archive a report", parameters=VALUE)
    async def archive(value: str) -> str:
        return "archived"

    agent = host_of(Agent(request=AgentRequest(
        agent_name="flows",
        model_provider=host_model(scripted([call("publish", "q3"), ModelResponse(content="done")], requests)),
        tools=[tool(name="lookup", description="Look a value up", parameters=VALUE)(lambda value: "found")],
        workflows=[publish, archive],
        lifecycle=lambda event: events.append((event["event"], event["context"]["entity_type"])),
    )))
    assert isinstance(agent._workflows["publish"], Workflow)
    result = await agent.run_async("publish the report")
    assert result.content == "done" and published == ["q3"]
    assert sorted(item["function"]["name"] for item in requests[0].tools) == ["archive", "lookup", "publish"]
    assert ("before_tool", "workflow") in events and ("after_tool", "workflow") in events
    assert ("before_tool", "tool") not in events


@pytest.mark.asyncio
async def test_a_workflow_may_not_share_a_tools_name():
    agent = Agent(request=AgentRequest(
        agent_name="dup",
        model_provider=host_model(scripted([])),
        tools=[tool(name="publish", description="a tool", parameters=VALUE)(lambda value: "tool")],
        workflows=[workflow(name="publish", description="a workflow", parameters=VALUE)(lambda value: "flow")],
    ))
    with pytest.raises(IshError) as raised:
        await agent.run_async("go")
    assert str(raised.value) == "Duplicate tool name: publish"


def test_resume_claim_and_reconcile_use_the_agents_persistence_store():
    store = PersistenceStore(mode="Memory")
    agent = Agent(request=AgentRequest(agent_name="claims", model_provider=host_model(scripted([])), persistence_handle=store))
    store.save_snapshot(snapshot_id="snap", payload={
        "snapshot_id": "snap", "trace_id": "tr", "status": "pending_approval", "step_index": 0, "history_json": "[]",
        "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]'})
    assert agent.get_resume_claim("snap") is None
    ApprovalResumeSession("snap", persistence=store).close()
    assert agent.get_resume_claim("snap")["status"] == "running"
    assert agent.reconcile_resume("snap", "retry", process_stopped=True, safe_to_retry=True) is True
    assert agent.get_resume_claim("snap")["status"] == "retry_authorized"
    assert agent.reconcile_resume("missing", "completed", process_stopped=True) is False
    with pytest.raises(TypeError):
        agent.reconcile_resume("snap", "retry")  # process_stopped is required, as in the operation schema
    store.close()
    with pytest.raises(IshError):  # no persistence: Rust's handle error, no SDK-side check
        host_of(Agent(request=AgentRequest(agent_name="none", model_provider=host_model(scripted([]))))).get_resume_claim("snap")


def _policy_request(calls):
    return {
        "user_prompt": "go", "sanitize_literal_arguments": True,
        # a synchronous host model: a blocking call refuses an awaitable answer (async_handler_in_sync_call)
        "model_provider": scripted([call("echo", "password=hunter2"), ModelResponse(content="done")], synchronous=True),
        "tools": [tool(name="echo", description="Echo a value", parameters=VALUE)(lambda value: calls.append(value) or "echo:ok")],
    }


def _redact(actions):
    def decide(request):
        actions.append(request["action"])
        if request["action"] == "sanitize":
            return {"allowed": True, "sanitized_payload": request["payload"].replace("hunter2", "[REDACTED]")}
        return True
    return decide


@pytest.mark.asyncio
async def test_stream_with_policy_sync_and_async_apply_the_hosts_decision():
    client = IshClient()
    outcomes = []
    for form in ("sync", "async"):
        calls, actions, events = [], [], []
        request = _policy_request(calls)
        if form == "sync":
            result = await asyncio.to_thread(client.stream_with_policy, request, lambda e: events.append(e.event_type), _redact(actions))
        else:
            async def decide(policy_request, inner=_redact(actions)):
                return inner(policy_request)  # an awaitable decision runs on the caller's loop
            result = await client.stream_with_policy_async(request, lambda e: events.append(e.event_type), decide)
        outcomes.append((result.content, calls, sorted(set(actions)), events))
    assert outcomes[0] == outcomes[1]
    assert outcomes[0] == ("done", ["password=[REDACTED]"], ["sanitize"], ["tool_start", "tool_end", "token", "done"])


@pytest.mark.asyncio
async def test_stream_with_policy_denial_and_cancellation_come_from_rust():
    client = IshClient()
    calls = []
    with pytest.raises(IshError, match="denied"):
        await client.stream_with_policy_async(_policy_request(calls), lambda e: None, lambda request: False)
    assert calls == []
    with pytest.raises(BlockingCallInAsyncContextError):  # the sync form blocks: never on a running event loop
        client.stream_with_policy(_policy_request([]), lambda e: None, lambda request: True)

    started = asyncio.Event()
    loop = asyncio.get_running_loop()

    stopped = asyncio.Event()

    async def wait(value: str) -> str:
        loop.call_soon_threadsafe(started.set)
        try:
            await asyncio.sleep(10)
        finally:
            stopped.set()
        return "never"
    request = {"user_prompt": "go", "model_provider": scripted([call("wait", "x")]),
               "tools": [tool(name="wait", description="Wait", parameters=VALUE)(wait)]}
    running = asyncio.ensure_future(client.stream_with_policy_async(request, lambda e: None, lambda r: True))
    await asyncio.wait_for(started.wait(), 10)
    running.cancel()  # the stream closes: Rust cancels the run and abandons the pending tool call
    with pytest.raises(asyncio.CancelledError):
        await running
    await asyncio.wait_for(stopped.wait(), 10)
