"""Every agent call in a blocking form (bare name) and an asynchronous form (`_async`), the same rule in every SDK; a
blocking call refuses an awaitable handler answer with Rust's code; tools, workflows and subagents register as lists
or one at a time."""
from mock_model import host_model
from ish import AgentRequest

import asyncio

import pytest

from ish import Agent, HostModelProvider, IshClient, ModelResponse, SubagentDefinition, ToolCall, tool, workflow
from ish.errors import AsyncHandlerInSyncCallError, InvalidArgumentError, IshError

VALUE = {"type": "object", "properties": {"value": {"type": "string"}}}


def scripted(responses, requests=None, asynchronous=False):
    requests = [] if requests is None else requests

    def answer(request):
        requests.append(request)
        return responses[len(requests) - 1] if len(requests) <= len(responses) else ModelResponse(content="done")

    async def answer_async(request):
        return answer(request)
    return HostModelProvider(answer_async if asynchronous else answer)


def echo_call():
    return ModelResponse(content=None, tool_calls=[ToolCall(id="call_1", name="echo", arguments={"value": "x"})])


def echo(asynchronous=False, calls=None):
    calls = [] if calls is None else calls

    def serve(value: str) -> str:
        calls.append(value)
        return "echo:ok"

    async def serve_async(value: str) -> str:
        return serve(value)
    return tool(name="echo", description="Echo a value", parameters=VALUE)(serve_async if asynchronous else serve)


def agent(asynchronous_tool=False, asynchronous_model=False):
    return Agent(request=AgentRequest(agent_name="forms", model_provider=host_model(scripted([echo_call(), ModelResponse(content="done")], asynchronous=asynchronous_model)),
                 tools=[echo(asynchronous_tool)]))


def test_blocking_forms_return_what_the_async_forms_return():
    assert agent().run("go").content == asyncio.run(agent().run_async("go")).content == "done"
    events = [event.event_type for event in agent().stream("go")]

    async def stream_async():
        return [event.event_type async for event in agent().stream_async("go")]
    assert events == asyncio.run(stream_async()) == ["tool_start", "tool_end", "token", "done"]
    frames = list(agent().stream_sse("go"))

    async def sse_async():
        return [frame async for frame in agent().stream_sse_async("go")]
    assert [frame.split("\n")[0] for frame in frames] == [frame.split("\n")[0] for frame in asyncio.run(sse_async())]
    assert [frame.split("\n")[0] for frame in frames] == [f"event: {name}" for name in events]


def test_a_blocking_stream_closed_early_stops_the_run():
    stream = agent().stream("go")
    assert next(stream).event_type == "tool_start"
    stream.close()  # closes Rust's stream and waits for the run; its cancellation is not raised


def test_run_with_policy_blocking_and_async_apply_the_policy():
    client, decisions = IshClient(), []

    def request():
        secret = ModelResponse(content=None, tool_calls=[ToolCall(id="c", name="echo", arguments={"value": "password=hunter2"})])
        return {"user_prompt": "go", "sanitize_literal_arguments": True,
                "model_provider": scripted([secret, ModelResponse(content="done")]), "tools": [echo()]}

    def allow(policy_request):
        decisions.append(policy_request.get("action"))
        return True
    assert client.run_with_policy(request(), allow).content == "done"
    assert asyncio.run(client.run_with_policy_async(request(), allow)).content == "done"
    assert set(decisions) == {"sanitize"}
    with pytest.raises(IshError, match="denied"):
        client.run_with_policy(request(), lambda _: False)
    with pytest.raises(IshError, match="denied"):
        asyncio.run(client.run_with_policy_async(request(), lambda _: False))


