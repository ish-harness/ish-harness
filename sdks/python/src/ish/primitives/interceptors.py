import asyncio, inspect, json, math, time


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


def _w(cm, fn):
    with cm:
        return fn()


async def _c(_v=None):
    return _v


from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any, Literal, Optional
from ish import _ish_core
from .types import EntityType, LifecycleContext, _BaseTypeMixin
from .base import Tool, tool

HookFn = Callable[[LifecycleContext], Any | Awaitable[Any]]
StreamChunkHookFn = Callable[[LifecycleContext, str], Any | Awaitable[Any]]


class BaseInterceptor:
    async def before(self, ctx: LifecycleContext) -> None:
        await self.before_llm(
            ctx
        ) if ctx.entity_type == EntityType.MODEL else await self.before_tool(
            ctx
        ) if ctx.entity_type in (EntityType.TOOL, EntityType.WORKFLOW) else None

    async def after(self, ctx: LifecycleContext) -> None:
        await self.after_llm(
            ctx
        ) if ctx.entity_type == EntityType.MODEL else await self.after_tool(
            ctx
        ) if ctx.entity_type in (EntityType.TOOL, EntityType.WORKFLOW) else None

    before_llm = lambda self, ctx: _c((None, None)[-1])
    after_llm = lambda self, ctx: _c((None, None)[-1])
    before_tool = lambda self, ctx: _c((None, None)[-1])
    after_tool = lambda self, ctx: _c((None, None)[-1])
    on_error = lambda self, ctx: _c((None, None)[-1])
    on_stream_chunk = lambda self, ctx, chunk: _c((None, None)[-1])


class InterceptorRegistry:
    __init__ = lambda self: (
        (
            setattr(self, "_interceptors", []),
            setattr(self, "_before_hooks", []),
            setattr(self, "_after_hooks", []),
            setattr(self, "_error_hooks", []),
            setattr(self, "_stream_chunk_hooks", []),
        ),
        None,
    )[-1]
    register = lambda self, interceptor: (
        self._interceptors.append(interceptor),
        self._before_hooks.append((None, interceptor.before)),
        self._after_hooks.append((None, interceptor.after)),
        self._error_hooks.append((None, interceptor.on_error)),
        self._stream_chunk_hooks.append(interceptor.on_stream_chunk),
        None,
    )[-1]

    def before(self, entity_type: Optional[EntityType] = None):
        def dec(f: HookFn) -> HookFn:
            self._before_hooks.append((entity_type, f))
            return f

        return dec

    def after(self, entity_type: Optional[EntityType] = None):
        def dec(f: HookFn) -> HookFn:
            self._after_hooks.append((entity_type, f))
            return f

        return dec

    def on_error(self, entity_type: Optional[EntityType] = None):
        def dec(f: HookFn) -> HookFn:
            self._error_hooks.append((entity_type, f))
            return f

        return dec

    on_stream_chunk = lambda self, func: (self._stream_chunk_hooks.append(func), func)[
        -1
    ]

    async def _emit(self, hooks: list, ctx: LifecycleContext) -> None:
        for t, h in hooks:
            if (t is None or t == ctx.entity_type) and inspect.isawaitable(
                (res := h(ctx))
            ):
                await res

    async def emit_before(self, ctx: LifecycleContext) -> None:
        await self._emit(self._before_hooks, ctx)

    async def emit_after(self, ctx: LifecycleContext) -> None:
        await self._emit(self._after_hooks, ctx)

    async def emit_error(self, ctx: LifecycleContext) -> None:
        await self._emit(self._error_hooks, ctx)

    def emit_stream_chunk(self, ctx: LifecycleContext, chunk: str) -> None:
        for h in self._stream_chunk_hooks:
            _tc(
                lambda: asyncio.ensure_future(r, loop=asyncio.get_running_loop()),
                lambda _e: inspect.iscoroutine(r) and r.close(),
                RuntimeError,
            ) if inspect.isawaitable((r := h(ctx, chunk))) else None


class MetricsInterceptor(BaseInterceptor):
    __init__ = lambda self: (setattr(self, "_native", _ish_core.NativeMetrics()), None)[
        -1
    ]
    after = lambda self, ctx: _c((self._native.on_lifecycle_json(json.dumps({"phase": "after", "context": {"entity_type": ctx.entity_type.value, "duration_ms": ctx.duration_ms}})), None)[-1])
    on_error = lambda self, ctx: _c((self._native.on_lifecycle_json(json.dumps({"phase": "error", "context": {}})), None)[-1])
    call_counts = property(lambda self: self.metrics["calls"])
    errors_count = property(lambda self: self.metrics["errors"])
    total_duration_ms = property(lambda self: self.metrics["total_duration_ms"])
    metrics = property(lambda self: json.loads(self._native.snapshot_json()))


