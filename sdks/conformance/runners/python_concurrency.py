"""The operation_sequence steps of the handler-concurrency, cancellation and cleanup cases (handler_overlap, handler_cancel_poll,
async_handler_refusal, host_task_cancel, token_release), through the public SDK; the shared case descriptions say what each proves."""

from __future__ import annotations

import asyncio
import threading
import time
from typing import Any

from ish import (AgentHandlers, AgentRunRequest, AsyncFleetDrainRequest, AsyncFleetLaunchRequest, AsyncJobsOpenFleetRequest, Cancellation, ClientOptions, DurableWorkflow, DurableWorkflowOptions,
                 IshClient, IshError, ModelHandler, ModelResponse, ToolHandler, WorkflowGraphRunRequest)
from ish import _kernel

import python_host
from python_host import client, invoke, typed

PROBE_SECONDS = 0.1
POLL_LIMIT_SECONDS = 5.0


def _workflow() -> DurableWorkflow:
    handle = invoke("persistence.create", {"mode": "Memory"})["handle"]
    return DurableWorkflow.borrow(client(), handle, DurableWorkflowOptions())


def _close(workflow: DurableWorkflow) -> None:
    invoke("handle.close", {"handle": workflow.handle_id()})


def _graph(workflow_id: str, handler: str, items: int) -> WorkflowGraphRunRequest:
    """A graph of one `map_fan_out` node (or one plain step when `items` is 0) served by the handler `handler`."""
    node = ({"id": "node", "kind": "step", "handler": handler} if items == 0 else
            {"id": "node", "kind": "map_fan_out", "handler": handler, "items_path": "items", "output_key": "mapped", "max_concurrency": items})
    return typed(WorkflowGraphRunRequest, {"workflow_id": workflow_id, "initial_state": {"items": list(range(items))},
                                           "graph": {"entry": "node", "max_steps": 5, "nodes": [node], "edges": {"node": ["END"]}}})


def _two_step_graph(workflow_id: str, first: str, after: str) -> WorkflowGraphRunRequest:
    """A graph of the step `first` followed by the step `after` (Rust checks the call's token between steps)."""
    return typed(WorkflowGraphRunRequest, {"workflow_id": workflow_id, "initial_state": {},
                                           "graph": {"entry": "first", "max_steps": 5,
                                                     "nodes": [{"id": "first", "kind": "step", "handler": first},
                                                               {"id": "second", "kind": "step", "handler": after}],
                                                     "edges": {"first": ["second"], "second": ["END"]}}})


