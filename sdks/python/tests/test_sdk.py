"""Behaviour of the generated Python SDK against the in-process core (mirrors crates/ish-harness/tests/sdk.rs)."""

import asyncio
import math

import pytest

from ish import *


@pytest.fixture
def client():
    c = IshClient.open(ClientOptions())
    yield c
    c.close()


def test_an_operation_returns_its_typed_response(client):
    response = client.crypto_sha256(CryptoSha256Request(text="abc"))
    assert response.sha256 == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"


def test_a_closed_client_fails_with_rusts_error():
    c = IshClient.open(ClientOptions())
    c.close()
    c.close()
    with pytest.raises(IshError) as caught:
        c.crypto_sha256(CryptoSha256Request())
    assert caught.value.code == "client_closed"
    assert caught.value.message == "the ISH client is closed"


def test_rust_refuses_a_non_finite_number(client):
    with pytest.raises(IshError) as caught:
        client.agent_run(AgentRunRequest(timeout=math.nan), AgentHandlers())
    assert caught.value.code == "invalid_argument"


def test_a_facade_owns_its_handle_and_close_is_idempotent(client):
    scratch = Scratchpad.create(client, ScratchpadCreateRequest())
    assert scratch.handle_id()
    scratch.close()
    scratch.close()
    with pytest.raises(IshError) as caught:
        scratch.handle_id()
    assert caught.value.code == "handle_closed"


def test_the_async_form_matches_the_blocking_form(client):
    request = CryptoSha256Request(text="abc")
    blocking = client.crypto_sha256(request)
    assert asyncio.run(client.crypto_sha256_async(request)) == blocking


def host_model(calls):
    def model(request, chunks, cancellation):
        calls.append(1)
        tool_result = any(m.role == "tool" for m in request.messages or [])
        if len(calls) == 1 and not tool_result:
            call = ToolCall(id="call_1", name="echo", arguments={"text": "hi"})
            return ModelResponse(tool_calls=[call])
        return ModelResponse(content="done")

    return ModelHandler.blocking(model)


def test_an_agent_run_serves_host_tools_and_a_host_model(client):
    seen = []

    def echo(name, arguments, cancellation):
        assert name == "echo"
        seen.append(arguments)
        return "echoed"

    handlers = AgentHandlers(
        tools=[HostTool(descriptor=ToolDescriptor(name="echo", description="Echo", parameters={}), handler=ToolHandler.blocking(echo))],
        model=host_model([]),
    )
    response = client.agent_run(AgentRunRequest(user_prompt="say hi"), handlers)
    assert response.content == "done"
    assert response.tool_calls_count == 1
    assert len(seen) == 1


def test_a_failing_host_tool_reports_its_own_message(client):
    def boom(name, arguments, cancellation):
        raise RuntimeError("boom")

    handlers = AgentHandlers(
        tools=[HostTool(descriptor=ToolDescriptor(name="echo", description="Echo", parameters={}), handler=ToolHandler.blocking(boom))],
        model=host_model([]),
    )
    with pytest.raises(IshError) as caught:
        client.agent_run(AgentRunRequest(user_prompt="x", tool_errors="raise"), handlers)
    assert caught.value.code == "host_callback_failed"
    assert "boom" in caught.value.message


def test_an_agent_stream_iterates_events_and_returns_the_result(client):
    stream = client.agent_stream(AgentRunRequest(user_prompt="x"), AgentHandlers(model=host_model([1])))
    events = list(stream)
    assert events
    assert stream.next() is None and stream.next() is None  # Rust answers after the end; the SDK holds no end state
    assert stream.result().content == "done"
    stream.close()
    stream.close()


def test_an_async_host_handler_runs_in_the_async_form(client):
    async def model(request, chunks, cancellation):
        return ModelResponse(content="async done")

    handlers = AgentHandlers(model=ModelHandler.asynchronous(model))
    response = asyncio.run(client.agent_run_async(AgentRunRequest(user_prompt="x"), handlers))
    assert response.content == "async done"


def test_close_async_offloads_to_worker_thread():
    import threading

    c = IshClient.open(ClientOptions())
    caller_thread = threading.get_ident()
    close_threads = []
    orig_close = c.close

    def tracked_close():
        close_threads.append(threading.get_ident())
        orig_close()

    c.close = tracked_close
    asyncio.run(c.close_async())
    assert c.is_closed()
    assert len(close_threads) == 1
    assert close_threads[0] != caller_thread


def live_tokens():
    from ish import _kernel

    return _kernel.native_library().ish_ffi_cancellation_token_live_count()


def test_every_end_of_a_stream_and_a_failed_close_leave_no_native_token():
    c = IshClient.open(ClientOptions())
    before = live_tokens()
    stream = c.agent_stream(AgentRunRequest(user_prompt="x"), AgentHandlers(model=host_model([1])))
    assert list(stream)
    assert live_tokens() == before
    stream.close()
    stream = c.agent_stream(AgentRunRequest(user_prompt="x"), AgentHandlers(model=host_model([1])))
    assert list(stream)
    assert stream.result() is not None
    assert live_tokens() == before
    stream.close()
    stream = c.agent_stream(AgentRunRequest(user_prompt="x"), AgentHandlers(model=host_model([1])))
    c.close()
    with pytest.raises(IshError):
        stream.close()
    assert live_tokens() == before


