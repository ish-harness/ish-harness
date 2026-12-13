"""Rust abandons a pending host request (`__ish_cancel`) when a run is cancelled: an async host model and a read-only
host tool waiting on the run's event loop see asyncio.CancelledError."""

from mock_model import host_model
import asyncio
from types import SimpleNamespace

import pytest

from ish._ish_core import NativeCancellationToken, NativeRunner


class _BlockingModel:
    """An async-only host model (no `_generate_sync`) that waits until it is cancelled."""

    def __init__(self, tool_call=False):
        self.started, self.cancelled, self.calls, self.tool_call = asyncio.Event(), asyncio.Event(), 0, tool_call

    async def generate_async(self, messages, tools=None, chunks=None, **_kwargs):
        self.calls += 1
        if self.tool_call and self.calls == 1:
            return SimpleNamespace(content="", tool_calls=[SimpleNamespace(id="c1", name="wait", arguments={})])
        self.started.set()
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            self.cancelled.set()
            raise


class _ReadOnlyTool:
    name, description, read_only = "wait", "Wait until cancelled", True

    def __init__(self):
        self.started, self.cancelled = asyncio.Event(), asyncio.Event()

    async def __call__(self, **_kwargs):
        self.started.set()
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            self.cancelled.set()
            raise
        return "never"


async def _cancel_when(started, runner):
    token = NativeCancellationToken()
    run = asyncio.ensure_future(asyncio.to_thread(runner.run_sync, {"trace_id": "tr", "system_prompt": "sys", "user_prompt": "hi"}, cancellation_token=token))
    await asyncio.wait_for(started.wait(), timeout=5)
    token.cancel()
    with pytest.raises(BaseException) as raised:
        await asyncio.wait_for(run, timeout=5)
    return raised.value


@pytest.mark.asyncio
async def test_cancelling_a_run_cancels_the_pending_async_host_model():
    model = _BlockingModel()
    error = await _cancel_when(model.started, NativeRunner(host_model(model), []))
    await asyncio.wait_for(model.cancelled.wait(), timeout=5)
    assert "cancel" in str(error).lower() or isinstance(error, asyncio.CancelledError)


@pytest.mark.asyncio
async def test_cancelling_a_run_interrupts_an_in_flight_read_only_host_tool():
    model, tool = _BlockingModel(tool_call=True), _ReadOnlyTool()
    error = await _cancel_when(tool.started, NativeRunner(host_model(model), [tool]))
    await asyncio.wait_for(tool.cancelled.wait(), timeout=5)
    assert "cancel" in str(error).lower() or isinstance(error, asyncio.CancelledError)
    assert model.calls == 1  # the run ended with the tool: no further model turn


def test_an_ish_cancel_notice_abandons_only_the_named_request():
    from ish import _kernel

    session = _kernel._Session({}, None, None, None)
    first, second = _kernel._Pending(session.id), _kernel._Pending(session.id)
    _kernel._pending.update({101: first, 102: second})
    try:
        _kernel._notify(0, b"__ish_cancel", b'{"id": 101, "reason": "timeout"}', session.id)
        assert first.is_cancelled() and not second.is_cancelled()
        session.release()  # the native call returned: its other pending requests are abandoned too
        assert second.is_cancelled()
    finally:
        _kernel._pending.pop(101, None), _kernel._pending.pop(102, None)
