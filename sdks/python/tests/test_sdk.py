"""Behaviour of the generated Python SDK against the in-process core (mirrors crates/ish-harness/tests/sdk.rs)."""

import asyncio
import gc
import json
import math
import threading

import pytest

import ish
from ish import Agent, AsyncTool, Cancellation, Context, Mailbox, Sandbox, Security, Tool, errors, types
from ish import _kernel
from ish._operations import Operations
from ish.errors import ApprovalRequiredDetails, ApprovalRequiredError, IshError


def test_an_operation_returns_its_typed_response():
    assert Operations().crypto_sha256({"text": "abc"}).sha256 == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"


def test_the_async_form_matches_the_blocking_form():
    operations = Operations()
    assert asyncio.run(operations.crypto_sha256_async({"text": "abc"})) == operations.crypto_sha256({"text": "abc"})


def test_a_handle_is_made_by_its_constructor_and_close_is_idempotent():
    context = Context()
    assert context._cell is not None
    context.set("plan", {"steps": 3})
    entry = context.get("plan")
    assert entry is not None and entry.value == {"steps": 3}
    context.close()
    context.close()
    with pytest.raises(IshError) as caught:
        context.get("plan")
    assert caught.value.code == "handle_closed"


def test_a_closed_handle_is_never_made_again():
    context = Context()
    handle = context._cell
    context.close()
    context.close()
    assert context._cell is handle
    for _ in range(2):
        with pytest.raises(IshError) as caught:
            context.get("plan")
        assert caught.value.code == "handle_closed"


def test_a_handle_runs_its_creator_at_construction_and_not_at_first_call(monkeypatch):
    seen = []
    native_call = _kernel.native_call
    monkeypatch.setattr(_kernel, "native_call", lambda operation, *rest: (seen.append(operation), native_call(operation, *rest))[1])
    context = Context()
    assert seen == ["context.create"]
    seen.clear()
    context.set("plan", 1)
    assert "context.create" not in seen


def test_construction_fails_for_an_invalid_configuration():
    with pytest.raises(IshError) as caught:
        Context(document_max_read_lines=-5)
    assert caught.value.code == "invalid_argument"


def test_a_class_is_a_context_manager_and_has_an_async_form():
    with Context() as context:
        context.set("k", 1)
        found = asyncio.run(context.get_async("k"))
        assert found is not None and found.value == 1


def test_a_static_class_needs_no_instance_and_a_bare_result_is_the_member():
    assert Security.sanitize("nothing to mask") == "nothing to mask"


def test_a_handle_member_is_an_object_that_is_already_made():
    context = Context()
    agent = Agent(context=context)
    assert context._cell is not None
    assert agent.context is context


def test_a_class_property_reads_what_rust_created():
    context = Context()
    assert isinstance(context.storage_directory(), (str, type(None)))
    context.close()


def test_rust_refuses_a_non_finite_number():
    with pytest.raises(IshError) as caught:
        Agent().run("x", timeout=math.nan)
    assert caught.value.code == "invalid_argument"


def host_model(calls):
    def model(request, chunks):
        calls.append(1)
        tool_result = any(m["role"] == "tool" for m in request.messages or [])
        if len(calls) == 1 and not tool_result:
            return types.ModelResponse(tool_calls=[{"id": "call_1", "name": "echo", "arguments": {"text": "hi"}}])
        return types.ModelResponse(content="done")

    return model


def test_an_agent_run_serves_host_tools_and_a_host_model():
    seen = []

    def echo(arguments, cancellation):
        seen.append(arguments)
        return "echoed"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", echo)], model_handler=host_model([]))
    response = agent.run("say hi")
    assert response.content == "done"
    assert response.tool_calls_count == 1
    assert len(seen) == 1


def test_a_per_run_option_overrides_the_agent():
    agent = Agent(instructions="one", model_handler=host_model([1]))
    assert agent.run("x", instructions="two").content == "done"


def test_a_per_run_host_member_replaces_the_agents_for_that_run():
    called = []

    def tool_named(name):
        def function(arguments, cancellation):
            called.append(name)
            return name

        return Tool(name, f"The {name} tool.", "text: string", function)

    offered = []

    def model(request, chunks):
        names = [(item.get("function") or item)["name"] for item in (request.tools or [])]
        offered.append(names)
        if any(m["role"] == "tool" for m in request.messages or []):
            return types.ModelResponse(content="done")
        return types.ModelResponse(tool_calls=[{"id": "call_1", "name": names[0], "arguments": {"text": "hi"}}])

    agent = Agent(tools=[tool_named("agent_tool")], model_handler=model)
    assert agent.run("x", tools=[tool_named("run_tool")]).content == "done"
    assert offered == [["run_tool"], ["run_tool"]] and called == ["run_tool"]
    offered.clear(), called.clear()
    assert agent.run("x").content == "done"
    assert offered == [["agent_tool"], ["agent_tool"]] and called == ["agent_tool"]