class Metrics:
    """Direct access to the Rust-owned metrics accumulator."""

    def __init__(self):
        self._native = _ish_core.NativeMetrics()
        self._closed = False

    def record_call(self, entity_type: str, duration_ms: Optional[float] = None) -> None:
        self._ensure_open()
        self._native.record_call(entity_type, duration_ms)

    def record_error(self) -> None:
        self._ensure_open()
        self._native.record_error()

    def snapshot(self) -> dict[str, Any]:
        self._ensure_open()
        return json.loads(self._native.snapshot_json())

    def close(self) -> None:
        self._closed = True

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("Metrics is closed")


class GuardrailInterceptor(BaseInterceptor):
    __init__ = lambda self, denied_commands=None, blocked_keywords=None: (
        setattr(
            self,
            "_native",
            _ish_core.NativeGuardrailChecker(
                list(denied_commands or []), list(blocked_keywords or [])
            ),
        ),
        None,
    )[-1]
    before_tool = lambda self, ctx: _c(
        (
            (hit := self._native.check(str(ctx.input_payload or "")))
            and (_ for _ in ()).throw(
                PermissionError(hit[1])
                if hit[0] == "PermissionError"
                else ValueError(hit[1])
            ),
            None,
        )[-1]
    )


class CycleDetectedError(RuntimeError):
    def __init__(self, message: str, tool_name: str, count: int, payload: Any = None):
        super().__init__(message)
        self.tool_name, self.count, self.payload = (tool_name, count, payload)


class CycleDetectionInterceptor(BaseInterceptor):
    __init__ = (
        lambda self, max_repeated_calls=3, window_size=8, action="raise", on_cycle=None: (
            (
                (
                    setattr(self, "max_repeated_calls", max_repeated_calls),
                    setattr(self, "window_size", window_size),
                    setattr(self, "action", action),
                    setattr(self, "on_cycle", on_cycle),
                ),
                setattr(self, "_cycle_handle", json.loads(_ish_core.ish_invoke_json_py("cycle_detector.create", json.dumps({"max_repeated_calls": max_repeated_calls, "window_size": window_size}))) ["data"]["handle"]),
                None,
            )[-1]
        )
    )
    detected_cycles = property(
        lambda self: json.loads(_ish_core.ish_invoke_json_py("cycle_detector.history", json.dumps({"handle": self._cycle_handle}))) ["data"]["cycles"]
    )
    async def before_tool(self, ctx: LifecycleContext) -> None:
        tn = ctx.entity_name
        envelope = json.loads(_ish_core.ish_invoke_json_py(
            "cycle_detector.before_tool",
            json.dumps({"handle": self._cycle_handle, "tool_name": tn,
                        "payload": ctx.input_payload, "action": self.action}, sort_keys=True, default=str),
        ))
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "Cycle detector operation failed"))
        result = envelope["data"]
        if result["cycle"]:
            total = result["repeated_calls"]
            if self.on_cycle and inspect.isawaitable(
                (r := self.on_cycle(result["record"]))
            ):
                await r
            self.action == "raise" and (_ for _ in ()).throw(
                CycleDetectedError(
                    result["message"],
                    tool_name=tn,
                    count=total,
                    payload=ctx.input_payload,
                )
            )
            self.action == "warn" and ctx.metadata.__setitem__(
                "cycle_warning",
                result["message"],
            )