def test_a_cancellation_reads_rusts_token_and_a_call_runs_under_it():
    from ish import _kernel

    library = _kernel.native_library() or _kernel.load_native()
    cancellation = Cancellation()
    token = cancellation._token
    assert library.ish_ffi_cancellation_token_is_cancelled_id(token) == 0 and not cancellation.is_cancelled()
    library.ish_ffi_cancellation_token_cancel_id(token)
    assert cancellation.is_cancelled()
    assert cancellation.wait(0) is True
    del cancellation
    import gc

    gc.collect()
    assert library.ish_ffi_cancellation_token_is_cancelled_id(token) == 0, "the token is released when the Cancellation is collected"


def test_a_handler_registered_async_is_refused_before_it_runs_in_a_blocking_call(client):
    invoked = []

    async def model(request, chunks, cancellation):
        invoked.append(1)
        return ModelResponse(content="x")

    with pytest.raises(IshError) as caught:
        client.agent_run(AgentRunRequest(user_prompt="x"), AgentHandlers(model=ModelHandler.asynchronous(model)))
    assert caught.value.code == "async_handler_in_sync_call" and not invoked

    def returns_awaitable(request, chunks, cancellation):
        invoked.append(2)
        return model(request, chunks, cancellation)

    with pytest.raises(IshError) as caught:
        client.agent_run(AgentRunRequest(user_prompt="x"), AgentHandlers(model=ModelHandler.blocking(returns_awaitable)))
    assert caught.value.code == "async_handler_in_sync_call" and invoked == [2]


def test_agent_stream_close_cleans_up_when_client_already_closed():
    c = IshClient.open(ClientOptions())
    stream = c.agent_stream(AgentRunRequest(user_prompt="x"), AgentHandlers(model=host_model([1])))
    c.close()
    with pytest.raises(IshError) as caught:
        stream.close()
    assert caught.value.code == "client_closed"
    assert stream._stream.closed
    stream.close()


def test_parse_and_decode_validation(client):
    from ish import _kernel

    assert _kernel.parse('{"a": 1}') == {"a": 1}
    for bad in ("NaN", "Infinity", "-Infinity", '{"x": NaN}'):
        with pytest.raises(IshError) as caught:
            _kernel.parse(bad)
        assert caught.value.code == "decode_failed"

    assert _kernel.decode(str, "ok") == "ok"
    assert _kernel.decode(int, 42) == 42
    assert _kernel.decode(float, 3) == 3.0
    assert isinstance(_kernel.decode(float, 3), float)
    assert _kernel.decode(bool, True) is True
    assert _kernel.decode(A2aDispatchStatus, "dispatched") == A2aDispatchStatus.DISPATCHED
    assert _kernel.decode(Condition, {"all": []}) == ConditionAll(all=[])

    bad_cases = [
        (str, 123),
        (bool, 1),
        (int, True),
        (int, "1"),
        (float, True),
        (float, "1.5"),
        (list[str], None),
        (list[str], "abc"),
        (dict[str, int], None),
        (dict[str, int], []),
        (CryptoSha256Request, None),
        (CryptoSha256Request, []),
        (A2aDispatchStatus, 123),
        (A2aDispatchStatus, None),
    ]
    for hint, value in bad_cases:
        with pytest.raises(IshError) as caught:
            _kernel.decode(hint, value)
        assert caught.value.code == "decode_failed"

    with pytest.raises(IshError) as caught:
        _kernel.decode(Condition, {"unknown_variant_xyz": 1})
    assert caught.value.code == "invalid_argument"


def test_typed_details_with_none_code_and_valid_details(client):
    err_no_code = IshError("plain", code=None, details={"a": 1})
    assert err_no_code._typed_details() is None

    err_with_details = ApprovalRequiredError("need ok", ApprovalRequiredDetails(kind="tool", reason="check"))
    typed = err_with_details.typed_details()
    assert typed is not None
    assert typed.kind == "tool"
    assert typed.reason == "check"


def test_failure_report_includes_host_error_type():
    import json
    from ish import _kernel

    plain = json.loads(_kernel.failure_report(RuntimeError("boom")))
    assert plain == {"type": "HostError", "message": "boom"}

    typed = json.loads(_kernel.failure_report(ApprovalRequiredError("wait", ApprovalRequiredDetails(kind="tool"))))
    assert typed["type"] == "HostError"
    assert typed["code"] == "approval_required"
    assert typed["message"] == "wait"


def test_nul_byte_in_library_path_raises_nul_byte():
    from ish import _kernel

    with pytest.raises(IshError) as caught:
        _kernel.locate("bad\0path", None)
    assert caught.value.code == "nul_byte"

    with pytest.raises(IshError) as caught2:
        _kernel.load_native("bad\0path")
    assert caught2.value.code == "nul_byte"


def test_empty_selected_routes_relay_subject_not_registered(client):
    from ish import _kernel
    from ish.agent import _routes

    routes = _routes(AgentHandlers(), [], [])
    assert "__ish_host_subagent" in routes
    assert "__ish_host_persistence" in routes
    with pytest.raises(IshError) as caught:
        routes["__ish_host_subagent"]("__ish_host_subagent", {"subagent_name": "missing_sub"}, _kernel.Cancellation(), 1)
    assert caught.value.code == "host_callback_not_registered"
    assert "subagent" in caught.value.message

