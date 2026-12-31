"""The operation_sequence steps of the handler-concurrency, cancellation and cleanup cases (handler_overlap, handler_cancel_poll,
async_handler_refusal, host_task_cancel, token_release), through the public SDK; the shared case descriptions say what each proves."""

from __future__ import annotations

import asyncio
import os
import threading
import time
from typing import Any

from ish import Agent, Cancellation, Context, Metrics, Persistence, Sandbox, SideEffect, _kernel
from ish.errors import IshError
from ish.types import ChatMessage

import python_host
from python_host import AgentHandlers, ToolHandler, WorkflowOver, invoke

PROBE_SECONDS = 0.1
POLL_LIMIT_SECONDS = 5.0


def _workflow() -> WorkflowOver:
    handle = invoke("persistence.create", {"mode": "memory"})["handle"]
    return python_host.workflow_over(handle)


def _close(workflow: WorkflowOver) -> None:
    invoke("handle.close", {"handle": workflow.handle})


def _graph(workflow_id: str, handler: str, items: int) -> dict:
    """A graph of one `map_fan_out` node (or one plain step when `items` is 0) served by the handler `handler`."""
    node = ({"id": "node", "kind": "step", "handler": handler} if items == 0 else
            {"id": "node", "kind": "map_fan_out", "handler": handler, "items_path": "items", "output_key": "mapped", "max_concurrency": items})
    return {"workflow_id": workflow_id, "initial_state": {"items": list(range(items))},
            "graph": {"entry": "node", "max_steps": 5, "nodes": [node], "edges": {"node": ["END"]}}}


def _two_step_graph(workflow_id: str, first: str, after: str) -> dict:
    """A graph of the step `first` followed by the step `after` (Rust checks the call's token between steps)."""
    return {"workflow_id": workflow_id, "initial_state": {},
            "graph": {"entry": "first", "max_steps": 5,
                      "nodes": [{"id": "first", "kind": "step", "handler": first},
                                {"id": "second", "kind": "step", "handler": after}],
                      "edges": {"first": ["second"], "second": ["END"]}}}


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
        request = {} if spec.get("max_concurrency") is None else {"max_concurrency": spec.get("max_concurrency")}
        fleet = python_host.open_async_fleet(request, {"worker": handler})
        try:
            reported = fleet.opened("max_concurrency")
            for number in range(items):
                fleet.launch({"subagent_name": "worker", "prompt": f"p{number}"})
            fleet.drain({"timeout_seconds": 30})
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
    outer, seen, finished = Cancellation(), [], threading.Event()

    def poll(_name: str, _args: Any, cancel: Cancellation) -> Any:
        outer.cancel()
        # The call ends at Rust's cancel, which may be before this function returns: poll late, so the read below has to wait for it.
        time.sleep(0.2)
        deadline = time.monotonic() + POLL_LIMIT_SECONDS
        while time.monotonic() < deadline and not cancel.is_cancelled():
            pass
        seen.append(cancel.is_cancelled())
        finished.set()
        raise IshError("operation cancelled", "stream_cancelled", {})

    handlers = {"poll": ToolHandler.blocking(poll), "after": python_host.tool_handler(lambda _name, _args: {"ok": 1})}
    workflow, request = _workflow(), _two_step_graph("cancel_poll", "poll", "after")
    if spec["call"] == "blocking":
        code = _code_of(lambda: workflow.run_graph(request, handlers, None, outer))
    else:
        code = _code_of(lambda: asyncio.run(workflow.run_graph_async(request, handlers, None, outer)))
    finished.wait(POLL_LIMIT_SECONDS)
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
    code = _code_of(lambda: workflow.run_graph(_graph("async_refusal", "later", 0), {}, handler))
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


def _stream(fail: bool) -> Any:
    def model(_request: Any) -> Any:
        if fail:
            raise RuntimeError("model failed")
        return {"content": "done"}

    return python_host.open_stream({"user_prompt": "go"}, AgentHandlers(model=python_host.model_handler(model)))


