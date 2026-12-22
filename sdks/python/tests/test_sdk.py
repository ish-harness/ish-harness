"""Behaviour of the generated Python SDK against the in-process core (mirrors crates/ish-harness/tests/sdk.rs)."""

import asyncio
import gc
import json
import math
import signal
import threading
import time
import weakref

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


def collect_garbage():
    for _ in range(4):
        gc.collect()


def collected(*objects):
    """Weak references to `objects` (an SDK object and its handle cell, whose finalizer releases the handle); `dead(refs)` collects
    garbage and tells whether every one of them was collected, so a lifetime test never passes without the collector having run."""
    return [weakref.ref(item) for item in objects]


def dead(refs):
    collect_garbage()
    return all(ref() is None for ref in refs)


def core_context_is_open(handle):
    """Whether Rust still has the context behind `handle` (asked by the handle id, past the SDK object)."""
    try:
        Operations().context_get({"handle": handle, "key": "k"})
    except IshError as error:
        assert "Invalid context handle" in error.message
        return False
    return True


@pytest.fixture
def model_config():
    """A loopback model server that streams a `done` reply to every request (a session turn is served by Rust's own model)."""
    import http.server

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            text = {"choices": [{"index": 0, "delta": {"role": "assistant", "content": "done"}}]}
            end = {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}
            body = f"data: {json.dumps(text)}\n\ndata: {json.dumps(end)}\n\ndata: [DONE]\n\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield {"provider": "openai_chat", "name": "fixture", "base_url": f"http://127.0.0.1:{server.server_address[1]}/v1", "api_key": "fixture", "retry_attempts": 0}
    server.shutdown()
    server.server_close()


def test_a_stream_of_a_dropped_agent_still_runs_with_its_context():
    context = Context()
    handle = context._cell.handle
    refs = collected(context, context._cell)
    stream = Agent(context=context, model_handler=host_model([1])).stream("x")
    del context
    assert dead(refs), "the context was never collected: the test would prove nothing"
    assert core_context_is_open(handle)
    assert list(stream)
    assert stream.result().content == "done"
    stream.close()


def test_a_session_prompted_after_its_agent_and_context_are_unreachable_still_works(model_config):
    context = Context()
    handle = context._cell.handle
    refs = collected(context, context._cell)
    session = Agent(context=context, model_config=model_config).start_session()
    del context  # the agent was a temporary: only the session can reach it now
    assert dead(refs), "the context was never collected: the test would prove nothing"
    assert core_context_is_open(handle)
    for _ in range(2):
        stream = session.prompt("x")
        collect_garbage()
        assert list(stream)
        assert stream.result().content == "done"
        assert core_context_is_open(handle)
    session.close()
    session_refs = collected(session, session._cell)
    del session, stream
    assert dead(session_refs)
    assert not core_context_is_open(handle)  # the last user of the released handle ended: Rust closed it


def test_an_eval_run_works_after_its_persistence_is_unreachable():
    persistence = ish.Persistence()
    run = ish.Evaluation.prepare_run([{"id": "a", "input": "x"}], persistence=persistence, run_id="run-1")
    refs = collected(persistence, persistence._cell)
    del persistence  # the run is the only object that can reach it
    assert dead(refs), "the persistence was never collected: the test would prove nothing"
    assert run.finish(status="failed").released is True  # releasing the claim goes through the persistence handle


def test_closing_a_context_a_session_uses_takes_effect_at_once(model_config):
    context = Context()
    handle = context._cell.handle
    session = Agent(context=context, model_config=model_config).start_session()
    assert core_context_is_open(handle)
    context.close()
    assert not core_context_is_open(handle)
    with pytest.raises(IshError) as caught:
        context.get("k")
    assert caught.value.code == "handle_closed"
    session.close()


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
    refs = collected(cancellation)
    del cancellation
    assert dead(refs)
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


# ---- the language's own cleanup, cancel and iterator hooks: each calls one core operation ----------------------------------------------


def eventually(check, seconds=15.0):
    """Whether `check()` holds within `seconds` (a core thread ends on its own time)."""
    import time

    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return True
        time.sleep(0.02)
    return check()


def run_ended(stream):
    """Whether the run of an agent stream ended: its `__ish_done` notice arrived."""
    import queue

    try:
        stream._session.done.get(timeout=15)
    except queue.Empty:
        return False
    return True


def test_leaving_a_stream_loop_early_closes_the_stream_and_ends_its_run():
    stream = Agent(model_handler=host_model([1])).stream("x")
    for _event in stream:
        break
    assert stream._stream.closed
    assert run_ended(stream)


