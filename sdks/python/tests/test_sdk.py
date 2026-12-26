"""Behaviour of the generated Python SDK against the in-process core (mirrors crates/ish-harness/tests/sdk.rs)."""

import _thread
import asyncio
import ctypes
import gc
import json
import math
import sys
import threading
import time
import weakref
from types import SimpleNamespace

import pytest

import ish
from ish import Agent, AsyncTool, Cancellation, Context, Mailbox, Sandbox, Security, Tool, errors, types
from ish import _kernel
from ish._operations import Operations
from ish.errors import ApprovalRequiredDetails, ApprovalRequiredError, IshError


def test_an_unencodable_agent_request_never_opens_a_host(monkeypatch):
    calls = []
    monkeypatch.setattr(_kernel, "open_retained", lambda *args: calls.append("opened"))
    agent = Agent(model_handler=lambda *args: calls.append(args))
    with pytest.raises((IshError, TypeError, ValueError)):
        agent.run("hello", model_config=object())
    assert calls == []


def test_a_call_token_inherits_cancellation_without_cancelling_its_parent():
    from ish._kernel import linked

    parent = Cancellation()
    child, unlink = linked(parent)
    child.cancel()
    assert child.is_cancelled() and not parent.is_cancelled()
    unlink()
    child, unlink = linked(parent)
    parent.cancel()
    assert child.is_cancelled()
    unlink()


def test_an_unexpected_error_while_waiting_for_cancellation_is_raised():
    from ish._kernel import end_interrupted

    class Stop:
        def cancel(self):
            raise ValueError("unexpected")

    with pytest.raises(ValueError, match="unexpected"):
        end_interrupted(None, Stop())


def test_a_callback_failure_preserves_the_original_exception_as_cause():
    error = RuntimeError("original")

    def model(request, chunks):
        raise error

    with pytest.raises(IshError) as caught:
        Agent(model_handler=model).run("x")
    assert caught.value.__cause__ is error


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


def test_an_integer_above_2_to_the_53_round_trips_exactly():
    """2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer."""
    context = Context()
    context.set("n", 9007199254740993)
    assert context.get("n").value == 9007199254740993
    context.close()


def test_releasing_a_handle_after_its_close_is_harmless():
    """A release of a closed handle (the finalizer of an object closed before) answers closed=false, every time, and touches no other
    handle; the closed object stays closed."""
    first = Context()
    handle = first._cell.id()
    first.close()
    second = Context()
    second.set("k", 1)
    for _ in range(2):
        assert Operations().handle_release({"handle": handle}).closed is False
    with pytest.raises(IshError) as caught:
        first.get("k")
    assert caught.value.code == "handle_closed"
    refs = collected(first, first._cell)
    del first, caught  # the error's traceback holds this frame
    assert dead(refs), "the closed context was never collected: the test would prove nothing"
    assert second.get("k").value == 1
    assert Operations().handle_release({"handle": handle}).closed is False
    second.close()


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
    with pytest.raises(IshError, match="not_a_member") as caught:
        agent.run("x", not_a_member=1)
    assert caught.value.code == "state_unexpected"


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


def _model_server(before_reply=lambda: None):
    """A loopback model server that streams a `done` reply to every request, after `before_reply()` returns; the server and its model config."""
    import http.server

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            before_reply()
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
    return server, {"provider": "openai_chat", "name": "fixture", "base_url": f"http://127.0.0.1:{server.server_address[1]}/v1", "api_key": "fixture", "retry_attempts": 0}


@pytest.fixture
def model_config():
    """A loopback model server that streams a `done` reply to every request (a session turn is served by Rust's own model)."""
    server, config = _model_server()
    yield config
    server.shutdown()
    server.server_close()


class HeldModel:
    """A loopback model server that holds its reply: `asked` is set when a request arrived, and the reply is sent once `release` is set."""

    def __init__(self):
        self.asked, self.release = threading.Event(), threading.Event()
        self.server, self.config = _model_server(self._hold)

    def _hold(self):
        self.asked.set()
        self.release.wait(60)


@pytest.fixture
def held_model():
    model = HeldModel()
    yield model
    model.release.set()
    model.server.shutdown()
    model.server.server_close()


def test_a_stream_of_a_dropped_agent_still_runs_with_its_context():
    context = Context()
    handle = context._cell.id()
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
    handle = context._cell.id()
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


def test_a_released_run_claim_lets_the_run_id_be_prepared_again():
    persistence = ish.Persistence()
    cases = [{"id": "a", "input": "x"}]
    abandoned = ish.Evaluation.prepare_run(cases, persistence=persistence, run_id="run-1")
    with pytest.raises(IshError):
        ish.Evaluation.prepare_run(cases, persistence=persistence, run_id="run-1")
    released = ish.Evaluation.release_run_claim("run-1", persistence=persistence)
    assert (released.released, released.run_id) == (True, "run-1")
    assert ish.Evaluation.release_run_claim("run-1", persistence=persistence).released is False  # nothing is claimed any more
    ish.Evaluation.prepare_run(cases, persistence=persistence, run_id="run-1").close()
    abandoned.close()


def test_closing_a_context_a_session_uses_takes_effect_at_once(model_config):
    context = Context()
    handle = context._cell.id()
    session = Agent(context=context, model_config=model_config).start_session()
    assert core_context_is_open(handle)
    context.close()
    assert not core_context_is_open(handle)
    with pytest.raises(IshError) as caught:
        context.get("k")
    assert caught.value.code == "handle_closed"
    session.close()


def test_a_session_whose_folder_is_gone_is_loaded_with_a_cwd_and_keeps_it(tmp_path, model_config):
    for name in ("root/old", "root/new"):
        (tmp_path / name).mkdir(parents=True)
    root = tmp_path / "root"
    with ish.Persistence(path=str(tmp_path / "sessions.db")) as persistence, Sandbox(root_dir=str(root)) as sandbox:
        agent = Agent(model_config=model_config, persistence=persistence, sandbox=sandbox)
        with agent.start_session(cwd="old") as session:
            session_id = session.id()
        (root / "old").rmdir()
        for options in ({}, {"cwd": "old"}, {"cwd": ".."}):
            with pytest.raises(IshError) as caught:
                agent.load_session(session_id, **options)
            assert caught.value.code == "invalid_argument"
        agent.load_session(session_id, cwd="new").close()
        asyncio.run(agent.load_session_async(session_id)).close()
        (root / "new").rmdir()
        with pytest.raises(IshError, match="new.*load the session with a cwd"):
            agent.load_session(session_id)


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


def session_agent(tool, read_only=True):
    """An agent whose model calls the async tool `echo` once in each turn and then answers with the tool's result."""

    def model(request, chunks):
        last = request.messages[-1]
        if last["role"] == "tool":
            return types.ModelResponse(content="".join(part["text"] for part in last["content"]))
        return types.ModelResponse(tool_calls=[types.ToolCall(id="c", name="echo", arguments={"text": "a"})])

    return Agent(tools=[AsyncTool("echo", "Echo", "text: string", tool, read_only=read_only)], model_handler=model)


def in_time(function, *args):
    """The result of `function` on a thread of its own; the test fails, and does not hang, when it takes too long."""
    outcome: dict = {}

    def run():
        try:
            outcome["result"] = function(*args)
        except BaseException as error:
            outcome["error"] = error

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    thread.join(60)
    assert outcome, "the call hangs"
    if "error" in outcome:
        raise outcome["error"]
    return outcome["result"]


