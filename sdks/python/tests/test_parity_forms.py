"""The surface every SDK has: the Agent's and the client's calls in every form (run, four stream forms, four SSE forms,
the policy forms), registration on the Agent and on AgentRequest, a sync and an async handler of every kind, the blocking
and `_async` forms of every call that runs host handlers, and Rust's blocking_call_in_async_context error."""

from mock_model import host_model
import asyncio
import io
import json

import pytest

from ish import (A2ARouter, ACPServer, Agent, AgentRequest, DurableWorkflow, HostModelProvider, IshClient, McpServer,
                 ModelResponse, PersistenceStore, PolicyDecision, Subagent, SubagentDefinition, ToolCall,
                 TransactionalSideEffect, tool, workflow)
from ish.client import HostHandlers
from ish.errors import AsyncHandlerInSyncCallError, BlockingCallInAsyncContextError

VALUE = {"type": "object", "properties": {"value": {"type": "string"}}}
EVENTS = ["tool_start", "tool_end", "token", "done"]
STREAM_FORMS = ["stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async", "stream_sse_to", "stream_sse_to_async"]


def call(name, value="x"):
    return ModelResponse(content=None, tool_calls=[ToolCall(id="c1", name=name, arguments={"value": value})])


def scripted(responses):
    seen = []

    def answer(request):
        seen.append(request)
        return responses[len(seen) - 1] if len(seen) <= len(responses) else ModelResponse(content="done")
    return HostModelProvider(answer), seen


def echo():
    return tool(name="echo", description="Echo a value", parameters=VALUE)(lambda value: "echo:ok")


def target(obj, **extra):
    """The agent with its prompt, or the client with an AgentRequest: a model that calls echo, then answers "done"."""
    model, _ = scripted([call("echo", extra.pop("value", "x")), ModelResponse(content="done")])
    if obj == "agent":
        return Agent(request=AgentRequest(agent_name="forms", model_provider=host_model(model), tools=[echo()], **extra)), "go"
    return IshClient(), AgentRequest(agent_name="forms", user_prompt="go", model_provider=host_model(model), tools=[echo()], **extra)


def frame_event(frame):
    return frame.split("\n", 1)[0].removeprefix("event: ")


def run_form(obj, form):
    """(the result content of a push form, else None; the event names) of one stream form."""
    subject, prompt = target(obj)
    method, items = getattr(subject, form), []

    async def push(item):
        await asyncio.sleep(0)
        items.append(item)

    async def pull():
        return [item async for item in method(prompt)]
    if form.endswith("_to"):
        content = method(prompt, items.append).content
    elif form.endswith("_to_async"):
        content = asyncio.run(method(prompt, push)).content
    else:
        content, items = None, asyncio.run(pull()) if form.endswith("_async") else list(method(prompt))
    return content, [frame_event(item) if "sse" in form else item.event_type for item in items]


@pytest.mark.parametrize("obj", ["agent", "client"])
@pytest.mark.parametrize("form", STREAM_FORMS)
def test_every_stream_form_gives_the_same_events_on_the_agent_and_the_client(obj, form):
    content, names = run_form(obj, form)
    assert names == EVENTS
    assert content in (None, "done")
    assert content == "done" or not form.endswith(("_to", "_to_async"))


@pytest.mark.parametrize("obj", ["agent", "client"])
def test_run_forms_on_the_agent_and_the_client(obj):
    subject, prompt = target(obj)
    assert subject.run(prompt).content == "done"
    subject, prompt = target(obj)
    assert asyncio.run(subject.run_async(prompt)).content == "done"