@pytest.mark.parametrize("call", [
    lambda: agent(asynchronous_tool=True).run("go"),
    lambda: list(agent(asynchronous_tool=True).stream("go")),
    lambda: list(agent(asynchronous_tool=True).stream_sse("go")),
    lambda: agent(asynchronous_model=True).run("go"),
    lambda: IshClient().run_with_policy({"user_prompt": "go", "model_provider": scripted([echo_call()]), "tools": [echo(True)]}, lambda _: True),
    lambda: IshClient().stream_with_policy({"user_prompt": "go", "model_provider": scripted([echo_call()]), "tools": [echo(True)]},
                                           lambda _: None, lambda _: True),
])
def test_a_blocking_call_refuses_an_async_handler_with_rusts_code(call):
    with pytest.raises(AsyncHandlerInSyncCallError) as raised:
        call()
    assert raised.value.code == "async_handler_in_sync_call"


def test_a_blocking_run_refuses_a_pending_async_tool_without_cancelling_any_token():
    from ish import CancellationToken

    caller = CancellationToken()
    try:
        with pytest.raises(AsyncHandlerInSyncCallError) as raised:
            IshClient().run({"user_prompt": "go", "model_provider": scripted([echo_call()]), "tools": [echo(True)]}, caller)
        assert raised.value.code == "async_handler_in_sync_call"
        assert not caller.cancelled, "the refusal cancelled the caller's token"
        # the caller's token still runs a call
        assert IshClient().run({"user_prompt": "go", "model_provider": scripted([ModelResponse(content="again")])}, caller).content == "again"
    finally:
        caller.close()


def test_the_async_forms_await_async_handlers():
    assert asyncio.run(agent(asynchronous_tool=True, asynchronous_model=True).run_async("go")).content == "done"


def test_a_host_subagent_answers_a_blocking_run_in_its_blocking_form():
    child = Agent(request=AgentRequest(agent_name="child", model_provider=host_model(scripted([ModelResponse(content="child done")]))))
    parent = Agent(request=AgentRequest(agent_name="parent", subagents=[child], model_provider=host_model(scripted([
        ModelResponse(content=None, tool_calls=[ToolCall(id="t", name="task", arguments={"subagent_name": "child", "prompt": "help"})]),
        ModelResponse(content="parent done")]))))
    assert parent.run("go").content == "parent done"


def test_tools_workflows_and_subagents_register_as_lists_or_one_at_a_time():
    def tools():
        return [tool(name=n, description=n, parameters=VALUE)(lambda value: value) for n in ("echo", "lookup")]

    def flows():
        return [workflow(name="publish", description="publish", parameters=VALUE)(lambda value: value)]

    seen = []
    listed = Agent(request=AgentRequest(agent_name="a", model_provider=host_model(scripted([], seen)), tools=tools(), workflows=flows(),
                   subagents=[SubagentDefinition(name="helper", description="Helps", instructions="Help.")]))
    listed.run("go")
    one_seen = []
    single = Agent(request=AgentRequest(agent_name="a", model_provider=host_model(scripted([], one_seen))))
    for item in tools():
        assert single.add_tool(item) is single
    assert single.add_workflow(flows()[0]) is single
    assert single.add_subagent(SubagentDefinition(name="helper", description="Helps", instructions="Help.")) is single
    single.run("go")
    tool_names = [sorted(t.get("function", {}).get("name", t.get("name")) for t in requests[0].tools) for requests in (seen, one_seen)]
    assert tool_names[0] == tool_names[1] == ["echo", "lookup", "publish", "task"]


def test_host_objects_are_rejected_on_wire_model_and_handle_fields():
    from ish import PersistenceStore
    from ish.errors import InvalidArgumentError

    with pytest.raises(InvalidArgumentError, match="model_provider"):
        Agent(request=AgentRequest(model=scripted([]))).run("go")
    with pytest.raises(InvalidArgumentError, match="draft_model_provider"):
        Agent(request=AgentRequest(model_provider=host_model(scripted([])), speculative_draft_model=scripted([]))).run("go")
    with pytest.raises(InvalidArgumentError, match="host_persistence"):
        Agent(request=AgentRequest(model_provider=host_model(scripted([])), persistence_handle=object())).run("go")
    store = PersistenceStore(path=":memory:")
    try:
        with pytest.raises(InvalidArgumentError, match="persistence_handle"):
            Agent(request=AgentRequest(model_provider=host_model(scripted([])), host_persistence=store)).run("go")
    finally:
        store.close()