def test_a_session_opened_on_an_event_loop_outlives_the_loop():
    async def echo(arguments, cancellation):
        await asyncio.sleep(0)
        return "echoed"

    session = in_time(asyncio.run, session_agent(echo).start_session_async())

    async def turn():
        stream = await session.prompt_async("x")
        async for _ in stream:
            pass
        return (await stream.result_async()).content

    def blocking_turn():
        stream = session.prompt("x")
        list(stream)
        return stream.result().content

    assert in_time(asyncio.run, turn()) == "echoed", "under a second loop"
    assert in_time(blocking_turn) == "echoed", "with no loop"
    session.close()


def test_a_blocking_pull_on_the_thread_of_the_sessions_loop_fails_the_async_tool_and_does_not_hang():
    invoked = []

    async def echo(arguments, cancellation):
        invoked.append(1)
        return "echoed"

    async def turns():
        session = await session_agent(echo).start_session_async()
        blocked = session.prompt("x")
        list(blocked)  # on the loop's own thread: the loop cannot run the tool
        in_the_pull = list(invoked)
        served = await session.prompt_async("x")
        async for _ in served:
            pass
        with pytest.raises(IshError) as caught:
            blocked.result()
        await session.close_async()
        return caught.value.code, in_the_pull, (await served.result_async()).content

    refused, in_the_pull, served = in_time(asyncio.run, turns())
    assert refused == "async_handler_in_sync_call" and in_the_pull == []
    assert served == "echoed" and invoked == [1], "the refused call is not run late"


def while_a_tool_waits(block, read_only=True):
    """What `block(session, stream)` answers on the thread of the session's loop while the turn's async tool waits on that loop, how the turn
    ended (its `turn_end`) and whether the tool's Cancellation fired."""

    async def turns():
        started, release, fired = asyncio.Event(), asyncio.Event(), []

        async def echo(arguments, cancellation):
            started.set()
            await release.wait()
            fired.append(cancellation.is_cancelled())
            return "echoed"

        session = await session_agent(echo, read_only).start_session_async()
        events = await session.events_async()
        stream = await session.prompt_async("x")
        await started.wait()
        answer = block(session, stream)
        release.set()
        end = None
        async for event in events:
            if event.kind == "turn_end":
                end = event.payload
                break
        while not fired:
            await asyncio.sleep(0)
        await session.close_async()
        return answer, end, fired[0]

    return in_time(asyncio.run, turns())


def refusal(end):
    return (end.get("error") or {}).get("code")


def test_a_blocking_pull_made_while_the_async_tool_already_waits_on_the_loop_refuses_the_tool():
    events, end, fired = while_a_tool_waits(lambda _session, stream: list(stream))
    assert events[-1].event_type == "turn_end"
    assert refusal(end) == "async_handler_in_sync_call" and fired


def test_a_blocking_pull_of_the_sessions_events_refuses_the_async_tool_it_waits_for():
    def read_to_the_end_of_the_turn(session, _stream):
        with session.events() as events:
            return next(event.kind for event in events if event.kind == "turn_end")

    kind, end, _fired = while_a_tool_waits(read_to_the_end_of_the_turn)
    assert kind == "turn_end" and refusal(end) == "async_handler_in_sync_call"


def test_a_blocking_result_that_waits_for_the_async_tool_refuses_it():
    def result(_session, stream):
        _kernel.native_call("agent.stream.close", _kernel.encode({"stream": stream._stream.id()}))  # closed and not released: `result` waits for the turn
        with pytest.raises(IshError) as caught:
            stream.result()
        return caught.value.code

    code, end, _fired = while_a_tool_waits(result)
    assert code == refusal(end) == "async_handler_in_sync_call"


def test_a_blocking_close_of_a_session_does_not_wait_for_the_async_tool_its_own_thread_holds():
    begun = time.monotonic()
    _answer, _end, fired = while_a_tool_waits(lambda session, _stream: session.close(), read_only=False)
    assert fired and time.monotonic() - begun < 9, "the close waited the grace of a cancelled call"


def test_a_blocking_turn_in_a_callback_of_the_loop_refuses_the_async_tool():
    async def echo(arguments, cancellation):
        return "echoed"

    def turn(session):
        stream = session.prompt("x")
        list(stream)
        with pytest.raises(IshError) as caught:
            stream.result()
        return caught.value.code

    async def main():
        session = await session_agent(echo).start_session_async()
        outcome = asyncio.get_running_loop().create_future()
        asyncio.get_running_loop().call_soon(lambda: outcome.set_result(turn(session)))
        code = await outcome
        await session.close_async()
        return code

    assert in_time(asyncio.run, main()) == "async_handler_in_sync_call"


@pytest.mark.parametrize("operation", ["next", "result", "close", "config", "another session"])
def test_a_blocking_call_that_ends_without_the_async_tool_refuses_nothing(operation):
    def taken(session, stream):
        events = [stream.next().event_type]
        while events[-1] != "tool_start":
            events.append(stream.next().event_type)
        return events

    def early_result(_session, stream):
        with pytest.raises(IshError) as caught:
            stream.result()
        return caught.value.code

    def another(_session, _stream):
        other = Agent(model_handler=lambda _request, _chunks: types.ModelResponse(content="other")).start_session()
        stream = other.prompt("y")
        list(stream)
        other.close()
        return stream.result().content

    calls = {
        "next": (taken, lambda events: events[0] == "turn_start"),
        "result": (early_result, lambda code: code == "stream_not_finished"),
        "close": (lambda _session, stream: stream.close(), lambda answer: answer is None),
        "config": (lambda session, _stream: session.config(), bool),
        "another session": (another, lambda content: content == "other"),
    }
    block, expected = calls[operation]
    answer, end, fired = while_a_tool_waits(block)
    assert expected(answer), answer
    assert end["stop_reason"] == "end_turn" and refusal(end) is None and not fired


def test_a_blocking_pull_of_a_run_opened_on_the_loop_refuses_its_async_tool():
    async def echo(arguments, cancellation):
        return "echoed"

    async def main():
        stream = await session_agent(echo).stream_async("x")
        list(stream)
        with pytest.raises(IshError) as caught:
            stream.result()
        return caught.value.code

    assert in_time(asyncio.run, main()) == "async_handler_in_sync_call"


def test_a_loop_that_stops_while_it_runs_a_sessions_tool_fails_the_tool():
    started = threading.Event()

    async def echo(arguments, cancellation):
        started.set()
        await asyncio.sleep(60)
        return "echoed"

    loop = asyncio.new_event_loop()
    session = in_time(loop.run_until_complete, session_agent(echo).start_session_async())
    runner = threading.Thread(target=loop.run_forever, daemon=True)
    runner.start()

    def turn():
        stream = session.prompt("x")
        assert started.wait(30)
        loop.call_soon_threadsafe(loop.stop)
        list(stream)
        return stream.result().content

    assert "event loop stopped" in in_time(turn)
    runner.join(30)
    session.close()
    for task in asyncio.all_tasks(loop):
        task.cancel()
    loop.run_until_complete(asyncio.sleep(0))
    loop.close()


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


