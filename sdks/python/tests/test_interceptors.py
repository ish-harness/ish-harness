from ish import AgentRequest
from mock_model import host_model, MockModel
import pytest
import asyncio
from ish import (
    Agent,
    tool,
    ModelResponse,
    ToolCall,
)
from ish import MetricsInterceptor, OTelInterceptor


def test_otel_exporter_defaults_are_left_to_rust():
    with OTelInterceptor(export_to_memory=True) as default:
        assert (default.service_name, default.trace_export_data, default.genai, default.disabled) == ("ish-agent", "digest", False, False)
        assert default.endpoint == "http://localhost:4318/v1/traces"
        assert default.headers() == {}
    with OTelInterceptor(service_name="custom-service", headers={"x-test": "value"}, trace_export_data="full",
                         export_to_memory=True, disabled=True, export_timeout_ms=2500, genai=True) as custom:
        assert custom.describe() == {
            "endpoint": "http://localhost:4318/v1/traces", "headers": {"x-test": "value"}, "service_name": "custom-service",
            "trace_export_data": "full", "export_to_memory": True, "disabled": True, "genai": True, "preset": None,
            "export_timeout": 2.5,
        }
        assert custom.observer(entity_types=["model"]) == {"kind": "otel_exporter", "handle": custom.handle, "entity_types": ["model"]}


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

    agent = Agent(request=AgentRequest(
        agent_name="sync-factory-awaitable",
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="sync_factory", arguments={})],
                ),
                ModelResponse(content="done", tool_calls=[]),
            ]
        )),
        tools=[sync_factory],
    ))

    result = await agent.run_async("use the tool")
    assert result.content == "done"


@pytest.mark.asyncio
async def test_sync_callback_cannot_block_its_own_running_loop():
    from ish.primitives.runner import _run_python_awaitable

    async def callback():
        return "done"

    with pytest.raises(RuntimeError, match="use the asynchronous form"):
        _run_python_awaitable(callback())


def test_sync_callback_without_running_loop_uses_asyncio_run():
    from ish.primitives.runner import _run_python_awaitable

    async def callback():
        await asyncio.sleep(0)
        return "done"

    assert _run_python_awaitable(callback()) == "done"


async def test_agent_composes_rust_observers_after_host_callback():
    metrics = MetricsInterceptor()
    ignored = MetricsInterceptor()
    exporter = OTelInterceptor(export_to_memory=True)

    async def host_callback(request):
        if request["event"] == "after_model":
            return {**request["context"], "duration_ms": 42.0}
        return None

    try:
        agent = Agent(request=AgentRequest(
            model_provider=host_model(MockModel([ModelResponse(content="done", tool_calls=[])])),
            lifecycle=host_callback,
            lifecycle_observers=[
                metrics.observer(events=["after_model"]),
                ignored.observer(entity_types=["tool"]),
                exporter.observer(entity_types=["model"]),
            ],
        ))
        result = await agent.run_async("say done")
        assert result.content == "done"
        assert metrics.snapshot() == {
            "calls": {"model": 1}, "errors": 0, "total_duration_ms": 42.0,
        }
        assert ignored.snapshot()["calls"] == {}
        assert len(exporter.exported_spans()) == 1
    finally:
        exporter.close()
        ignored.close()
        metrics.close()
