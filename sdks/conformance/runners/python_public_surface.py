"""The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes."""

from __future__ import annotations

import asyncio
import os
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

from ish import A2aRouter, Agent, Cancellation, Evaluation, Fleet, Graph, HttpServer, McpServer, Model, Persistence, Subagent, Tool, Workflow, errors, types
from ish.errors import IshError, JobNotFoundError, ModelFailureError


def _refused_with_a_wait(_case: dict) -> dict:
    model = {"provider": "openai_chat", "name": "gpt-4.1", "base_url": f"{os.environ['ISH_CONFORMANCE_MOCK_URL']}/refusing", "api_key": "conformance-test-key",
             "retry_attempts": 1}
    try:
        Agent(model_config=model).run("x")
    except ModelFailureError as error:
        return {"code": error.code, "retry_after_seconds": error.details.retry_after_seconds}
    return {"code": None}


def _fleet_store_warnings(case: dict) -> dict:
    folder = Path(case.get("storage_path") or os.environ["ISH_CONFORMANCE_STORAGE_DIR"])

    def codes(name: str) -> list[str]:
        with Fleet([], db_path=str(folder / name)) as fleet:
            return [warning.code for warning in fleet.warnings() or []]

    return {"private": codes("private.db"), "linked": codes("fleet.db")}


def _run_claim(_case: dict) -> dict:
    with Persistence() as persistence:

        def prepare() -> Any:
            return Evaluation.prepare_run([{"id": "a", "input": "x"}], persistence=persistence, run_id="run-1")

        abandoned = prepare()
        try:
            prepare().close()
            claimed = False
        except IshError:
            claimed = True
        released = Evaluation.release_run_claim("run-1", persistence=persistence)
        again = Evaluation.release_run_claim("run-1", persistence=persistence)
        prepare().close()
        abandoned.close()
        return {"claimed": claimed, "released": released.released, "run_id": released.run_id, "released_again": again.released, "prepared_again": True}


def _pulls(_case: dict) -> dict:
    gate = threading.Event()

    def model(_request: Any, chunks: Any) -> types.ModelResponse:
        chunks.send("a")
        gate.wait(30)
        for text in "bcd":
            chunks.send(text)
        return types.ModelResponse(content="abcd")

    async def main() -> dict:
        with Agent(model_handler=model).stream("x") as stream:
            while (await stream.next_async()).event_type != "token":
                pass
            stop = Cancellation()
            waiting = asyncio.ensure_future(stream.next_async(cancellation=stop))
            await asyncio.sleep(0)
            stop.cancel()
            try:
                cancelled = (await waiting).data
            except IshError as error:
                cancelled = error.code
            at_once = asyncio.gather(stream.next_async(), stream.next_async())
            gate.set()
            events = [*await at_once, await stream.next_async()]
            while await stream.next_async() is not None:
                pass
            return {"cancelled": cancelled, "texts": [event.data for event in events], "content": stream.result().content}

    return asyncio.run(main())


def _model_settings(_case: dict) -> dict:
    def system(text: str) -> list[types.ChatMessage]:
        return [{"role": "system", "content": [{"type": "text", "text": text}]}]

    def code_of(model: Model, prompt: str) -> str | None:
        try:
            model.generate(prompt)
        except IshError as error:
            return error.code
        return None

    name = "openai_chat:gpt-4.1"
    model = Model(name, messages=system("from the constructor"), tools=[{"name": "lookup", "description": "Look up a word", "parameters": {"type": "object"}}])
    model.generate("first")
    model.generate("second", messages=system("from the call"))
    started = time.monotonic()
    failed = code_of(Model(name, timeout=0.5), "ish-hang-until-cancelled")
    # the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
    return {"timeout": failed if time.monotonic() - started < 15 else "late",
            "model_config": code_of(Model(name, model_config={"provider": "openai_chat", "name": "gpt-4.1"}), "third")}


def _debug_text_pairs(_case: dict) -> dict:
    text = repr(types.AgentRequestLayerResponse(request=[{"name": "conformance-name", "value": "conformance-value"}]))
    return {"placeholder": "<redacted>" in text, "name": "conformance-name" in text, "value": "conformance-value" in text}


_NOT_UNICODE = "a\ud800b"


def _failed_run(handler: Callable[..., Any], **members: Any) -> IshError | None:
    try:
        Agent(model_handler=handler, **members).run("x")
    except IshError as error:
        return error
    return None


def _handler_errors(_case: dict) -> dict:
    def raising(error: Exception) -> IshError | None:
        def fail(_request: Any, _chunks: Any) -> Any:
            raise error

        return _failed_run(fail)

    class Unreadable(JobNotFoundError):
        def __str__(self) -> str:
            raise ValueError("no text")

    class NoMessage(Exception):
        pass

    mistyped = raising(IshError("host refused", "interrupted", {"stop_reason": 7, "extra": "x"}))
    unreadable = raising(Unreadable("", errors.JobNotFoundDetails(job_id="job-7")))
    unnamed = raising(NoMessage())
    return {
        "mistyped": {"code": mistyped.code, "details": sorted({"stop_reason", "extra"} & set(mistyped.raw_details))},
        "unreadable": {"code": unreadable.code, "job_id": unreadable.details.job_id, "named": "Unreadable" in str(unreadable)},
        "no_message": {"named": "NoMessage" in str(unnamed)},
    }