def test_a_code_outside_the_catalogue_is_unclassified():
    from ish import _kernel

    with pytest.raises(IshError) as caught:
        _kernel.open_envelope('{"ok":false,"error":"x","code":"not_in_the_catalogue"}')
    assert caught.value.code == "unclassified_error" and caught.value.message == "x"
    known = IshError._from_envelope({"error": "x", "code": "invalid_argument", "details": {}})
    assert known.code == "invalid_argument" and known.message == "x"


def test_a_keyword_a_method_does_not_declare_is_refused():
    endpoint = ish.A2aRouter()
    calls = (
        lambda: endpoint.register_endpoint("x", bogus=1),  # type: ignore[call-arg]
        lambda: asyncio.run(endpoint.register_endpoint_async("x", bogus=1)),  # type: ignore[call-arg]
        lambda: Agent().run("hi", bogus=1),  # type: ignore[call-arg]
    )
    for call in calls:
        with pytest.raises(IshError, match="bogus") as caught:
            call()
        assert caught.value.code == "state_unexpected"


def test_rust_validates_all_call_options(monkeypatch):
    asked = []
    monkeypatch.setattr("ish._kernel.native_union_answer", lambda *call: asked.append(call))
    reject_unknown = sys.modules["ish._kernel"].reject_unknown
    reject_unknown({"a": 1}, ("a", "b"))
    reject_unknown({}, ())
    reject_unknown({"a": 1, "c": 2}, ("a", "b"))
    assert asked == [
        ("CallOptions", {"given": ["a"], "allowed": ["a", "b"]}),
        ("CallOptions", {"given": [], "allowed": []}),
        ("CallOptions", {"given": ["a", "c"], "allowed": ["a", "b"]}),
    ]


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
    return stream._session.done._arrived.wait(15)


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


PULL_FAULT_CHILD = """
import asyncio
import ctypes
from ish import Agent, types
from ish.errors import IshError


def model(request, chunks):
    return types.ModelResponse(content="done")


def check(failures, stream):
    assert failures == 1, failures
    try:
        stream.result()
    except IshError as error:
        assert error.code == "stream_closed", error
    else:
        raise AssertionError("the result after a failed pull succeeded")


stream = Agent(model_handler=model).stream("x")
failures = 0
try:
    for _event in stream:
        pass
except IshError:
    failures += 1
check(failures, stream)


async def main():
    stream = await Agent(model_handler=model).stream_async("x")
    failures = 0
    try:
        async for _event in stream:
            pass
    except IshError:
        failures += 1
    return failures, stream


check(*asyncio.run(main()))
print("pull fault child ok")
"""


