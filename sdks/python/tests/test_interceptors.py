from mock_model import MockModel
import pytest
import asyncio
from ish import (
    Agent,
    tool,
    ModelResponse,
    ToolCall,
)
from ish.primitives.interceptors import OTelGenAIInterceptor, OTelInterceptor


def test_otel_exporter_timeout_default_is_left_to_rust(monkeypatch):
    requests = []

    def create(self, operation, payload):
        requests.append((operation, payload))
        return {"handle": "otel-test", "endpoint": "http://localhost:4318/v1/traces", "headers": {}}

    monkeypatch.setattr(OTelInterceptor, "_rust_otel", create)

    OTelInterceptor()
    OTelInterceptor(
        service_name="custom-service",
        headers={"x-test": "value"},
        trace_export_data="full",
        export_to_memory=True,
        disabled=True,
        export_timeout=2.5,
    )
    OTelGenAIInterceptor()

    assert requests[0][0] == "otel.exporter.create"
    assert requests[0][1] == {"genai": False}
    assert requests[1][1] == {
        "service_name": "custom-service",
        "headers": {"x-test": "value"},
        "trace_export_data": "full",
        "export_to_memory": True,
        "disabled": True,
        "export_timeout": 2.5,
        "genai": False,
    }
    assert requests[2][1] == {"genai": True}


@tool(name='greet', description='Say hello.')
async def greet(name: str) -> str:
    """Say hello."""
    return f"Hello, {name}!"


async def test_read_only_sync_tool_factory_can_return_loop_bound_awaitable():
    caller_loop = asyncio.get_running_loop()

    async def delayed_value():
        assert asyncio.get_running_loop() is caller_loop
        await asyncio.sleep(0)
        return "complete"

    @tool(name='sync_factory', description='Test helper for sync_factory.', read_only=True)
    def sync_factory():
        return delayed_value()

    agent = Agent(
        name="sync-factory-awaitable",
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="sync_factory", arguments={})],
                ),
                ModelResponse(content="done", tool_calls=[]),
            ]
        ),
        tools=[sync_factory],
    )

    result = await agent.run("use the tool")
    assert result.content == "done"


@pytest.mark.asyncio
async def test_sync_callback_cannot_block_its_own_running_loop():
    from ish.primitives.runner import _run_python_awaitable

    async def callback():
        return "done"

    with pytest.raises(RuntimeError, match="use the async Agent API"):
        _run_python_awaitable(callback())


def test_sync_callback_without_running_loop_uses_asyncio_run():
    from ish.primitives.runner import _run_python_awaitable

    async def callback():
        await asyncio.sleep(0)
        return "done"

    assert _run_python_awaitable(callback()) == "done"


async def test_agent_composes_rust_observers_after_host_callback():
    from ish import Metrics

    metrics = Metrics()
    ignored = Metrics()
    exporter = OTelInterceptor(export_to_memory=True)

    async def host_callback(request):
        if request["event"] == "after_model":
            return {**request["context"], "duration_ms": 42.0}
        return None

    try:
        agent = Agent(
            model=MockModel([ModelResponse(content="done", tool_calls=[])]),
            native_lifecycle=host_callback,
            lifecycle_observers=[
                {"kind": "metrics", "handle": metrics.handle, "events": ["after_model"]},
                {"kind": "metrics", "handle": ignored.handle, "entity_types": ["tool"]},
                {"kind": "otel_exporter", "handle": exporter.handle, "entity_types": ["model"]},
            ],
        )
        result = await agent.run("say done")
        assert result.content == "done"
        assert metrics.snapshot() == {
            "calls": {"model": 1}, "errors": 0, "total_duration_ms": 42.0,
        }
        assert ignored.snapshot()["calls"] == {}
        assert len(exporter.exported_spans) == 1
    finally:
        exporter.close()
        ignored.close()
        metrics.close()
