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
        tools=[HostTool(descriptor=ToolDescriptor(name="echo", description="Echo"), handler=ToolHandler.blocking(echo))],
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
        tools=[HostTool(descriptor=ToolDescriptor(name="echo"), handler=ToolHandler.blocking(boom))],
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
    assert stream.result().content == "done"
    stream.close()
    stream.close()


def test_an_async_host_handler_runs_in_the_async_form(client):
    async def model(request, chunks, cancellation):
        return ModelResponse(content="async done")

    handlers = AgentHandlers(model=ModelHandler.asynchronous(model))
    response = asyncio.run(client.agent_run_async(AgentRunRequest(user_prompt="x"), handlers))
    assert response.content == "async done"