def test_an_error_from_a_pull_in_the_loop_closes_the_stream():
    """An error from a pull (the pull operation itself fails in Rust, not the run) is raised by the loop once and closes the
    stream at once, so its result is Rust's stream_closed; a stream left open would answer stream_not_finished. Rust fails
    every pull in a child process (ISH_ABI_FAULT_INJECT is read once per process)."""
    import os
    import subprocess
    import sys

    hooked = os.environ.get("ISH_TEST_HOOK_LIBRARY")
    assert hooked, "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote."
    env = {**os.environ, "ISH_NATIVE_LIBRARY": hooked, "ISH_ABI_FAULT_INJECT": "agent.stream.advance"}
    child = subprocess.run([sys.executable, "-c", PULL_FAULT_CHILD], env=env, capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and "pull fault child ok" in child.stdout, child.stdout + child.stderr


EXIT_CHILD = """
from ish import Agent, types


def model(request, chunks):
    return types.ModelResponse(content="done")


stream = Agent(model_handler=model).stream("x")
stream.close()
print("exit child ok")
"""


def test_a_script_that_ends_while_rust_still_has_a_notice_to_send_exits_cleanly():
    """A script that closes a stream and ends: the run's last notice is on its way on a Rust thread while the interpreter finalizes. At
    exit Rust is told to stop calling into Python (`ish_ffi_host_quiesce`); without that the thread is killed inside Rust as it asks for
    the interpreter, which aborts the process (Python 3.11 and 3.12)."""
    import subprocess
    import sys

    for _ in range(5):
        child = subprocess.run([sys.executable, "-c", EXIT_CHILD], capture_output=True, text=True, timeout=120)
        assert child.returncode == 0 and "exit child ok" in child.stdout, f"{child.returncode} {child.stdout}{child.stderr}"


CLOSE_THEN_EXIT_CHILD = """
import sys

from ish import Agent, Tool, types

echo = Tool("echo", "Echo", "text: string", lambda arguments, cancellation: arguments)
Agent(tools=[echo], model_handler=lambda request, chunks: types.ModelResponse(content="done")).start_session().close()
if sys.argv[1] == "exit":
    sys.exit(0)
"""


def test_a_process_that_closes_a_session_and_exits_at_once_ends_cleanly():
    """The closed notice of the agent's functions may still be on its way when the interpreter finalizes."""
    import concurrent.futures
    import subprocess
    import sys

    def ended(number):
        ending = "return" if number % 2 == 0 else "exit"
        child = subprocess.run([sys.executable, "-c", CLOSE_THEN_EXIT_CHILD, ending], capture_output=True, text=True, timeout=120)
        return child.returncode, child.stdout, child.stderr

    with concurrent.futures.ThreadPoolExecutor(4) as together:
        assert set(together.map(ended, range(50))) == {(0, "", "")}


LATE_CALL_CHILD = """
import atexit


def cleanup():
    try:
        Agent(model_handler=model).run("x")
    except IshError as error:
        print("refused " + error.code)


# Registered before the import, so it runs after the SDK's own hook told Rust to stop calling into Python.
atexit.register(cleanup)

from ish import Agent, types
from ish.errors import IshError


def model(request, chunks):
    return types.ModelResponse(content="done")


assert Agent(model_handler=model).run("x").content == "done"
"""


def test_a_blocking_call_made_after_the_exit_hook_is_refused_instead_of_hanging():
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", LATE_CALL_CHILD], capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and child.stdout.strip() == "refused spawn_failed", child.stdout + child.stderr


ALIVE_RUN_CHILD = """
import atexit
import threading

asked, exiting, ended = threading.Event(), threading.Event(), []


def cleanup():
    exiting.set()
    caller.join()
    print(ended[0])


# Registered before the import, so it runs after the SDK's own hook told Rust to stop calling into Python.
atexit.register(cleanup)

from ish import Agent, types
from ish.errors import IshError


def model(request, chunks):
    asked.set()
    exiting.wait()
    return types.ModelResponse(content="done")


def call():
    try:
        ended.append(Agent(model_handler=model).run("x").content)
    except IshError as error:
        ended.append(error.code)


caller = threading.Thread(target=call, daemon=True)
caller.start()
asked.wait()
"""


def test_an_exit_handler_that_waits_for_a_live_run_does_not_hold_the_interpreter():
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", ALIVE_RUN_CHILD], capture_output=True, text=True, timeout=30)
    assert child.returncode == 0 and child.stdout.strip() == "spawn_failed", child.stdout + child.stderr


def test_importing_the_package_does_not_load_the_native_library_at_exit():
    import os
    import subprocess
    import sys

    env = {**os.environ, "ISH_NATIVE_LIBRARY": os.path.abspath("no-such-library")}
    child = subprocess.run([sys.executable, "-c", "import ish"], env=env, capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and child.stderr == "", child.stderr


INTERRUPTED_LOOP_CHILD = """
import _thread
import threading
import time

from ish import Agent, Tool, types

released = threading.Event()


def model(request, chunks):
    return types.ModelResponse(content="", tool_calls=[types.ToolCall(id="c1", name="hold", arguments={"text": "x"})])


def hold(*_arguments):
    threading.Timer(1.0, _thread.interrupt_main).start()
    released.wait(60)
    return "held"


started = time.monotonic()
try:
    for _event in Agent(model_handler=model, tools=[Tool("hold", "d", "text: string", hold)]).stream("x"):
        pass
except KeyboardInterrupt:
    released.set()
    print("interrupted", time.monotonic() - started < 30)
"""


def test_an_interrupt_ends_a_loop_over_a_blocking_stream_that_waits():
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", INTERRUPTED_LOOP_CHILD], capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and child.stdout.strip() == "interrupted True", child.stdout + child.stderr


def failing_model(request, chunks):
    raise RuntimeError("the model is down")


def assert_run_failure(stream, message):
    """`result()` of a stream whose run failed: the run's own failure, with its code and message."""
    with pytest.raises(IshError) as caught:
        stream.result()
    assert caught.value.code == "model_failure"
    assert message in caught.value.message


def test_a_failed_streamed_run_ends_the_loop_and_its_result_raises_the_failure():
    # A failed run ends the loop with no error (an agent stream of a failed run delivers no event); result() reports it.
    stream = Agent(model_handler=failing_model).stream("x")
    assert list(stream) == []
    assert_run_failure(stream, "the model is down")
    stream.close()


def test_a_failed_streamed_run_ends_the_async_loop_and_its_result_raises_the_failure():
    async def main():
        stream = await Agent(model_handler=failing_model).stream_async("x")
        events = [event async for event in stream]
        return events, stream

    events, stream = asyncio.run(main())
    assert events == []
    assert_run_failure(stream, "the model is down")
    stream.close()


def test_a_cancelled_streamed_run_ends_the_loop_and_its_result_is_cancelled():
    cancellation = Cancellation()

    def model(request, chunks):
        cancellation.cancel()
        return types.ModelResponse(content="done")

    stream = Agent(model_handler=model).stream("x", cancellation=cancellation)
    list(stream)
    assert stream.result().stop_reason == "cancelled"
    stream.close()


@pytest.fixture
def failing_model_config():
    """A loopback model server that refuses every request (HTTP 400): a session turn fails."""
    import http.server

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            body = b'{"error":{"message":"the provider is down","type":"invalid_request_error"}}'
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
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


def test_a_failed_session_turn_ends_its_streams_with_turn_end_and_its_result_raises_the_failure(failing_model_config):
    # The prompt stream and the event stream of a failed turn end it with turn_end (stop reason error, the failure's message).
    session = Agent(model_config=failing_model_config).start_session()
    turn = session.prompt("x")
    events = list(turn)
    assert events[-1].event_type == "turn_end"
    assert events[-1].data["stop_reason"] == "error"
    assert "the provider is down" in events[-1].data["message"]
    assert_run_failure(turn, "the provider is down")
    log = session.events()
    kinds = []
    for event in log:
        kinds.append(event.kind)
        if event.kind == "turn_end":
            assert event.payload["stop_reason"] == "error"
            assert "the provider is down" in event.payload["message"]
            break
    assert kinds[-1] == "turn_end"
    log.close()
    turn.close()
    session.close()


def test_ctrl_c_in_a_blocking_run_cancels_the_rust_run_and_waits_for_its_end():
    seen = []

    def interrupt(arguments, cancellation):
        _thread.interrupt_main()
        seen.append(cancellation.wait(30))
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", interrupt)], model_handler=host_model([]))
    with pytest.raises(KeyboardInterrupt):
        agent.run("x")
    assert eventually(lambda: seen == [True], 5)


def test_a_second_ctrl_c_does_not_leave_the_cancelled_run_running():
    """A tool that mutates is awaited through the cancel (Rust keeps waiting for its answer), so the blocking call is still waiting for
    its run's end when the second interrupt arrives: it goes on waiting and returns only once the run ended."""
    ended = []

    def interrupt(arguments, cancellation):
        _thread.interrupt_main()
        cancellation.wait(30)
        _thread.interrupt_main()
        time.sleep(0.5)
        ended.append(True)
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", interrupt, mutates=True)], model_handler=host_model([]))
    with pytest.raises(KeyboardInterrupt):
        agent.run("x")
    assert ended == [True], "the blocking call returned before its cancelled run ended"


def test_a_second_ctrl_c_while_the_first_cancels_the_run_does_not_leave_it_running(monkeypatch):
    """The second interrupt arrives as soon as the cancel took effect, before the call waits for its run's end again."""
    cancelled, ended, interrupted = Cancellation.cancel, [], []

    def interrupt_once(cancellation):
        cancelled(cancellation)
        if threading.current_thread() is threading.main_thread() and not interrupted:
            interrupted.append(True)
            raise KeyboardInterrupt

    def tool(arguments, cancellation):
        _thread.interrupt_main()
        cancellation.wait(30)
        time.sleep(0.5)
        ended.append(True)
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", tool, mutates=True)], model_handler=host_model([]))
    monkeypatch.setattr(Cancellation, "cancel", interrupt_once)
    with pytest.raises(KeyboardInterrupt):
        agent.run("x")
    assert interrupted == [True] and ended == [True], "the blocking call returned before its cancelled run ended"


def test_a_handlers_wait_and_on_cancel_see_a_call_that_is_already_cancelled():
    """The Cancellation a handler receives reads its call's token too: once the call is cancelled, `wait` returns at once and `on_cancel` runs
    at once, before (or without) the request's own cancel notice."""
    call = Cancellation()
    call.cancel()
    request = Cancellation()
    request._bind_parent(call._token)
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


class Boom(RuntimeError):
    """A handler's error a test can refer to weakly."""


class Unreadable(Exception):
    """An error whose own text cannot be read."""

    def __str__(self):
        raise RuntimeError("no text")


def test_a_failed_handlers_error_is_dropped_once_rust_says_no_error_will_name_it():
    """A fleet records a job handler's failure as the job's error and no error envelope ever names it: Rust says so in its answer to the
    failure report, and the error object is dropped then, not kept for the life of the fleet."""
    raised = []

    def boom(arguments, cancellation):
        error = Boom("boom " + arguments["prompt"])
        raised.append(weakref.ref(error))
        raise error

    fleet = ish.Fleet([ish.Subagent("worker", "Fails.", boom)])
    try:
        jobs = [fleet.launch("worker", str(number)).job.job_id for number in range(3)]
        fleet.drain()
        assert [fleet.get(job).status for job in jobs] == ["failed"] * 3
        assert "boom 0" in fleet.get(jobs[0]).error
        assert len(raised) == 3
        assert eventually(lambda: gc.collect() is not None and all(error() is None for error in raised), 5), "the fleet keeps its handlers' errors"
    finally:
        fleet.close()


def test_a_failure_whose_text_cannot_be_read_still_answers_its_request():
    """A handler's error whose `__str__` raises is reported by its class name: the request is answered and the run ends with that failure."""

    def model(request, chunks):
        raise Unreadable()

    with pytest.raises(IshError) as caught:
        Agent(model_handler=model).run("x")
    assert caught.value.code == "model_failure"
    assert "Unreadable" in caught.value.message


@pytest.mark.parametrize("asynchronous", [False, True], ids=["sync", "async"])
def test_cancelling_one_fleet_job_wakes_only_its_own_handler_which_keeps_running_and_answers(asynchronous):
    """Cancelling one job of a fleet cancels that job's request only (Rust's __ish_cancel notice for its id; no call's token is cancelled):
    the handler waiting on its Cancellation wakes, keeps running and still answers, and Rust waits for that answer; the handler of the
    other job running beside it is not cancelled."""
    started = {"a": threading.Event(), "b": threading.Event()}
    woke, finished = {}, set()

    def worker(arguments, cancellation):
        prompt = arguments["prompt"]
        started[prompt].set()
        woke[prompt] = cancellation.wait(10 if prompt == "a" else 3)
        time.sleep(0.05)  # still running after the notice
        finished.add(prompt)
        return f"stopped {prompt}"

    async def async_worker(arguments, cancellation):
        prompt = arguments["prompt"]
        started[prompt].set()
        deadline = time.monotonic() + (10 if prompt == "a" else 3)
        while not cancellation.is_cancelled() and time.monotonic() < deadline:
            await asyncio.sleep(0.01)
        woke[prompt] = cancellation.is_cancelled()
        await asyncio.sleep(0.05)  # still running after the notice
        finished.add(prompt)
        return f"stopped {prompt}"

    subagent = ish.AsyncSubagent("worker", "Waits on its cancellation.", async_worker) if asynchronous else ish.Subagent("worker", "Waits on its cancellation.", worker)
    fleet = ish.Fleet([subagent])
    try:
        a = fleet.launch("worker", "a").job.job_id
        b = fleet.launch("worker", "b").job.job_id
        assert started["a"].wait(20) and started["b"].wait(20), "the jobs never started"
        fleet.cancel(a)
        fleet.drain()
        assert woke == {"a": True, "b": False}, f"cancelling job a woke the handlers {woke}"
        assert finished == {"a", "b"}, "Rust did not wait for the cancelled handler's answer"
        assert fleet.get(a).status == "cancelled"
        job = fleet.get(b)
        assert (job.status, job.result) == ("completed", "stopped b")
    finally:
        fleet.close()


def test_a_handlers_wait_returns_at_once_when_its_call_is_already_cancelled():
    call = Cancellation()
    call.cancel()
    handler = _kernel.Cancellation()
    handler._bind_parent(call._token)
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


def core_session_is_open(handle):
    """Whether Rust still has the session behind `handle` (asked by the handle id, past the SDK object)."""
    try:
        Operations().session_config({"handle": handle})
    except IshError as error:
        assert "closed or never opened" in error.message
        return False
    return True


def test_a_session_released_while_its_turn_runs_stays_open_until_its_prompt_stream_is_read_to_the_end(held_model):
    # A session released by its handle (its object was collected) stays alive until its running turn's prompt stream is read to the
    # end, closed or released. The model holds its reply, so the turn is still running when the session is collected.
    session = Agent(model_config=held_model.config).start_session()
    handle = session._cell.id()
    stream = session.prompt("x")
    assert held_model.asked.wait(20), "the turn never reached the model"
    refs = collected(session, session._cell)
    del session  # only the running turn keeps the session open now
    assert dead(refs), "the session was never collected: the test would prove nothing"
    assert core_session_is_open(handle), "the session closed under its running turn"
    held_model.release.set()
    assert list(stream)
    assert stream.result().content == "done"
    stream.close()
    assert eventually(lambda: not core_session_is_open(handle)), "the session stayed open after its turn's stream was read and closed"


def test_an_unread_prompt_stream_keeps_its_unreachable_session_open_until_the_stream_is_collected(model_config):
    # The turn keeps the released session open until its stream is read to the end, closed or released: the stream's finalizer
    # (handle.release) lets it go, so an abandoned stream cannot keep the session open for ever.
    import time

    session = Agent(model_config=model_config).start_session()
    handle = session._cell.id()
    stream = session.prompt("x")
    refs = collected(session, session._cell)
    del session
    assert dead(refs), "the session was never collected: the test would prove nothing"
    time.sleep(1)  # the turn ends while nobody reads its stream
    assert core_session_is_open(handle), "the session closed under its unread turn"
    refs = collected(stream, stream._stream)
    del stream
    assert dead(refs), "the stream was never collected: the test would prove nothing"
    assert eventually(lambda: not core_session_is_open(handle)), "the session stayed open after its unread stream was collected"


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


def test_a_cancel_notice_right_after_its_request_reaches_the_handler():
    """The request's Cancellation is registered on the thread that delivers the request, before its handler thread starts: a cancel
    notice that follows at once finds it."""
    woke = []
    done = threading.Event()

    def route(name, args, cancel, rid):
        woke.append(cancel.wait(10))
        done.set()
        raise _kernel._Settled()

    session = _kernel.Session({"work": route}, None, None)
    rid = 2**63  # no request of Rust has this id: one that is over is not started
    session.receive(rid, "work", "{}")
    session.receive(0, "__ish_cancel", json.dumps({"id": rid}))
    assert done.wait(20), "the handler never finished"
    assert woke == [True], "the cancel notice that followed the request did not reach its handler"


@pytest.mark.parametrize("answer", ["future", "coroutine"])
def test_a_handler_whose_request_is_over_before_the_loop_takes_it_is_told_of_the_cancel_once(answer, monkeypatch):
    """Rust can give a request up before the event loop takes the awaitable its function returned, and the cancel notice comes only after
    that. A future runs already: its request is kept, so the notice finds the handler. A coroutine is not started any more, and what its
    function registered is told at once."""
    told, started, asked = [], [], []
    placed = _kernel._placed
    monkeypatch.setattr(_kernel, "_placed", lambda *args: (asked.append(True), placed(*args))[1])
    rid = 2**63  # no request of Rust has this id, so Rust answers that it is over
    assert _kernel.native_library().ish_ffi_callback_on_loop(rid, 0) != 0

    async def scenario():
        loop = asyncio.get_running_loop()
        running = loop.create_future()

        async def later():
            started.append(True)

        def tell():
            told.append(True)
            loop.call_soon_threadsafe(running.set_result, "woke")

        def route(name, args, cancel, rid):
            cancel.on_cancel(tell)
            return running if answer == "future" else later()

        session = _kernel.Session({"work": route}, None, loop, allow_async=True)
        session.receive(rid, "work", "{}")
        # Asked by the handler's thread and then by the loop, which runs the future to its end; or the request is forgotten.
        assert await asyncio.to_thread(eventually, lambda: len(asked) == 2 or rid not in session.pending)
        session.receive(0, "__ish_cancel", json.dumps({"id": rid}))
        assert await asyncio.to_thread(eventually, lambda: told, 5), "the handler was never told"
        assert await asyncio.to_thread(eventually, lambda: rid not in session.pending), "the request was kept after its handler ended"

    asyncio.run(scenario())
    assert told == [True]
    assert started == []


def test_a_request_given_up_between_the_two_asks_starts_no_coroutine_and_is_told_once(monkeypatch):
    """The handler's thread asks Rust first and the loop asks again when it takes the awaitable: a request given up in between is not started."""
    told, started, answers = [], [], []

    class Native:
        def __getattr__(self, name):
            return getattr(library, name)

        def ish_ffi_callback_on_loop(self, rid, loop):
            answers.append(2 if len(answers) == 2 else 0)  # as the thread starts, before the loop is asked to run it, and on the loop
            return answers[-1]

    library = _kernel.native_library()
    monkeypatch.setattr(_kernel, "native_library", Native)

    async def scenario():
        async def later():
            started.append(True)

        def route(name, args, cancel, rid):
            cancel.on_cancel(lambda: told.append(True))
            return later()

        session = _kernel.Session({"work": route}, None, asyncio.get_running_loop(), allow_async=True)
        session.receive(2**63, "work", "{}")
        assert await asyncio.to_thread(eventually, lambda: told and not session.pending), "the handler was never told"

    asyncio.run(scenario())
    assert (told, started, answers) == ([True], [], [0, 0, 2])


def test_a_request_that_is_over_before_its_thread_runs_starts_no_handler():
    Agent(model_handler=host_model([1])).run("x")  # the model request: at least one id was issued, and is over
    assert _kernel.native_library().ish_ffi_callback_on_loop(1, 0) == 2
    started = []
    session = _kernel.Session({"work": lambda *args: started.append(True)}, None, None)
    session.receive(1, "work", "{}")
    assert eventually(lambda: not session.pending)
    assert started == []


@pytest.mark.parametrize("answer", ["future", "coroutine"])
def test_a_function_refused_for_its_awaitable_in_a_blocking_call_is_told_once(answer):
    """A future runs already: its Cancellation works until it ends. A coroutine is not started, and what its function registered is told."""
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    told, started, requests, running = [], [], [], loop.create_future()

    async def later():
        started.append(True)

    def hold(text, cancellation):
        requests.append(cancellation)
        cancellation.on_cancel(lambda: told.append(True))
        return running if answer == "future" else later()

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", hold)], model_handler=host_model([]), tool_errors="raise")
    try:
        with pytest.raises(IshError) as caught:
            agent.run("x")
        assert caught.value.code == "async_handler_in_sync_call"
        assert eventually(lambda: told), "the function was never told"
        if answer == "future":
            assert requests[0].is_cancelled(), "the request was forgotten while its future runs"
    finally:
        loop.call_soon_threadsafe(running.set_result, "late")
        loop.call_soon_threadsafe(loop.stop)
        thread.join(10)
        loop.close()
    assert told == [True] and started == []


def test_a_cancel_notice_for_a_request_that_ended_leaves_nothing_behind():
    """A cancel notice can arrive after its request was answered: it names no running handler and is dropped, so a long-lived session
    does not grow by one entry per late notice."""
    session = _kernel.Session({}, None, None)
    for rid in range(100, 110):
        session.abandon("__ish_cancel", json.dumps({"id": rid}))
    kept = {name: value for name, value in vars(session).items() if isinstance(value, (set, dict, list)) and value}
    assert kept == {}, f"the session keeps {kept} for requests that already ended"


def test_a_cancellation_whose_constructor_failed_is_collected_quietly():
    """The finalizer of a Cancellation that never got its Rust token (its constructor raised) has nothing to release and raises nothing."""
    _kernel.Cancellation.__new__(_kernel.Cancellation).__del__()


def test_an_open_answer_that_is_not_an_object_raises_its_decode_error_and_releases_the_session():
    """`adopt` closes the handle an undecodable answer carries; an answer that is no object carries none, so the session is released
    and the decode error (not an AttributeError of the cleanup) is what the caller sees."""

    class Released:
        released = False

        def release(self):
            self.released = True

    session = Released()
    with pytest.raises(Exception) as caught:
        _kernel.adopt(types.AsyncJob, "not an object", session)
    assert not isinstance(caught.value, AttributeError), caught.value
    assert session.released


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


def test_an_interrupt_while_a_pull_is_answering_loses_no_event(monkeypatch):
    from ish import _kernel


    def kinds(stream):
        return [event.event_type for event in stream]

    expected = kinds(Agent(model_handler=host_model([1])).stream("x"))
    assert len(expected) > 1
    stream = Agent(model_handler=host_model([1])).stream("x")
    waited, interrupted = _kernel.Envelope.wait, []

    def interrupt_once(envelope):
        answer = waited(envelope)
        if not interrupted:
            interrupted.append(True)
            raise KeyboardInterrupt
        return answer

    monkeypatch.setattr(_kernel.Envelope, "wait", interrupt_once)
    with pytest.raises(KeyboardInterrupt):
        stream.next()
    assert kinds(stream) == expected
    stream.close()


def test_an_interrupt_ends_a_fleet_drain_while_a_job_runs():
    released, main = threading.Event(), threading.get_ident()

    def draining():
        frame = sys._current_frames()[main]
        while frame is not None and frame.f_code.co_name != "drain":
            frame = frame.f_back
        return frame is not None

    def job(arguments, cancellation):
        assert eventually(draining, 30)
        _thread.interrupt_main()
        released.wait(60)
        return "done"

    fleet = ish.Fleet([ish.Subagent("worker", "Waits.", job)])
    fleet.launch("worker", "x")
    started = time.monotonic()
    try:
        with pytest.raises(KeyboardInterrupt):
            fleet.drain(timeout_seconds=60)
        assert time.monotonic() - started < 30
    finally:
        released.set()
    assert fleet.drain(timeout_seconds=30).idle
    fleet.close()


def test_a_required_any_json_member_of_a_decoded_type_is_sent_as_null():
    assert json.loads(_kernel.encode(types.StreamEvent(event_type="x", data=None))) == {"event_type": "x", "data": None}


INTERRUPTED_EVENTS_CHILD = """
import _thread
import json
import sys
import threading

from ish import Agent

session = Agent(model_config=json.loads(sys.argv[1])).start_session()
events = session.events()
seen = 0
timer = threading.Timer(1.0, _thread.interrupt_main)
try:
    timer.start()
    while events.next() is not None:  # a `for` loop would close the stream on its way out
        seen += 1
except KeyboardInterrupt:
    for _event in session.prompt("x"):
        pass
    fresh = session.events()
    expected = [fresh.next().sequence for _ in range(seen + 1)][-1]
    print("interrupted", events.next().sequence == expected)
"""


INTERRUPTED_TURN_CHILD = """
import _thread
import json
import sys
import threading
import time

from ish import Agent

session = Agent(model_config=json.loads(sys.argv[1])).start_session()
events = session.events()
stream = events._stream.id()
ahead = events._pulls._turn("enter", stream)["ticket"]  # a pull made before this one
timer = threading.Timer(1.0, _thread.interrupt_main)
timer.start()
started = time.monotonic()
try:
    events.next()  # waits for its turn
except KeyboardInterrupt:
    early = time.monotonic() - started < 30
    for _event in session.prompt("x"):
        pass
    events._pulls._turn("leave", stream, ahead)
    fresh = session.events()
    print("interrupted", early, [events.next().sequence, events.next().sequence] == [fresh.next().sequence, fresh.next().sequence])
"""


def test_an_interrupt_ends_a_pull_that_waits_for_its_turn(model_config):
    # `interrupt_main` wakes no lock wait on any system, as Ctrl-C does not on Windows.
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", INTERRUPTED_TURN_CHILD, json.dumps(model_config)], capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and child.stdout.strip() == "interrupted True True", child.stdout + child.stderr


def test_an_interrupt_ends_a_pull_of_session_events_that_waits(model_config):
    # No turn runs, so the loop waits for an event that never comes. A pull left waiting in Rust after the interrupt would take the
    # next turn's first event from the stream.
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", INTERRUPTED_EVENTS_CHILD, json.dumps(model_config)], capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and child.stdout.strip() == "interrupted True", child.stdout + child.stderr


def gated_chunks(*behind):
    """A model that sends "a", waits, and sends the rest once it is let go; and its stream, read up to "a"."""
    released = threading.Event()

    def model(request, chunks):
        chunks.send("a")
        released.wait(60)
        for text in behind:
            chunks.send(text)
        return types.ModelResponse(content="done")

    stream = Agent(model_handler=model).stream("x")
    while stream.next().data != "a":
        pass
    return stream, released


@pytest.mark.parametrize("given_up", ["cancelled", "timed out"])
def test_a_pull_whose_task_was_given_up_takes_no_event(given_up):
    stream, released = gated_chunks("b")

    async def main():
        if given_up == "timed out":
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(stream.next_async(), 0.01)
        else:
            pull = asyncio.ensure_future(stream.next_async())
            await asyncio.sleep(0)
            pull.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pull
        released.set()
        return await stream.next_async()

    assert asyncio.run(main()).data == "b"
    stream.close()


@pytest.mark.parametrize("asynchronous", [False, True])
def test_an_event_that_cannot_be_decoded_fails_its_pull_only(monkeypatch, asynchronous):
    """The error is raised once, to the caller of that pull; the next pull goes on behind the event."""
    answered = _kernel.run_operation

    def garbled(*args):
        answer = answered(*args)
        return answer | {"event": {"data": "b"}} if (answer.get("event") or {}).get("data") == "b" else answer

    stream, released = gated_chunks("b", "c")
    released.set()
    monkeypatch.setattr(_kernel, "run_operation", garbled)
    pull = (lambda: asyncio.run(stream.next_async())) if asynchronous else stream.next
    with pytest.raises(Exception) as caught:
        pull()
    assert not isinstance(caught.value, IshError) or caught.value.code != "stream_closed"
    assert pull().data == "c"
    stream.close()


@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_cancelled_drain_leaves_the_jobs_running(asynchronous):
    """A drain cancelled after it started fails with `stream_cancelled`; the jobs it waited for go on, and a later drain waits for their end."""
    released, started, woken = threading.Event(), threading.Event(), []

    def job(arguments, cancellation):
        started.set()
        released.wait(60)
        woken.append(cancellation.is_cancelled())
        return "done"

    fleet = ish.Fleet([ish.Subagent("worker", "Waits.", job)])
    launched = fleet.launch("worker", "x").job.job_id
    assert started.wait(20)
    stop, failed = Cancellation(), []

    def drain():
        try:
            asyncio.run(fleet.drain_async(cancellation=stop, timeout_seconds=60)) if asynchronous else fleet.drain(cancellation=stop, timeout_seconds=60)
        except IshError as error:
            failed.append(error.code)

    def waiting():
        """A thread waits for the answer of the drain, which Rust therefore started."""
        for frame in sys._current_frames().values():
            names = set()
            while frame is not None:
                names.add((frame.f_code.co_name, str(frame.f_locals.get("operation", ""))))
                frame = frame.f_back
            if ("run_operation", "async_fleet.drain") in names and "wait" in {name for name, _ in names}:
                return True
        return False

    drainer = threading.Thread(target=drain, daemon=True)
    drainer.start()
    try:
        assert eventually(waiting, 20), "the drain never started"
        stop.cancel()
        drainer.join(20)
        assert failed == ["stream_cancelled"]
        assert fleet.get(launched).status == "running" and woken == []
    finally:
        released.set()
    assert fleet.drain(timeout_seconds=30).idle
    assert fleet.get(launched).status == "completed" and woken == [False]
    fleet.close()


def test_an_interrupt_as_the_call_starts_does_not_leave_the_run_going(monkeypatch):
    """Ctrl-C right after Rust started the run, before the call waits for its end."""
    spawned, started, woke, ended = _kernel.Session.spawn, threading.Event(), [], threading.Event()

    def interrupted(session, *arguments):
        spawned(session, *arguments)
        assert started.wait(20)
        raise KeyboardInterrupt

    def tool(arguments, cancellation):
        started.set()
        woke.append(cancellation.wait(5))
        ended.set()
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", tool)], model_handler=host_model([]))
    monkeypatch.setattr(_kernel.Session, "spawn", interrupted)
    with pytest.raises(KeyboardInterrupt):
        agent.run("x")
    assert ended.wait(8) and woke == [True], "the run went on after the interrupt"


def test_a_wait_during_which_the_cancelled_call_ends_reports_the_cancel(monkeypatch):
    """The call can end, and its token be released, right after `wait` read it as cancelled: `wait` does not take the answer back."""
    cancellation = Cancellation()
    cancellation.cancel()
    native = _kernel.native_union_answer

    def release_after_wait(name, value):
        answer = native(name, value)
        if name == "HostListeners" and value["action"] == "wait":
            cancellation._release()
        return answer

    monkeypatch.setattr(_kernel, "native_union_answer", release_after_wait)
    assert cancellation.wait(0) is True


def test_an_interrupt_between_two_waits_does_not_leave_the_run_going(monkeypatch):
    """Ctrl-C a second time before the first one's cancel took effect, and a third as the call goes back to its wait (`continue`)."""
    import inspect

    lines, first = inspect.getsourcelines(_kernel.end_interrupted)
    again = first + next(index for index, line in enumerate(lines) if line.strip() == "continue")
    cancelled, landed = Cancellation.cancel, []

    def interrupt_first(cancellation):
        if threading.current_thread() is threading.main_thread() and not landed:
            landed.append("cancel")
            raise KeyboardInterrupt
        cancelled(cancellation)

    def interrupt_line(frame, event, _argument):
        if frame.f_code is not _kernel.end_interrupted.__code__:
            return None
        if event == "line" and frame.f_lineno == again:
            landed.append("continue")
            raise KeyboardInterrupt
        return interrupt_line

    woke, ended = [], threading.Event()

    def tool(arguments, cancellation):
        _thread.interrupt_main()
        woke.append(cancellation.wait(5))
        ended.set()
        return "stopped"

    agent = Agent(tools=[Tool("echo", "Echo", "text: string", tool)], model_handler=host_model([]))
    monkeypatch.setattr(Cancellation, "cancel", interrupt_first)
    before = sys.gettrace()
    sys.settrace(interrupt_line)
    try:
        with pytest.raises(KeyboardInterrupt):
            agent.run("x")
    finally:
        sys.settrace(before)
    assert landed == ["cancel", "continue"]
    assert ended.wait(8) and woke == [True], "the run went on after the interrupt"


def test_a_session_start_a_load_a_server_and_a_validation_layer_the_agents_own_members_alone(monkeypatch, model_config):
    """`agent.request.layer` gets one layer, the agent's members: no prompt and no run option."""
    called, layers = _kernel.native_call, []

    def seen(operation, payload, *rest):
        if operation == "agent.request.layer":
            layers.append(json.loads(payload)["layers"])
        return called(operation, payload, *rest)

    monkeypatch.setattr(_kernel, "native_call", seen)
    agent = Agent(model_config=model_config, instructions="alone")
    agent.validate()
    session = agent.start_session()
    session.close()
    agent.load_session(session.id()).close()
    asyncio.run(agent.start_session_async()).close()
    asyncio.run(agent.load_session_async(session.id())).close()
    agent.serve_http(port=0).close()
    agents = [sent for sent in layers if sent[0] is not None and "instructions" in sent[0]]  # a method's own request is layered too
    assert [len(sent) for sent in agents] == [1] * 6, layers
    assert all(sent[0]["instructions"] == "alone" for sent in agents)


def test_an_async_call_runs_in_the_context_of_its_caller():
    """The worker thread of a call sees the caller's ContextVars: a property of the caller's own dataclass, read as the request is written, and the pull of a stream."""
    import contextvars
    import dataclasses

    request_id = contextvars.ContextVar("request_id", default="unset")

    @dataclasses.dataclass
    class Own:
        name: str = dataclasses.field(default="", init=False)

        def __getattribute__(self, name):
            return request_id.get() if name == "name" else super().__getattribute__(name)

    async def main():
        request_id.set("r-1")
        context = Context()
        await context.set_async("k", Own())
        stored = await context.get_async("k")
        context.close()
        return stored.value

    assert asyncio.run(main()) == {"name": "r-1"}


def test_an_answer_that_arrives_as_asyncio_run_ends_is_kept_for_the_next_pull(monkeypatch):
    """The end of `asyncio.run` cancels every task: the pull's own and the one of its worker thread."""
    expected = [event.event_type for event in Agent(model_handler=host_model([1])).stream("x")]
    stream = Agent(model_handler=host_model([1])).stream("x")
    waited, answered, ending = _kernel.Envelope.wait, threading.Event(), threading.Event()

    def hold(envelope):
        answer = waited(envelope)
        answered.set()
        ending.wait(20)
        return answer

    async def main():
        asyncio.get_running_loop().call_later(0.3, ending.set)
        pull = asyncio.ensure_future(stream.next_async())
        while not answered.is_set():
            await asyncio.sleep(0.01)
        return pull  # still pending: asyncio.run cancels it

    monkeypatch.setattr(_kernel.Envelope, "wait", hold)
    assert asyncio.run(main()).cancelled()
    monkeypatch.setattr(_kernel.Envelope, "wait", waited)
    assert [event.event_type for event in stream] == expected
    stream.close()


def test_a_pull_cancelled_before_its_thread_started_takes_nothing_and_ends():
    from concurrent.futures import ThreadPoolExecutor

    expected = [event.event_type for event in Agent(model_handler=host_model([1])).stream("x")]
    stream, release = Agent(model_handler=host_model([1])).stream("x"), threading.Event()

    async def main():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(1))
        busy = loop.run_in_executor(None, release.wait, 20)
        pull = asyncio.ensure_future(stream.next_async())
        await asyncio.sleep(0.05)
        for task in asyncio.all_tasks() - {asyncio.current_task()}:  # as asyncio.run does at its end
            task.cancel()
        started = time.monotonic()
        with pytest.raises(asyncio.CancelledError):
            await pull
        assert time.monotonic() - started < 5, "the pull waited for a thread that never started"
        release.set()
        await busy

    asyncio.run(main())
    assert [event.event_type for event in stream] == expected
    stream.close()


def test_a_request_that_cannot_be_sent_opens_nothing_for_it(monkeypatch):
    opened = []
    real = _kernel.open_agent_host
    monkeypatch.setattr(_kernel, "open_agent_host", lambda *args: opened.append(args) or real(*args))
    with pytest.raises(Exception):
        Agent().start_session(title=object())
    assert opened == []
    Agent().start_session().close()
    assert len(opened) == 1


def test_an_attribute_of_a_function_does_not_change_how_it_is_served():
    def handler(request, chunks):
        return types.ModelResponse(content="done")

    handler.is_async = True  # only the declaration (`async def`, AsyncTool, AsyncSubagent) makes a function asynchronous
    assert ish.Agent(model_handler=handler).run("x").content == "done"


MARKS = ("\0ish:NaN\0", "\0ish:+Inf\0", "\0ish:-Inf\0", "\0ish:invalid\0", "1e+9001", '"1e+9002" \\ 1e+9003')


def test_a_text_is_sent_as_it_is_whatever_it_looks_like():
    context = ish.Context()
    for text in MARKS:
        context.set(text, {text: [text]})
        assert context.get(text).value == {text: [text]}
        with pytest.raises(IshError) as caught:
            context.set(text, {text: [text, float("nan")]})
        assert caught.value.code == "invalid_argument"
    context.close()


def test_a_persistence_over_a_storage_function_sends_the_members_of_its_request(monkeypatch):
    from ish import _kernel

    sent = []
    opened = _kernel.open_retained
    monkeypatch.setattr(_kernel, "open_retained", lambda entry, payload, *rest: sent.append(json.loads(payload)) or opened(entry, payload, *rest))
    persistence = ish.Persistence(storage=lambda request: None, path="x.db", sqlite_synchronous="FULL", sqlite_busy_timeout_ms=5, capacity=8)
    persistence._handle()
    persistence.close()
    assert sent == [{"capacity": 8}]


def test_an_open_that_answers_without_a_handle_is_refused_and_retains_nothing(monkeypatch):
    monkeypatch.setattr(_kernel.native_library(), "any_entry", lambda *_: None, raising=False)
    opened = _kernel.open_envelope
    for data in ({}, {"handle": ""}, {"handle": None}):
        monkeypatch.setattr(_kernel, "open_envelope", lambda text, *rest, data=data, real=opened: data if text is None else real(text, *rest))
        session = _kernel.Session({}, None, None)
        released, release = [], session.release
        session.release = lambda: released.append(True) or release()
        with pytest.raises(IshError) as caught:
            _kernel.open_retained("any_entry", "{}", session)
        assert caught.value.code == "no_handle"
        assert released == [True]


@pytest.mark.parametrize("answer", ["[1]", "null", "{}", '{"ok": 1}', '{"ok": "yes"}'])
def test_a_normalized_answer_that_is_no_envelope_is_the_catalogues_malformed_envelope(answer):
    held = ctypes.create_string_buffer(answer.encode())
    library = SimpleNamespace(ish_ffi_envelope_normalize=lambda _: ctypes.addressof(held), ish_ffi_free=lambda _: None)
    with pytest.raises(IshError) as caught:
        _kernel._open_envelope("{}", library)
    assert caught.value.code == "envelope_malformed"

def test_typed_error_details_follow_the_catalogue():


    for details, present in [({"reason": "r", "total_tokens": 7, "total_cost_usd": 0.5, "kind": 4}, True), ({"reason": "r"}, False)]:
        with pytest.raises(errors.BudgetExceededError) as caught:
            _kernel.open_envelope(json.dumps({"ok": False, "error": "x", "code": "budget_exceeded", "details": details}))
        typed = caught.value.details
        assert (typed.reason, typed.total_tokens, typed.total_cost_usd, typed.kind) == ("r", 7 if present else None, 0.5 if present else None, None)


def test_constructed_typed_error_uses_catalogue_details():
    error = errors.BudgetExceededError("budget", errors.BudgetExceededDetails(reason="r", total_tokens=7, total_cost_usd=0.5, kind=4))
    assert error.details.reason == "r" and error.details.kind is None
    assert "kind" not in error._raw_details


def test_a_date_is_refused_by_the_codec():
    import datetime

    with pytest.raises(IshError) as caught:
        _kernel.encode(datetime.date(2026, 1, 1))
    assert caught.value.code == "encode_failed"