def token_release(spec: dict) -> dict:
    """`token_release`: every end of a stream, and a close that fails in Rust, leave no native token behind."""
    scenario = spec["scenario"]
    before = _live_tokens()
    out: dict = {}
    if scenario == "close_error":
        # There is no client to close first: closing the stream's native handle in Rust makes Rust's close of the stream fail.
        stream = _stream(False)
        invoke("handle.close", {"handle": stream._stream.id()})
        out["close_code"] = _code_of(stream.close)
        out["second_close_ok"] = _code_of(stream.close) is None
    else:
        stream = _stream(scenario == "error")
        if scenario == "result":
            _code_of(stream.result)
        else:
            _code_of(lambda: list(stream))
        out["released"] = _live_tokens() == before  # read at the end of the stream, before any close
        stream.close()
        return out
    out["released"] = _live_tokens() == before
    return out


def lazy_close(spec: dict) -> dict:
    """`lazy_close`: a class closed twice is closed, whatever calls it next (`handle_closed`; it is never made again)."""
    metrics = Metrics()
    metrics.close()
    first_close_ok = _code_of(metrics.close) is None
    use_code = _code_of(metrics.snapshot)
    return {"first_close_ok": first_close_ok, "use_code": use_code, "second_close_ok": _code_of(metrics.close) is None}


def after_the_end(spec: dict) -> dict:
    """`after_the_end`: what an object kept past its call, or past its close, answers."""
    kept: list = []

    def keep(_arguments: Any, cancellation: Any) -> bool:
        kept.append(cancellation)
        return True

    outer = Cancellation()
    persistence = Persistence(mode="memory")
    try:
        SideEffect(persistence).execute("intent", "step", "keep", "stable_idempotency", keep, cancellation=outer)
    finally:
        persistence.close()
    before = kept[0].is_cancelled()
    outer.cancel()
    sandbox = Sandbox(root_dir=os.environ["ISH_CONFORMANCE_STORAGE_DIR"])
    sandbox.close()
    return {"cancelled_before": before, "cancelled_after": kept[0].is_cancelled(), "accessor_code": _code_of(sandbox.root_dir)}


def storage_directory(spec: dict) -> dict:
    """`storage_directory`: a Context built over a storage directory answers it from `storage_directory()` right after construction (the
    method, never a property; Rust answers the canonical path), and one built without a storage directory answers none."""
    directory = os.environ["ISH_CONFORMANCE_STORAGE_DIR"]
    with_storage = Context(storage_dir=directory)
    without_storage = Context()
    try:
        found = with_storage.storage_directory()  # Rust answers the canonical path: absolute, and the directory it made carries the name asked for
        return {"directory": found is not None and os.path.isabs(found) and os.path.basename(found) == os.path.basename(directory),
                "no_directory": without_storage.storage_directory() is None}
    finally:
        with_storage.close()
        without_storage.close()


def close_warnings(spec: dict) -> dict:
    """`close_warnings`: a sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close."""
    sandbox = Sandbox(root_dir=os.environ["ISH_CONFORMANCE_STORAGE_DIR"])
    before = sandbox.close_warnings()
    sandbox.close()
    after = sandbox.close_warnings()
    sandbox.close()
    return {"before": before is None, "after": after is None, "closed_twice": sandbox.close_warnings() is None}


def failing_model_stream(spec: dict) -> dict:
    """`failing_model_stream`: a streamed run whose model handler fails ends the event loop normally, and result() reports the failure."""
    def fail(*_args: Any) -> Any:
        raise RuntimeError("the model is down")

    stream = Agent(model_handler=fail).stream("go")
    loop_code = _code_of(lambda: [None for _ in stream])
    result_code = _code_of(stream.result)
    stream.close()
    return {"loop_ended": loop_code is None, "loop_code": loop_code or "none", "result_code": result_code}


def typed_history(spec: dict) -> dict:
    """`typed_history`: a run whose history, built from the SDK's own message type, holds a user message with its content never set."""
    asked = []

    def model(*_args: Any) -> Any:
        asked.append(True)
        return {"content": "answered"}

    message: ChatMessage = {"role": "user"}
    code = _code_of(lambda: Agent(model_handler=model).run("next", history=[message]))
    return {"code": code or "none", "model_asked": bool(asked)}


STEPS = {"handler_overlap": handler_overlap, "handler_cancel_poll": handler_cancel_poll, "async_handler_refusal": async_handler_refusal,
         "host_task_cancel": host_task_cancel, "token_release": token_release, "lazy_close": lazy_close,
         "storage_directory": storage_directory, "close_warnings": close_warnings, "failing_model_stream": failing_model_stream,
         "typed_history": typed_history, "after_the_end": after_the_end}
