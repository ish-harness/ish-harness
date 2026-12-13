"""The unified error, stream, cancellation and JSON contract as the Python SDK exposes it (Rust owns each behaviour)."""
from ish import AgentRequest
import asyncio
import math

import pytest
from mock_model import host_of

from ish import Agent, EventBus, HostModelProvider, ModelResponse, ToolCall, tool
from ish.errors import (
    ApprovalRequiredError,
    CancelledError,
    HostCallbackFailedError,
    InvalidArgumentError,
    StreamHandlerFailedError,
)


def _agent(body, calls=None, **options):
    """An agent whose host model asks for the `probe` tool once, then answers "done"."""
    calls = [] if calls is None else calls

    async def generate(request):
        calls.append(request)
        if len(calls) == 1:
            return ModelResponse(content=None, tool_calls=[ToolCall(id="call_1", name="probe", arguments={"value": "x"})])
        return ModelResponse(content="done")

    probe = tool(name="probe", description="probe tool",
                 parameters={"type": "object", "properties": {"value": {"type": "string"}}})(body)
    return Agent(request=AgentRequest(agent_name="contract", model_provider=HostModelProvider(generate), tools=[probe], **options))


async def _found(value: str) -> str:
    return "found"


@pytest.mark.asyncio
async def test_host_tool_failure_in_raise_mode_is_the_typed_error_with_the_host_error_as_cause():
    raised = []

    async def failing(value: str) -> str:
        raised.append(LookupError("tool broke"))
        raise raised[-1]

    with pytest.raises(HostCallbackFailedError, match="tool broke") as error:
        await _agent(failing, tool_errors="raise").run_async("go")
    assert error.value.__cause__ is raised[-1]
    assert error.value.code == "host_callback_failed"


@pytest.mark.asyncio
async def test_a_host_tool_raising_approval_required_pauses_the_run_with_rusts_error():
    raised = []

    async def ship(value: str) -> str:
        raised.append(ApprovalRequiredError("Approval required: needs sign-off", {"reason": "needs sign-off"}))
        raise raised[-1]

    with pytest.raises(ApprovalRequiredError) as error:
        await _agent(ship).run_async("go")
    assert str(error.value) == "Approval required: needs sign-off"
    assert error.value.code == "approval_required"
    assert error.value.__cause__ is raised[-1]


@pytest.mark.asyncio
async def test_stream_starts_lazily_and_yields_rusts_events():
    calls = []
    events = _agent(_found, calls).stream_async("go")
    await asyncio.sleep(0.1)
    assert calls == []  # nothing runs before the first iteration
    assert [event.event_type async for event in events] == ["tool_start", "tool_end", "token", "done"]
    assert len(calls) == 2


@pytest.mark.asyncio
async def test_stopping_a_stream_early_closes_it_and_waits_for_the_run():
    finished = []

    async def slow(value: str) -> str:
        await asyncio.sleep(0.2)
        finished.append(True)
        return "slow"

    events = _agent(slow).stream_async("go")
    first = await events.__anext__()
    assert first.event_type == "tool_start"
    await events.close()  # no error: the run's cancellation is not raised


def test_a_failing_stream_consumer_stops_the_run_with_stream_handler_failed():
    agent = _agent(_found)
    native = host_of(agent).runner._build_native_runner(False, [])
    failure = LookupError("consumer broke")

    def consumer(_event):
        raise failure

    with pytest.raises(StreamHandlerFailedError, match="consumer broke") as error:
        native.run_sync({"trace_id": "tr_consumer", "user_prompt": "go"}, None, consumer)
    assert error.value.__cause__ is failure


@pytest.mark.asyncio
async def test_stream_applies_host_persistence_like_run():
    class Recording:
        def __init__(self):
            self.started, self.ended = [], []

        async def start_trace(self, request):
            fields = dict(request)
            self.started.append(fields)

        async def end_trace(self, request):
            fields = dict(request)
            self.ended.append(fields)

    persistence = Recording()
    events = [event async for event in _agent(_found, host_persistence=persistence).stream_async("go")]
    assert events[-1].event_type == "done"
    assert len(persistence.started) == 1 and len(persistence.ended) == 1
    assert persistence.started[0]["trace_id"] == persistence.ended[0]["trace_id"]


@pytest.mark.asyncio
async def test_cancelling_a_run_returns_after_rust_stopped_with_stream_cancelled_as_cause():
    started, saw = asyncio.Event(), []

    async def wait_for_cancel(value: str) -> str:
        started.set()
        try:
            await asyncio.sleep(10)
        except asyncio.CancelledError:
            saw.append(True)
            raise
        return "never"

    running = asyncio.ensure_future(_agent(wait_for_cancel).run_async("go"))
    await asyncio.wait_for(started.wait(), 10)
    running.cancel()
    with pytest.raises(asyncio.CancelledError) as cancelled:
        await running
    assert isinstance(cancelled.value.__cause__, CancelledError)
    assert cancelled.value.__cause__.code == "stream_cancelled"
    for _ in range(200):
        if saw:
            break
        await asyncio.sleep(0.01)
    assert saw  # the host tool saw its own cancellation


@pytest.mark.asyncio
async def test_a_pre_cancelled_token_ends_the_run_with_stream_cancelled():
    from ish import _ish_core

    native = host_of(_agent(_found)).runner._build_native_runner(False, [])
    token = _ish_core.NativeCancellationToken()
    token.cancel()
    with pytest.raises(CancelledError) as error:
        await asyncio.get_running_loop().run_in_executor(
            None, lambda: native.run_sync({"trace_id": "tr_pre", "user_prompt": "go"}, cancellation_token=token))
    assert error.value.code == "stream_cancelled"


@pytest.mark.asyncio
async def test_event_bus_poll_waits_off_the_loop_and_is_cancellable():
    bus = EventBus()
    subscription = bus.subscribe()
    waiting = asyncio.ensure_future(bus.poll_async(subscription, wait_ms=5_000))
    await asyncio.sleep(0.05)
    bus.publish("topic", payload={"n": 1})  # the loop stays free while the poll waits
    assert (await asyncio.wait_for(waiting, 5))["messages"] == ['{"n":1}']

    waiting = asyncio.ensure_future(bus.poll_async(subscription, wait_ms=10_000))
    await asyncio.sleep(0.05)
    waiting.cancel()
    with pytest.raises(asyncio.CancelledError) as cancelled:
        await waiting
    assert cancelled.value.__cause__.code == "stream_cancelled"


@pytest.mark.asyncio
async def test_big_integers_are_exact_and_non_finite_numbers_are_rejected_by_rust():
    bus = EventBus()
    subscription = bus.subscribe()
    bus.publish("n", payload={"n": 9007199254740993})
    assert "9007199254740993" in bus.poll(subscription)["messages"][0]
    for value in (math.nan, math.inf):
        with pytest.raises(InvalidArgumentError, match=r"non-finite number \(NaN or Infinity\)") as error:
            bus.publish("n", payload={"n": value})
        assert error.value.code == "invalid_argument"