class _Overlap:
    """A handler that records how many of its invocations run together."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.running = self.peak = self.served = 0

    def __call__(self, _name: str, _args: Any) -> Any:
        with self.lock:
            self.running += 1
            self.peak = max(self.peak, self.running)
        time.sleep(PROBE_SECONDS)
        with self.lock:
            self.running -= 1
            self.served += 1
        return {"ok": 1}


def handler_overlap(spec: dict) -> dict:
    """`handler_overlap`: the most handlers of one call that ran at once (blocking graph run, async graph run, async fleet)."""
    probe, items, call = _Overlap(), int(spec["items"]), spec["call"]
    handler = python_host.tool_handler(probe)
    reported = None
    if call in ("blocking", "async"):
        workflow = _workflow()
        request = _graph(f"overlap_{call}", "probe", items)
        if call == "blocking":
            workflow.run_graph(request, {"probe": handler})
        else:
            asyncio.run(workflow.run_graph_async(request, {"probe": handler}))
        _close(workflow)
    else:
        request = AsyncJobsOpenFleetRequest(max_concurrency=spec.get("max_concurrency"))
        fleet = client().open_async_fleet(request, {"worker": handler})
        try:
            reported = fleet.opened().max_concurrency
            for number in range(items):
                fleet.launch(typed(AsyncFleetLaunchRequest, {"subagent_name": "worker", "prompt": f"p{number}"}))
            fleet.drain(typed(AsyncFleetDrainRequest, {"timeout_seconds": 30}))
        finally:
            fleet.close()
    return {"served": probe.served, "peak": probe.peak, "overlapped": probe.peak > 1, "reported_bound": reported}


def _code_of(action: Any) -> str | None:
    try:
        action()
    except IshError as error:
        return error.code
    return None


def handler_cancel_poll(spec: dict) -> dict:
    """`handler_cancel_poll`: a synchronous handler cancels the call's Cancellation, then polls its own until Rust's state flips."""
    outer, seen = Cancellation(), []

    def poll(_name: str, _args: Any, cancel: Cancellation) -> Any:
        outer.cancel()
        deadline = time.monotonic() + POLL_LIMIT_SECONDS
        while time.monotonic() < deadline and not cancel.is_cancelled():
            pass
        seen.append(cancel.is_cancelled())
        raise IshError("operation cancelled", "stream_cancelled")

    handlers = {"poll": ToolHandler.blocking(poll), "after": python_host.tool_handler(lambda _name, _args: {"ok": 1})}
    workflow, request = _workflow(), _two_step_graph("cancel_poll", "poll", "after")
    if spec["call"] == "blocking":
        code = _code_of(lambda: workflow.run_graph(request, handlers, None, outer))
    else:
        code = _code_of(lambda: asyncio.run(workflow.run_graph_async(request, handlers, None, outer)))
    _close(workflow)
    return {"code": code, "observed": bool(seen) and seen[0]}


def async_handler_refusal(spec: dict) -> dict:
    """`async_handler_refusal`: a blocking call whose handler is registered asynchronous, or returns an awaitable."""
    invoked = []

    async def coroutine(_name: str, _args: Any, _cancel: Cancellation) -> Any:
        invoked.append(1)
        return {"ok": 1}

    def returns_awaitable(name: str, args: Any, cancel: Cancellation) -> Any:
        invoked.append(1)
        return coroutine(name, args, cancel)

    registered = spec["handler"] == "registered_async"
    handler = ToolHandler.asynchronous(coroutine) if registered else ToolHandler.blocking(returns_awaitable)
    workflow = _workflow()
    code = _code_of(lambda: workflow.run_graph(_graph("async_refusal", "later", 0), {"later": handler}))
    _close(workflow)
    return {"code": code, "invoked": bool(invoked)}


def host_task_cancel(_spec: dict) -> dict:
    """`host_task_cancel`: cancelling the asyncio task of an in-flight call cancels the Rust operation; the running handler sees it."""
    started, finished, seen = threading.Event(), threading.Event(), []

    def wait(_name: str, _args: Any, cancel: Cancellation) -> Any:
        started.set()
        deadline = time.monotonic() + POLL_LIMIT_SECONDS
        while time.monotonic() < deadline and not cancel.is_cancelled():
            time.sleep(0.005)
        seen.append(cancel.is_cancelled())
        finished.set()
        return {"ok": 1}

    async def run() -> None:
        task = asyncio.ensure_future(workflow.run_graph_async(_graph("host_task", "wait", 0), {"wait": ToolHandler.blocking(wait)}))
        while not started.is_set():
            await asyncio.sleep(0.005)
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass

    workflow = _workflow()
    asyncio.run(run())
    _close(workflow)
    # The call ends at Rust's cancel; the handler is still polling and ends on its next turn.
    finished.wait(POLL_LIMIT_SECONDS)
    return {"handler_saw_cancel": bool(seen) and seen[0]}


def _live_tokens() -> int:
    return _kernel.native_library().ish_ffi_cancellation_token_live_count()


def _stream(owner: IshClient, fail: bool) -> Any:
    def model(_request: Any) -> Any:
        if fail:
            raise RuntimeError("model failed")
        return {"content": "done"}

    return owner.agent_stream(AgentRunRequest(user_prompt="go"), AgentHandlers(model=python_host.model_handler(model)))


def token_release(spec: dict) -> dict:
    """`token_release`: every end of a stream, and a close that fails in Rust, leave no native token behind."""
    scenario = spec["scenario"]
    before = _live_tokens()
    out: dict = {}
    if scenario == "close_error":
        owner = IshClient.open(ClientOptions())
        stream = _stream(owner, False)
        owner.close()
        out["close_code"] = _code_of(stream.close)
        out["second_close_ok"] = _code_of(stream.close) is None
    else:
        stream = _stream(client(), scenario == "error")
        if scenario == "result":
            _code_of(stream.result)
        else:
            _code_of(lambda: list(stream))
        out["released"] = _live_tokens() == before  # read at the end of the stream, before any close
        stream.close()
        return out
    out["released"] = _live_tokens() == before
    return out


STEPS = {"handler_overlap": handler_overlap, "handler_cancel_poll": handler_cancel_poll, "async_handler_refusal": async_handler_refusal,
         "host_task_cancel": host_task_cancel, "token_release": token_release}