@pytest.mark.parametrize("obj", ["agent", "client"])
@pytest.mark.parametrize("kind", ["sync", "async"])
def test_policy_forms_apply_a_sync_or_async_policy(obj, kind):
    decisions = []

    def decide(request):
        decisions.append(request["action"])
        return PolicyDecision(allowed=True, sanitized_payload=request["payload"].replace("hunter2", "[REDACTED]"))

    async def decide_async(request):
        await asyncio.sleep(0)
        return decide(request)
    policy = decide if kind == "sync" else decide_async
    outcomes = []
    for form in ("run_with_policy_async", "stream_with_policy_async", "run_with_policy", "stream_with_policy"):
        if kind == "async" and not form.endswith("_async"):
            continue
        subject, prompt = target(obj, value="password=hunter2", sanitize_literal_arguments=True)
        events = []
        args = (prompt, policy) if form.startswith("run") else (prompt, lambda event: events.append(event.event_type), policy)
        result = getattr(subject, form)(*args)
        result = asyncio.run(result) if form.endswith("_async") else result
        outcomes.append((result.content, events or None))
    assert {content for content, _ in outcomes} == {"done"}
    assert all(events in (None, EVENTS) for _, events in outcomes)
    assert decisions and set(decisions) == {"sanitize"}


@pytest.mark.parametrize("obj", ["agent", "client"])
def test_a_denying_policy_fails_the_run_in_every_policy_form(obj):
    for form in ("run_with_policy", "stream_with_policy"):
        subject, prompt = target(obj, value="password=hunter2", sanitize_literal_arguments=True)
        args = (prompt, lambda _: False) if form.startswith("run") else (prompt, lambda _: None, lambda _: False)
        with pytest.raises(Exception, match="denied"):
            getattr(subject, form)(*args)


def test_registration_on_the_agent_and_on_agent_request_single_and_list():
    def parts():
        return ([tool(name=n, description=n, parameters=VALUE)(lambda value: value) for n in ("echo", "lookup")],
                [workflow(name="publish", description="publish", parameters=VALUE)(lambda value: value)],
                [SubagentDefinition(name="helper", description="Helps", instructions="Help.")])

    def register(subject, form):
        tools, flows, subagents = parts()
        if form == "list":
            assert subject.add_tools(tools).add_workflows(flows).add_subagents(subagents) is subject
            return subject
        for item in tools:
            assert subject.add_tool(item) is subject
        return subject.add_workflow(flows[0]).add_subagent(subagents[0])

    names = []
    for form in ("single", "list"):
        model, seen = scripted([])
        register(Agent(request=AgentRequest(agent_name="a", model_provider=host_model(model))), form).run("go")
        names.append(sorted(t.get("function", {}).get("name", t.get("name")) for t in seen[0].tools))
    assert names == [["echo", "lookup", "publish", "task"]] * 2


def test_client_requests_carry_subagents_lifecycle_and_persistence():
    child_model, _ = scripted([ModelResponse(content="child done")])
    model, _ = scripted([ModelResponse(content=None, tool_calls=[ToolCall(id="t", name="task", arguments={"subagent_name": "child", "prompt": "help"})]),
                         ModelResponse(content="parent done")])
    lifecycle, store = [], PersistenceStore(mode="Memory")
    request = AgentRequest(user_prompt="go", model_provider=host_model(model), lifecycle=lifecycle.append, persistence_handle=store,
                           subagents=[Agent(request=AgentRequest(agent_name="child", model_provider=host_model(child_model)))])
    try:
        assert IshClient().run(request, cancellation=None).content == "parent done"
        assert lifecycle
    finally:
        store.close()


