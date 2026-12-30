"""Every object that serves host functions is collected when nobody closes it, and its functions are let go: an owned handle is released and
Rust's closed notice arrives; a run's functions end with the run."""

import gc
import time
import weakref
from typing import Any, Callable

import pytest

from ish import Agent, Fleet, Graph, HttpServer, Persistence, SandboxBackend, Subagent, Tool, types


class Marker:
    """What a host function holds."""


def tool(marker: Marker) -> Tool:
    return Tool("run", "Runs.", "text: string", lambda arguments, cancellation: marker)


def holding(marker: Marker) -> Agent:
    return Agent(
        tools=[tool(marker)],
        model_handler=lambda request, chunks: types.ModelResponse(content=type(marker).__name__),
        on_event=lambda event: None if marker else None,  # holds the marker, answers nothing
    )


OBJECTS: dict[str, Callable[[Marker], Any]] = {
    "Persistence": lambda marker: Persistence(storage=lambda request: marker, storage_close=lambda: marker),
    "SandboxBackend": lambda marker: SandboxBackend(
        execute=lambda command: marker, upload_files=lambda upload: marker, download_files=lambda download: marker, close=lambda session: marker
    ),
    "Fleet": lambda marker: Fleet([Subagent("worker", "Works.", lambda arguments, cancellation: marker)]),
    "HttpServer": lambda marker: HttpServer([tool(marker)], port=0),
    "Graph": lambda marker: Graph().add_node("work", lambda arguments, cancellation: marker),
    "Agent": lambda marker: holding(marker).run("x"),
    "AgentStream": lambda marker: holding(marker).stream("x"),
    "AgentSession": lambda marker: holding(marker).start_session(),
}


@pytest.mark.parametrize("name", OBJECTS)
def test_an_object_serving_host_functions_that_nobody_closes_is_collected(name: str) -> None:
    def dropped() -> "weakref.ref[Marker]":
        marker = Marker()
        OBJECTS[name](marker)
        return weakref.ref(marker)

    held = dropped()
    for _ in range(500):
        gc.collect()
        if held() is None:
            return
        time.sleep(0.02)
    pytest.fail(f"{name} was never collected")