def _lone_surrogate(_case: dict) -> dict:
    def seen(error: IshError | None) -> dict:
        return {"code": error.code, "message": str(error)}

    def answer(_request: Any, _chunks: Any) -> types.ModelResponse:
        return types.ModelResponse(content="ok")

    def call_the_tool(request: Any, _chunks: Any) -> types.ModelResponse:
        if request.messages[-1]["role"] == "tool":
            return types.ModelResponse(content="done")
        return types.ModelResponse(tool_calls=[types.ToolCall(id="call_1", name="look", arguments={"a": "1"})])

    def request() -> IshError | None:
        try:
            Agent(model_handler=answer).run(_NOT_UNICODE)
        except IshError as error:
            return error
        return None

    def fail(_request: Any, _chunks: Any) -> Any:
        raise ValueError(_NOT_UNICODE)

    tool = Tool("look", "Looks.", "a: string", lambda _arguments, _cancellation: _NOT_UNICODE)
    return {
        "request": seen(request()),
        "model_answer": seen(_failed_run(lambda _request, _chunks: types.ModelResponse(content=_NOT_UNICODE))),
        "tool_result": seen(_failed_run(call_the_tool, tools=[tool])),
        "handler_message": "a\ufffdb" in str(_failed_run(fail)),
    }


def _cancelled_calls(_case: dict) -> dict:
    def code_of(call: Any) -> str | None:
        try:
            call()
        except IshError as error:
            return error.code
        return None

    stop_model = Cancellation()
    timer = threading.Timer(0.5, stop_model.cancel)
    timer.start()
    model = code_of(lambda: Model("openai_chat:gpt-4.1").generate("ish-hang-until-cancelled", cancellation=stop_model))

    stop_run = Cancellation()

    def stop(_state: Any, _cancellation: Any) -> Any:
        stop_run.cancel()
        return {}

    graph = Graph(entry="stop")
    graph.add_node("stop", stop)
    graph.add_node("after", lambda _state, _cancellation: {})
    graph.add_edge("stop", "after")
    graph.add_edge("after", "END")
    runner = Workflow("cancelled-calls")
    workflow = code_of(lambda: runner.run_graph(graph, {}, cancellation=stop_run))
    runner.close()
    graph.close()
    return {"model": model, "workflow": workflow}


def _configuration_calls_nothing(_case: dict) -> dict:
    called: list[str] = []

    def model(request: Any, _chunks: Any) -> types.ModelResponse:
        called.append("model")
        if request.messages[-1]["role"] == "tool":
            return types.ModelResponse(content="done")
        return types.ModelResponse(tool_calls=[types.ToolCall(id="call_1", name="lookup_order", arguments={"order": "A1"})])

    def look_up(arguments: Any, _cancellation: Any) -> str:
        called.append(f"lookup_order {arguments['order']}")
        return "shipped"

    agent = Agent(model_handler=model, tools=[Tool("lookup_order", "Look up an order by its number.", "order: string", look_up)])
    configuration = agent.configuration()
    before_the_run = list(called)
    agent.run("Find order A1.")
    return {"tools": configuration.tools, "models": configuration.models, "called": before_the_run, "called_by_a_run": called}


def _failing_storage_close(_case: dict) -> dict:
    closes: list[int] = []

    def finish() -> None:
        closes.append(1)
        raise OSError("disk close failed")

    store = Persistence(storage=lambda _request: {}, storage_close=finish)
    answer: dict = {}
    try:
        store.close()
    except IshError as error:
        answer = {"code": error.code, "message": str(error)}
    try:
        store.flush()
    except IshError as error:
        answer["after_close"] = error.code
    store.close()
    return {**answer, "closed_again": True, "close_calls": len(closes)}


def _duplicate_function_names(_case: dict) -> dict:
    listing = {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
    run = Tool("run", "Run.", "prompt: string", lambda _arguments, _cancellation: "done")
    worker = Subagent("worker", "Works.", lambda _arguments, _cancellation: "done")

    def refusal(call: Callable[[], object]) -> list | None:
        try:
            call()
        except IshError as error:
            return [error.code, str(error)]
        return None

    server = McpServer()
    mcp = refusal(lambda: server.handle(listing, [run, run]))
    registered = len(server.handle(listing, [run])["result"]["tools"])
    return {"http_server": refusal(lambda: HttpServer([run, run], port=0)), "fleet": refusal(lambda: Fleet([worker, worker])),
            "reserved_subagent": refusal(lambda: Fleet([Subagent("__ish_cancel", "Works.", lambda _arguments, _cancellation: "done")])),
            "a2a_router": refusal(lambda: A2aRouter().send({"sender": "client", "recipient": "run", "payload": {}}, [run, run])),
            "mcp_server": mcp, "registered_after": registered}


def _storage_without_close(_case: dict) -> dict:
    store = Persistence(storage=lambda _request: {})
    store.close()
    answer: dict = {}
    try:
        store.flush()
    except IshError as error:
        answer["after_close"] = error.code
    store.close()
    return {**answer, "closed_again": True}


PROBES: dict[str, Callable[[dict], dict]] = {
    "duplicate_function_names": _duplicate_function_names,
    "storage_without_close": _storage_without_close,
    "refused_with_a_wait": _refused_with_a_wait,
    "fleet_store_warnings": _fleet_store_warnings,
    "run_claim": _run_claim,
    "pulls": _pulls,
    "cancelled_calls": _cancelled_calls,
    "model_settings": _model_settings,
    "debug_text_pairs": _debug_text_pairs,
    "handler_errors": _handler_errors,
    "lone_surrogate": _lone_surrogate,
    "configuration_calls_nothing": _configuration_calls_nothing,
    "failing_storage_close": _failing_storage_close,
}


def public_surface(case: dict) -> dict:
    return PROBES[case["probe"]](case)
