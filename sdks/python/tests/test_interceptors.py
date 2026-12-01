import pytest
import asyncio
from types import SimpleNamespace
from ish import (
    Agent,
    tool,
    InterceptorRegistry,
    LifecycleContext,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
    CycleDetectionInterceptor,
)
from ish.primitives.runner import _WrappedModel
from ish.primitives.interceptors import OTelGenAIInterceptor, OTelInterceptor


@pytest.mark.asyncio
async def test_lifecycle_registry_awaits_generic_awaitable_results():
    events = []
    registry = InterceptorRegistry()
    loop = asyncio.get_running_loop()

    def sync_hook(_ctx):
        future = loop.create_future()
        loop.call_soon(future.set_result, None)
        events.append("called")
        return future

    registry.before()(sync_hook)
    await registry.emit_before(
        LifecycleContext(trace_id="trace", entity_type="model", entity_name="test")
    )
    assert events == ["called"]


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


@pytest.mark.asyncio
async def test_lifecycle_registry_propagates_cancellation_to_awaited_future():
    registry = InterceptorRegistry()
    pending = asyncio.get_running_loop().create_future()
    registry.before()(lambda _ctx: pending)
    task = asyncio.create_task(
        registry.emit_before(
            LifecycleContext(trace_id="trace", entity_type="model", entity_name="test")
        )
    )
    await asyncio.sleep(0)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert pending.cancelled()


@pytest.mark.asyncio
async def test_stream_chunk_dispatch_schedules_generic_awaitable_results():
    events = []
    registry = InterceptorRegistry()
    loop = asyncio.get_running_loop()

    def sync_hook(_ctx, chunk):
        future = loop.create_future()
        loop.call_soon(lambda: (events.append(chunk), future.set_result(None)))
        return future

    registry.on_stream_chunk(sync_hook)
    registry.emit_stream_chunk(
        LifecycleContext(trace_id="trace", entity_type="model", entity_name="test"),
        "token",
    )
    await asyncio.sleep(0)
    assert events == ["token"]


@pytest.mark.asyncio
async def test_model_runner_dispatches_stream_chunks_to_registered_hooks():
    chunks = []
    registry = InterceptorRegistry()
    registry.on_stream_chunk(lambda ctx, chunk: chunks.append((ctx.entity_name, chunk)))
    model = MockModel([ModelResponse(content="complete response")])
    agent = Agent(model=model, interceptors=registry)

    await agent.run("Respond")
    await asyncio.sleep(0)

    assert chunks == [("llm", "complete response")]


def test_model_runner_emits_error_hook_when_host_model_raises():
    failures = []
    registry = InterceptorRegistry()
    registry.on_error()(lambda ctx: failures.append((ctx.entity_name, ctx.error)))

    class BrokenModel:
        model_name = "broken-model"

        def _generate_sync(self, _messages, **_kwargs):
            raise RuntimeError("provider failed")

    runner = SimpleNamespace(
        current_history=[],
        primitives={},
        interceptors=registry,
        _get_active_tool_schemas=lambda: [],
    )
    wrapped = _WrappedModel(BrokenModel(), runner)

    with pytest.raises(RuntimeError, match="provider failed"):
        wrapped.generate([])

    assert failures == [("broken-model", "provider failed")]


@pytest.mark.asyncio
async def test_cycle_callback_awaits_generic_future_result():
    events = []
    loop = asyncio.get_running_loop()

    def on_cycle(_info):
        future = loop.create_future()
        loop.call_soon(lambda: (events.append("cycle"), future.set_result(None)))
        return future

    detector = CycleDetectionInterceptor(
        max_repeated_calls=2, action="callback", on_cycle=on_cycle
    )
    ctx = LifecycleContext(
        trace_id="trace",
        entity_type="tool",
        entity_name="repeat",
        input_payload={"x": 1},
    )
    await detector.before_tool(ctx)
    await detector.before_tool(ctx)
    assert events == ["cycle"]


@tool
async def greet(name: str) -> str:
    """Say hello."""
    return f"Hello, {name}!"


@pytest.mark.asyncio
async def test_lifecycle_hooks(tmp_path):
    events = []

    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def log_before(ctx: LifecycleContext):
        events.append(f"before:{ctx.entity_type.value}:{ctx.entity_name}")

    @interceptors.after()
    async def log_after(ctx: LifecycleContext):
        events.append(f"after:{ctx.entity_type.value}:{ctx.entity_name}")

    mock_model = MockModel(
        [
            ModelResponse(
                content="Greeting you",
                tool_calls=[ToolCall(name="greet", arguments={"name": "Developer"})],
            ),
            ModelResponse(content="Done!", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="greeter",
        model=mock_model,
        tools=[greet],
        interceptors=interceptors,
        persistence=SQLiteLogger(db_path=str(tmp_path / "mid.db")),
    )

    await agent.run("Say hi")

    # Events sequence should record:
    # 1. before:model:llm
    # 2. after:model:llm
    # 3. before:tool:greet
    # 4. after:tool:greet
    # 5. before:model:llm
    # 6. after:model:llm
    assert events == [
        "before:model:llm",
        "after:model:llm",
        "before:tool:greet",
        "after:tool:greet",
        "before:model:llm",
        "after:model:llm",
    ]


@pytest.mark.asyncio
async def test_async_tool_and_interceptors_keep_the_callers_event_loop():
    caller_loop = asyncio.get_running_loop()
    observed_loops = []
    interceptors = InterceptorRegistry()

    @interceptors.before()
    async def before(ctx: LifecycleContext):
        observed_loops.append(asyncio.get_running_loop())

    @interceptors.after()
    async def after(ctx: LifecycleContext):
        observed_loops.append(asyncio.get_running_loop())

    @tool
    async def loop_bound_tool() -> str:
        """Use an async dependency owned by the caller loop."""
        observed_loops.append(asyncio.get_running_loop())
        await asyncio.sleep(0)
        return "complete"

    loop_bound_tool.read_only = True

    agent = Agent(
        name="loop-bound-callbacks",
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="loop_bound_tool", arguments={})],
                ),
                ModelResponse(content="done", tool_calls=[]),
            ]
        ),
        tools=[loop_bound_tool],
        interceptors=interceptors,
    )

    result = await agent.run("use the tool")

    assert result.content == "done"
    assert observed_loops
    assert all(loop is caller_loop for loop in observed_loops)


@pytest.mark.asyncio
async def test_read_only_sync_tool_factory_can_return_loop_bound_awaitable():
    caller_loop = asyncio.get_running_loop()

    async def delayed_value():
        assert asyncio.get_running_loop() is caller_loop
        await asyncio.sleep(0)
        return "complete"

    @tool
    def sync_factory():
        return delayed_value()

    sync_factory.read_only = True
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


@pytest.mark.asyncio
async def test_after_tool_interceptor_failure_propagates_after_single_tool_execution():
    calls = []
    interceptors = InterceptorRegistry()

    @interceptors.after()
    async def fail_after_tool(ctx: LifecycleContext):
        if ctx.entity_type.value == "tool":
            raise RuntimeError("after-tool failed")

    @tool
    def side_effect() -> str:
        calls.append("executed")
        return "done"

    agent = Agent(
        model=MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[ToolCall(name="side_effect", arguments={})],
                ),
            ]
        ),
        tools=[side_effect],
        interceptors=interceptors,
    )

    with pytest.raises(RuntimeError, match="after-tool failed"):
        await agent.run("run the tool")
    assert calls == ["executed"]