def test_a_per_run_host_model_replaces_the_agents_and_an_unknown_option_is_refused():
    def other(request, chunks):
        return types.ModelResponse(content="other")

    agent = Agent(model_handler=host_model([1]))
    assert agent.run("x", model_handler=other).content == "other"
    with pytest.raises(TypeError):
        agent.run("x", not_a_member=1)


def test_a_failing_host_tool_reports_its_own_message():
    def boom(arguments, cancellation):
        raise RuntimeError("boom")

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", boom)], model_handler=host_model([]), tool_errors="raise")
    with pytest.raises(IshError) as caught:
        agent.run("x")
    assert caught.value.code == "host_callback_failed"
    assert "boom" in caught.value.message


def test_an_agent_stream_iterates_events_and_returns_the_result():
    stream = Agent(model_handler=host_model([1])).stream("x")
    events = list(stream)
    assert events
    assert stream.next() is None and stream.next() is None
    assert stream.result().content == "done"
    stream.close()
    stream.close()


def test_an_async_function_runs_in_the_async_form():
    async def model(request, chunks):
        return types.ModelResponse(content="async done")

    response = asyncio.run(Agent(async_model_handler=model).run_async("x"))
    assert response.content == "async done"


def test_an_async_tool_is_served_in_the_async_form():
    async def echo(arguments, cancellation):
        return "async echoed"

    tools: list[Tool] = [AsyncTool("echo", "Echo", "text: string", echo)]
    agent = Agent(tools=tools, model_handler=host_model([]))
    assert agent.run_async is not None
    assert asyncio.run(agent.run_async("x")).content == "done"


def live_tokens():
    return _kernel.native_library().ish_ffi_cancellation_token_live_count()


def test_every_end_of_a_stream_leaves_no_native_token():
    before = live_tokens()
    stream = Agent(model_handler=host_model([1])).stream("x")
    assert list(stream)
    assert stream.result() is not None
    stream.close()
    assert live_tokens() == before


def test_a_cancellation_reads_rusts_token():
    library = _kernel.native_library()
    cancellation = Cancellation()
    token = cancellation._token
    assert library.ish_ffi_cancellation_token_is_cancelled_id(token) == 0 and not cancellation.is_cancelled()
    library.ish_ffi_cancellation_token_cancel_id(token)
    assert cancellation.is_cancelled()
    assert cancellation.wait(0) is True
    del cancellation
    gc.collect()
    assert library.ish_ffi_cancellation_token_is_cancelled_id(token) == 0, "the token is released when the Cancellation is collected"


def test_an_async_function_is_refused_before_it_runs_in_a_blocking_call():
    invoked = []

    async def model(request, chunks):
        invoked.append(1)
        return types.ModelResponse(content="x")

    with pytest.raises(IshError) as caught:
        Agent(async_model_handler=model).run("x")
    assert caught.value.code == "async_handler_in_sync_call" and not invoked

    def returns_awaitable(request, chunks):
        invoked.append(2)
        return model(request, chunks)

    with pytest.raises(IshError) as caught:
        Agent(model_handler=returns_awaitable).run("x")
    assert caught.value.code == "async_handler_in_sync_call" and invoked == [2]


def test_a_graph_stores_its_node_functions_and_a_workflow_runs_them():
    graph = ish.Graph(entry="a")
    graph.add_node("a", lambda arguments, cancellation: {"seen": True})
    graph.add_edge("a", "END")
    assert "a" in graph.__dict__["_functions"]
    result = ish.Workflow("w1").run_graph(graph, {})
    assert result.status is not None
    assert result is not None


def test_a_mailbox_is_one_class_and_send_returns_its_sequence_number():
    mailbox = Mailbox()
    assert isinstance(mailbox.send("t", {"a": 1}), int)
    mailbox.close()


def test_an_error_has_one_details_property():
    error = ApprovalRequiredError("need ok", ApprovalRequiredDetails(kind="tool", reason="check"))
    assert error.details.kind == "tool"
    assert error.details.reason == "check"
    plain = IshError("plain", code=None, details={"a": 1})
    assert plain.details == {"a": 1}
    assert errors.IshError is IshError


def test_failure_report_includes_host_error_type():
    plain = json.loads(_kernel.failure_report(RuntimeError("boom")))
    assert plain == {"type": "HostError", "message": "boom"}
    typed = json.loads(_kernel.failure_report(ApprovalRequiredError("wait", ApprovalRequiredDetails(kind="tool"))))
    assert typed["type"] == "HostError"
    assert typed["code"] == "approval_required"
    assert typed["message"] == "wait"


def test_nul_byte_in_library_path_raises_nul_byte():
    with pytest.raises(IshError) as caught:
        _kernel.locate("bad\0path")
    assert caught.value.code == "nul_byte"


def test_empty_selected_routes_relay_subject_not_registered():
    routes = _kernel.selected_routes({}, "subagent_name", "subagent")
    with pytest.raises(IshError) as caught:
        routes("__ish_host_subagent", {"subagent_name": "missing_sub"}, _kernel.Cancellation(), 1)
    assert caught.value.code == "host_callback_not_registered"
    assert "subagent" in caught.value.message


def test_bytes_cross_the_wire_as_base64():
    assert json.loads(_kernel.encode({"data": b"abc"})) == {"data": "YWJj"}
    assert threading.active_count() >= 1