class OTelInterceptor(BaseInterceptor):
    def __init__(
        self,
        endpoint: Optional[str] = None,
        service_name: str = "ish-agent",
        headers: Optional[dict[str, str]] = None,
        trace_export_data: str = "digest",
        export_to_memory: bool = False,
        disabled: bool = False,
        *,
        preset: Optional[Literal["langfuse", "langtrace", "phoenix"]] = None,
        api_key: Optional[str] = None,
        secret_key: Optional[str] = None,
        export_timeout: float = 5.0,
    ):
        self.service_name = service_name
        self.trace_export_data = trace_export_data.lower()
        self.export_to_memory = export_to_memory
        self.disabled = disabled
        request = {"genai": isinstance(self, OTelGenAIInterceptor)}
        if preset is not None:
            request["preset"] = preset
        if endpoint is not None:
            request["endpoint"] = endpoint
        if headers:
            request["headers"] = headers
        if api_key is not None:
            request["api_key"] = api_key
        if secret_key is not None:
            request["secret_key"] = secret_key
        if service_name != "ish-agent":
            request["service_name"] = service_name
        if trace_export_data != "digest":
            request["trace_export_data"] = trace_export_data
        if export_to_memory:
            request["export_to_memory"] = export_to_memory
        if disabled:
            request["disabled"] = disabled
        if export_timeout != 5.0:
            request["export_timeout"] = export_timeout
        resolved = self._rust_otel(
            "otel.exporter.create",
            request,
        )
        self._exporter_handle = resolved["handle"]
        self.endpoint = resolved["endpoint"]
        self.headers = resolved["headers"]
    exported_spans = property(lambda self: self._rust_otel(
        "otel.exporter.spans", {"handle": self._exporter_handle}
    )["spans"])
    _project_data = lambda self, val: _ish_core.project_otel_value_py(
        val.model_dump()
        if hasattr(val, "model_dump")
        else vars(val)
        if hasattr(val, "__dict__")
        else val,
        self.trace_export_data,
    )

    def _rust_otel(self, operation: str, payload: dict[str, Any]) -> Any:
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)
            )
        )
        if not envelope.get("ok"):
            raise ValueError(
                envelope.get("error", f"Rust {operation} operation failed")
            )
        return envelope["data"]

    _on_lifecycle = lambda self, ctx, event: _c(self._rust_otel(
        "otel.exporter.on_lifecycle", {
            "handle": self._exporter_handle,
            "request": {"event": event, "context": ctx.model_dump()},
        }
    ))
    after = lambda self, ctx: self._on_lifecycle(ctx, "after_" + ctx.entity_type.value)
    on_error = lambda self, ctx: self._on_lifecycle(ctx, "model_error" if ctx.entity_type.value == "model" else "tool_error")
    close = lambda self: _c(self._rust_otel("handle.close", {"handle": self._exporter_handle}))


class OTelGenAIInterceptor(OTelInterceptor):
    def __init__(
        self,
        endpoint: Optional[str] = None,
        service_name: str = "ish-agent",
        preset: Optional[Literal["langfuse", "langtrace", "phoenix"]] = None,
        api_key: Optional[str] = None,
        secret_key: Optional[str] = None,
        headers: Optional[dict[str, str]] = None,
        trace_export_data: str = "digest",
        export_to_memory: bool = False,
        disabled: bool = False,
        *,
        export_timeout: float = 5.0,
    ):
        super().__init__(
            endpoint=endpoint,
            service_name=service_name,
            headers=headers,
            trace_export_data=trace_export_data,
            export_to_memory=export_to_memory,
            disabled=disabled,
            preset=preset,
            api_key=api_key,
            secret_key=secret_key,
            export_timeout=export_timeout,
        )
        self.preset = preset

    pass


@dataclass(slots=True)
class PlanStep(_BaseTypeMixin):
    id: str
    title: str
    status: Literal["pending", "in_progress", "completed"] = "pending"
    notes: Optional[str] = None


class Plan(_BaseTypeMixin):
    __init__ = lambda self, steps=None: (
        setattr(self, "_native", _ish_core.NativePlan()),
        self.update_steps(steps or []),
        None,
    )[-1]
    steps = property(
        lambda self: [
            PlanStep(
                id=i["id"],
                title=i["description"],
                status=i["status"],
                notes=i.get("note"),
            )
            for i in json.loads(self._native.steps_json())
        ],
        lambda self, values: (self.update_steps(values), None)[-1],
    )
    update_steps = lambda self, values: (
        self._native.update_steps_json(
            json.dumps(
                [v.model_dump() if hasattr(v, "model_dump") else v for v in values],
                default=str,
            )
        ),
        None,
    )[-1]
    model_dump = lambda self, mode="python", exclude_none=False: {
        "steps": [s.model_dump(exclude_none=exclude_none) for s in self.steps]
    }
    to_markdown = lambda self: self._native.to_markdown()
    format_markdown = lambda self: self.to_markdown()


class PlanningInterceptor(BaseInterceptor):
    __init__ = lambda self, initial_steps=None: (
        setattr(self, "plan", Plan()),
        initial_steps and self.update_steps(initial_steps),
        None,
    )[-1]
    current_plan = property(lambda self: self.plan)
    update_steps = lambda self, steps: (self.plan.update_steps(steps), self.plan.steps)[
        -1
    ]

    def get_tool(self) -> Tool:
        @tool(
            name="update_plan",
            description="Create or update the structured execution plan to organize and track multi-step progress.",
        )
        async def update_plan(steps: list[dict[str, Any]]) -> str:
            self.update_steps(steps)
            return self.plan.to_markdown()

        update_plan.parameters_schema = json.loads(
            self.plan._native.update_tool_parameters_schema_json()
        )
        return update_plan