def handler_agent(kind, asynchronous):
    def handler(result):
        async def later(*_args, **_kwargs):
            await asyncio.sleep(0.01)
            return result
        return later if asynchronous else (lambda *_args, **_kwargs: result)
    first = {"tool": call("echo"), "workflow": call("publish"), "policy": call("echo", "password=hunter2"),
             "subagent": ModelResponse(content=None, tool_calls=[ToolCall(id="t", name="task", arguments={"subagent_name": "helper", "prompt": "help"})])}
    model, _ = scripted(([first[kind]] if kind in first else []) + [ModelResponse(content="done")])
    options = {"tools": [tool(name="echo", description="Echo", parameters=VALUE)(handler("echo:ok") if kind == "tool" else (lambda value: "echo:ok"))]}
    if kind == "model":
        model = HostModelProvider(handler(ModelResponse(content="done")))
    if kind == "workflow":
        options["workflows"] = [workflow(name="publish", description="Publish", parameters=VALUE)(handler("publish:ok"))]
    if kind == "subagent":
        options["subagents"] = [Subagent(handler("helped"), name="helper", description="Helps")]
    if kind == "lifecycle":
        options["lifecycle"] = handler(None)
    if kind == "policy":
        options["sanitize_literal_arguments"] = True
    return Agent(request=AgentRequest(agent_name="kinds", model_provider=host_model(model), **options)), (handler(True) if kind == "policy" else None)


@pytest.mark.parametrize("kind", ["tool", "workflow", "subagent", "model", "lifecycle", "policy"])
def test_every_handler_kind_is_sync_or_async_and_a_blocking_call_refuses_an_awaitable(kind):
    for asynchronous in (False, True):
        agent, policy = handler_agent(kind, asynchronous)
        run = agent.run_with_policy_async("go", policy) if policy else agent.run_async("go")
        assert asyncio.run(run).content == "done"
    agent, policy = handler_agent(kind, False)
    assert (agent.run_with_policy("go", policy) if policy else agent.run("go")).content == "done"
    agent, policy = handler_agent(kind, True)
    with pytest.raises(AsyncHandlerInSyncCallError) as raised:
        agent.run_with_policy("go", policy) if policy else agent.run("go")
    assert raised.value.code == "async_handler_in_sync_call"
    assert raised.value.__cause__ is None  # rejected through the C ABI: no SDK-local exception becomes the cause


@pytest.mark.parametrize("name, blocking", [
    ("Agent.run", lambda: target("agent")[0].run("go")),
    ("Agent.stream_to", lambda: target("agent")[0].stream_to("go", print)),
    ("Agent.run_with_policy", lambda: target("agent")[0].run_with_policy("go", bool)),
    ("IshClient.run", lambda: IshClient().run(target("client")[1])),
    ("IshClient.stream_with_policy", lambda: IshClient().stream_with_policy(target("client")[1], print, bool)),
    ("IshClient.call_with_handlers", lambda: IshClient().call_with_handlers("a2a.message.send", {}, HostHandlers())),
    ("McpServer.handle_request", lambda: McpServer().handle_request({"jsonrpc": "2.0", "id": 1, "method": "ping"})),
    ("DurableWorkflow.run", lambda: DurableWorkflow("w", persistence=PersistenceStore(mode="Memory")).entry("s").run({})),
])
def test_a_blocking_call_on_an_event_loop_thread_raises_rusts_coded_error(name, blocking):
    async def on_the_loop():
        with pytest.raises(BlockingCallInAsyncContextError) as raised:
            blocking()
        return raised.value
    error = asyncio.run(on_the_loop())
    assert error.code == "blocking_call_in_async_context"
    assert error.details == {"call": name}
    assert str(error) == f"{name} is a blocking call and was made on a thread running an asynchronous event loop; use the asynchronous form of the call"


def test_durable_workflow_run_blocking_and_async_agree():
    def build(store, workflow_id):
        flow = DurableWorkflow(workflow_id, persistence=store).entry("double")
        return flow.add_step("double", lambda state: {"value": state["value"] * 2}).add_edge("double", "END")

    async def double_async(state):
        await asyncio.sleep(0)
        return {"value": state["value"] * 2}
    store = PersistenceStore(mode="Memory")
    try:
        blocking = build(store, "blocking").run({"value": 21})
        flow = DurableWorkflow("async", persistence=store).entry("double")
        flow.add_step("double", double_async).add_edge("double", "END")
        asynchronous = asyncio.run(flow.run_async({"value": 21}))
        assert blocking["state"]["value"] == asynchronous["state"]["value"] == 42
        flow = DurableWorkflow("refused", persistence=store).entry("double")
        flow.add_step("double", double_async).add_edge("double", "END")
        with pytest.raises(AsyncHandlerInSyncCallError):
            flow.run({"value": 1})
    finally:
        store.close()