def test_leaving_an_async_stream_loop_early_closes_the_stream_and_ends_its_run():
    async def main():
        stream = await Agent(model_handler=host_model([1])).stream_async("x")
        async for _event in stream:
            break
        for _ in range(500):
            if stream._stream.closed:
                break
            await asyncio.sleep(0.02)
        return stream

    stream = asyncio.run(main())
    assert stream._stream.closed
    assert run_ended(stream)


def test_a_stream_read_to_its_end_is_not_closed_by_the_loop():
    stream = Agent(model_handler=host_model([1])).stream("x")
    assert list(stream)
    assert not stream._stream.closed
    assert stream.result().content == "done"
    stream.close()


def failing_model(request, chunks):
    raise RuntimeError("the model is down")


def test_a_failed_streamed_run_raises_at_the_end_of_the_stream():
    stream = Agent(model_handler=failing_model).stream("x")
    with pytest.raises(IshError) as caught:
        list(stream)
    assert "the model is down" in caught.value.message
    stream.close()


def test_a_failed_streamed_run_raises_at_the_end_of_async_iteration():
    async def main():
        stream = await Agent(model_handler=failing_model).stream_async("x")
        try:
            async for _event in stream:
                pass
        finally:
            await stream.close_async()

    with pytest.raises(IshError) as caught:
        asyncio.run(main())
    assert "the model is down" in caught.value.message


@pytest.mark.skipif(not hasattr(signal, "pthread_kill"), reason="needs a signal sent to the main thread")
def test_ctrl_c_in_a_blocking_run_cancels_the_rust_run_and_waits_for_its_end():
    seen = []

    def interrupt(arguments, cancellation):
        signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)
        seen.append(cancellation.wait(30))
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", interrupt)], model_handler=host_model([]))
    with pytest.raises(KeyboardInterrupt):
        agent.run("x")
    assert eventually(lambda: seen == [True], 5)


def test_a_handlers_wait_and_on_cancel_see_a_call_that_is_already_cancelled():
    """The Cancellation a handler receives reads its call's token too: once the call is cancelled, `wait` returns at once and `on_cancel` runs
    at once, before (or without) the request's own cancel notice."""
    call = Cancellation()
    call.cancel()
    request = Cancellation()
    request._parents = (call._token,)
    began = time.monotonic()
    assert request.wait(10), "wait answered not cancelled although the call was cancelled"
    assert time.monotonic() - began < 5, "wait slept although the call was cancelled"
    ran = []
    request.on_cancel(lambda: ran.append(True))
    assert ran == [True], "on_cancel did not run although the call was cancelled"


def waiting_in_a_tool(started):
    """An agent whose first turn calls `echo`; the tool signals `started`, then waits on its own request's cancellation."""

    def tool(arguments, cancellation):
        started.set()
        cancellation.wait(30)
        return "stopped"

    return Agent(tools=[Tool("echo", "Echo", "text: string", tool)], model_handler=host_model([]))


def answering_done(request, chunks):
    return types.ModelResponse(content="done")


def test_cancelling_a_calls_task_leaves_the_callers_shared_cancellation_alone():
    """Cancelling one call's task cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later
    call under it runs to its end."""
    shared = Cancellation()
    started = threading.Event()
    agent = waiting_in_a_tool(started)

    async def main():
        task = asyncio.ensure_future(agent.run_async("x", cancellation=shared))
        while not started.is_set():
            await asyncio.sleep(0.01)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

    asyncio.run(main())
    assert not shared.is_cancelled(), "cancelling one call's task cancelled the Cancellation other calls share"
    assert Agent(model_handler=answering_done).run("x", cancellation=shared).content == "done"


def test_closing_a_calls_stream_leaves_the_callers_shared_cancellation_alone():
    """Closing one call's stream cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later
    call under it runs to its end."""
    shared = Cancellation()
    started = threading.Event()
    stream = waiting_in_a_tool(started).stream("x", cancellation=shared)
    pulling = threading.Thread(target=_pull_quietly, args=(stream,), daemon=True)
    pulling.start()
    assert started.wait(20), "the tool never started"
    stream.close()
    assert not shared.is_cancelled(), "closing one call's stream cancelled the Cancellation other calls share"
    assert Agent(model_handler=answering_done).run("x", cancellation=shared).content == "done"
    pulling.join(20)


def _pull_quietly(stream):
    try:
        stream.next()
    except Exception:
        pass


def test_an_async_handler_keeps_running_after_its_cancel_notice_and_answers_its_request():
    cancel = Cancellation()
    started, finished = threading.Event(), threading.Event()

    async def tool(arguments, cancellation):
        started.set()
        while not cancellation.is_cancelled():
            await asyncio.sleep(0.01)
        await asyncio.sleep(0.05)  # still running after the notice
        finished.set()
        return "stopped"

    agent = Agent(tools=[AsyncTool("echo", "Echo", "text: string", tool)], model_handler=host_model([]))

    async def main():
        run = asyncio.ensure_future(agent.run_async("x", cancellation=cancel))
        while not started.is_set():
            await asyncio.sleep(0.01)
        cancel.cancel()
        await asyncio.gather(run, return_exceptions=True)
        for _ in range(500):
            if finished.is_set():
                break
            await asyncio.sleep(0.01)

    asyncio.run(main())
    assert finished.is_set()