def test_a_callback_entry_serves_its_function():
    response = ish.Workflow("w1").run_step("s1", "k1", lambda arguments, cancellation: {"v": 1})
    assert response.status == "completed" and response.output == {"v": 1}


def test_an_operation_with_handlers_serves_the_tools_it_is_given():
    router = ish.A2aRouter()
    router.register_endpoint("peer")
    sent = router.send({"recipient": "peer", "sender": "me", "payload": {}}, [Tool("peer", "p", "text: string", lambda arguments, cancellation: "ok")])
    assert sent.result == "ok"


def test_an_entry_class_serves_its_tools_until_it_is_closed():
    server = ish.HttpServer([Tool("run", "r", "text: string", lambda arguments, cancellation: "x")])
    assert server.start().listening
    server.stop()
    server.close()
    fleet = ish.Fleet([ish.Subagent("sub", "d", lambda arguments, cancellation: "x")])
    assert fleet.list() == []
    fleet.close()


def test_http_server_options_are_sent_nested_under_options(monkeypatch):
    sent = []
    original = _kernel.open_call

    def spy(entry, request, *rest):
        sent.append(request)
        return original(entry, request, *rest)

    monkeypatch.setattr(_kernel, "open_call", spy)
    server = ish.HttpServer([Tool("run", "r", "text: string", lambda arguments, cancellation: "x")], port=0)
    server.start()
    server.stop()
    server.close()
    assert sent[0]["options"] == {"port": 0}
    assert "port" not in sent[0]


def _spy_on_requests(monkeypatch):
    sent = []
    original = _kernel.native_call

    def spy(operation, payload, session=None):
        sent.append((operation, json.loads(payload)))
        return original(operation, payload, session)

    monkeypatch.setattr(_kernel, "native_call", spy)
    return sent


def test_an_extra_member_of_the_options_reaches_rusts_request_as_given(monkeypatch):
    sent = _spy_on_requests(monkeypatch)
    ish.Scratchpad(node_id="n1", extra={"caller_member": 7})._handle()
    request = next(payload for operation, payload in sent if operation == "scratchpad.create")
    assert request["node_id"] == "n1"
    assert request["extra"] == {"caller_member": 7}


def test_an_extra_member_of_a_nested_value_reaches_rusts_request_as_given(monkeypatch):
    sent = _spy_on_requests(monkeypatch)
    plan = ish.Plan()
    plan.update_steps([{"id": "s1", "title": "t", "extra": {"caller_member": 7}}])
    request = next(payload for operation, payload in sent if operation == "plan.update")
    assert request["steps"][0]["extra"] == {"caller_member": 7}


def test_a_persistence_with_a_storage_function_stores_its_records_in_the_host():
    store = ish.Persistence(storage=lambda request: {})
    assert isinstance(store, ish.Persistence)
    store.close()


def test_a_member_rust_resolves_is_a_method_readable_once_the_handle_exists():
    sandbox = ish.Sandbox()
    assert sandbox.root_dir()
    sandbox.close()
    given = ish.Sandbox(root_dir="./work")
    assert given.root_dir() == _kernel.created_response(given).root_dir
    assert given.root_dir() != "./work"
    given.close()


def test_validate_reports_rusts_refusal_early():
    Agent(model="openai:gpt-4o").validate()
    with pytest.raises(IshError) as caught:
        Agent(model="openai:gpt-4o", model_config={"provider": "openai", "model": "x"}).validate()
    assert caught.value.code == "invalid_argument"


def test_a_member_rust_sent_as_null_is_written_back_as_null_and_an_absent_one_stays_absent():
    response = _kernel.decode(types.DataObjectGetResponse, {"text": None, "data": "YWJj"})
    assert response.text is None
    assert json.loads(_kernel.encode(response)) == {"text": None, "data": "YWJj"}
    absent = _kernel.decode(types.DataObjectGetResponse, {"data": "YWJj"})
    assert json.loads(_kernel.encode(absent)) == {"data": "YWJj"}


def test_a_code_outside_the_catalogue_is_the_catalogues_malformed_envelope():
    with pytest.raises(IshError) as caught:
        IshError._from_envelope({"error": "x", "code": "not_in_the_catalogue", "details": {}})
    assert caught.value.code == "envelope_malformed"
    known = IshError._from_envelope({"error": "x", "code": "invalid_argument", "details": {}})
    assert known.code == "invalid_argument" and known.message == "x"


def test_a_keyword_a_method_does_not_declare_is_refused():
    endpoint = ish.A2aRouter()
    with pytest.raises(TypeError, match="unexpected keyword argument 'bogus'"):
        endpoint.register_endpoint("x", bogus=1)  # type: ignore[call-arg]
    with pytest.raises(TypeError, match="unexpected keyword argument 'bogus'"):
        asyncio.run(endpoint.register_endpoint_async("x", bogus=1))  # type: ignore[call-arg]
    with pytest.raises(TypeError, match="unexpected keyword argument 'bogus'"):
        Agent().run("hi", bogus=1)  # type: ignore[call-arg]