def test_run_host_step_and_side_effect_blocking_and_async_agree():
    store = PersistenceStore(mode="Memory")
    try:
        flow = DurableWorkflow("steps", persistence=store)
        assert flow.run_host_step("work", "k1", lambda value: {"done": value["n"]}, input={"n": 1})["output"] == {"done": 1}

        async def work(value):
            return {"done": value["n"]}
        assert asyncio.run(flow.run_host_step_async("work", "k2", work, input={"n": 2}))["output"] == {"done": 2}
        effects = TransactionalSideEffect(store)
        fields = {"step_id": "s1", "tool_name": "charge", "capability_tier": "StableIdempotency", "arguments": {"amount": 5}}
        first = effects.execute("intent_1", idempotency_key="key_1", execute=lambda arguments: {"charged": arguments["amount"]}, **fields)
        second = asyncio.run(effects.execute_async("intent_2", idempotency_key="key_2", execute=lambda arguments: {"charged": arguments["amount"]}, **fields))
        assert first == second == {"charged": 5}
    finally:
        store.close()


def test_protocol_hosts_have_blocking_and_async_forms():
    server = McpServer()
    server.add_tool({"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}, lambda args: "echo:ok")
    request = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo", "arguments": {}}}
    assert server.handle_request(request) == asyncio.run(server.handle_request_async(request))
    output = io.BytesIO()
    assert server.serve_stdio(io.BytesIO((json.dumps({"jsonrpc": "2.0", "id": 2, "method": "ping"}) + "\n").encode()), output) == 1
    router = A2ARouter()
    router.register_endpoint("worker", lambda message: {"ok": True})
    assert router.request("client", "worker", "run", {})["status"] == asyncio.run(router.request_async("client", "worker", "run", {}))["status"]
    acp = ACPServer()
    acp.set_runner(lambda prompt, session_id: "answer")
    init = '{"jsonrpc": "2.0", "id": 1, "method": "initialize"}'
    assert acp.handle_rpc(init) == asyncio.run(acp.handle_rpc_async(init))


def test_client_handler_table_calls_are_blocking_with_an_async_form():
    client, router = IshClient(), A2ARouter()
    router.register_endpoint("worker", lambda message: {"ok": True})
    message = router.create_message("client", "worker", "run", {})
    answered = client.a2a_message_send(handle=router.handle, message=message, handlers=HostHandlers({"worker": lambda message: {"ok": True}}))
    message = router.create_message("client", "worker", "run", {})

    async def answer(_message):
        return {"ok": True}
    assert answered["status"] == "dispatched"
    assert answered == asyncio.run(client.a2a_message_send_async(handle=router.handle, message=message, handlers=HostHandlers({"worker": answer})))
    message = router.create_message("client", "worker", "run", {})
    with pytest.raises(AsyncHandlerInSyncCallError):
        client.call_with_handlers("a2a.message.send", {"handle": router.handle, "message": message}, HostHandlers({"worker": answer}))


def test_client_graph_run_with_handlers_blocking_and_async():
    store = PersistenceStore(mode="Memory")
    try:
        flow = DurableWorkflow("client-graph", persistence=store).entry("double")
        flow.add_step("double", lambda state: state).add_edge("double", "END")
        request = {"handle": store.handle, "workflow_id": "client-graph", "graph": flow.graph(), "initial_state": {"value": 2}}
        handlers = HostHandlers({"double": lambda state: {"value": state["value"] * 2}})
        blocking = IshClient().workflow_graph_run(request, handlers)
        request["workflow_id"] = "client-graph-async"
        asynchronous = asyncio.run(IshClient().workflow_graph_run_async(request, handlers))
        assert blocking["state"]["value"] == asynchronous["state"]["value"] == 4
    finally:
        store.close()