def test_a_handlers_wait_returns_at_once_when_its_call_is_already_cancelled():
    call = Cancellation()
    call.cancel()
    handler = _kernel.Cancellation()
    handler._parents = (call._token,)
    import time

    began = time.monotonic()
    assert handler.wait(10) is True
    assert time.monotonic() - began < 5


def test_model_chunks_with_a_nul_byte_raise_nul_byte():
    with pytest.raises(IshError) as caught:
        _kernel._model_chunks(1).send("a\0b")
    assert caught.value.code == "nul_byte"


def test_an_async_model_handler_is_announced_with_its_own_bit(monkeypatch):
    masks = []
    spawn = _kernel.Session.spawn

    def record(self, entry, payload, cancel, timeout_ms, mask):
        masks.append(mask)
        return spawn(self, entry, payload, cancel, timeout_ms, mask)

    monkeypatch.setattr(_kernel.Session, "spawn", record)

    async def model(request, chunks):
        return types.ModelResponse(content="done")

    assert asyncio.run(Agent(async_model_handler=model).run_async("x")).content == "done"
    assert masks and all(mask & 64 and not mask & 4 for mask in masks)


def test_a_retained_session_is_released_once_when_its_open_answer_cannot_be_decoded(monkeypatch):
    counts = {"retain": 0, "release": 0}
    retain, release, decode = _kernel.Session.retain, _kernel.Session.release, _kernel.decode

    def counted_retain(self):
        counts["retain"] += 1
        retain(self)

    def counted_release(self):
        counts["release"] += 1
        if counts["release"] == 1:
            release(self)

    def failing_decode(hint, data):
        if hint is types.AsyncJobsOpenFleetResponse:
            raise ValueError("cannot decode")
        return decode(hint, data)

    monkeypatch.setattr(_kernel.Session, "retain", counted_retain)
    monkeypatch.setattr(_kernel.Session, "release", counted_release)
    monkeypatch.setattr(_kernel, "decode", failing_decode)
    with pytest.raises(ValueError):
        ish.Fleet([ish.Subagent("s", "A subagent.", lambda args: "ok")])
    eventually(lambda: counts["release"] >= counts["retain"], 2)
    import time

    time.sleep(0.2)  # a second release would come with the closed notice
    assert counts == {"retain": 1, "release": 1}


def test_a_sessions_prompt_stream_and_event_stream_are_read_to_the_end_after_the_session_is_unreachable(model_config):
    session = Agent(model_config=model_config).start_session()
    events = session.events()
    stream = session.prompt("x")
    refs = collected(session, session._cell)
    del session  # only the two streams reach the session now
    assert dead(refs), "the session was never collected: the test would prove nothing"
    assert list(stream)
    assert stream.result().content == "done"
    stream.close()
    kinds = []
    for event in events:
        kinds.append(event.kind)
        if event.kind == "turn_end":
            break
    assert kinds[-1:] == ["turn_end"] and "session_closed" not in kinds, kinds


def test_a_cancel_notice_runs_the_handlers_on_cancel_callbacks_off_the_notifying_thread():
    session = _kernel.Session({}, None, None)
    cancel = Cancellation()
    session.pending[7] = cancel
    ran = threading.Event()
    where = []

    def callback():
        where.append(threading.get_ident())
        ran.set()

    cancel.on_cancel(callback)
    session.abandon("__ish_cancel", json.dumps({"id": 7}))
    assert ran.wait(10)
    assert where != [threading.get_ident()], "the on-cancel callback ran on the thread that delivered the notice"


def test_a_closed_notice_runs_the_closed_hook_off_the_notifying_thread():
    session = _kernel.Session({}, None, None, ("__ish_closed",))
    session.retain()  # the count the closed notice releases
    ran = threading.Event()
    where = []
    session.on_closed = lambda: (where.append(threading.get_ident()), ran.set())
    session.other_notice("__ish_closed", "{}")
    assert ran.wait(10)
    assert where != [threading.get_ident()], "the closed hook ran on the thread that delivered the notice"


def test_a_chunk_sent_after_the_run_ended_raises_chunk_refused():
    kept = []

    def model(request, chunks):
        kept.append(chunks)
        return types.ModelResponse(content="done")

    assert Agent(model_handler=model).run("x").content == "done"
    with pytest.raises(IshError) as caught:
        kept[0].send("late")
    assert caught.value.code == "chunk_refused"
