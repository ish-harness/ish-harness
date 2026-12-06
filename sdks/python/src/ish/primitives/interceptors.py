import json


from dataclasses import dataclass
from typing import Any, Literal, NotRequired, Optional, TypedDict
from ish import _ish_core
from .types import _BaseTypeMixin

class LifecycleObserver(TypedDict):
    kind: Literal["metrics", "otel_exporter"]
    handle: str
    events: NotRequired[list[Literal[
        "before_model", "after_model", "model_error", "model_chunk",
        "before_tool", "after_tool", "tool_error",
    ]]]
    entity_types: NotRequired[list[Literal["agent", "model", "tool", "subagent", "workflow"]]]


class MetricsInterceptor:
    __init__ = lambda self: (setattr(self, "_native", _ish_core.NativeMetrics()), None)[
        -1
    ]
    @property
    def handle(self) -> str:
        return self._native.handle

    def on_lifecycle(self, request: dict[str, Any]) -> None:
        self._native.on_lifecycle_json(
            json.dumps(request, separators=(",", ":"), allow_nan=False)
        )
    call_counts = property(lambda self: self.metrics["calls"])
    errors_count = property(lambda self: self.metrics["errors"])
    total_duration_ms = property(lambda self: self.metrics["total_duration_ms"])
    metrics = property(lambda self: json.loads(self._native.snapshot_json()))


class Metrics:
    """Direct access to the Rust-owned metrics accumulator."""

    def __init__(self):
        self._native = _ish_core.NativeMetrics()
        self._closed = False

    @property
    def handle(self) -> str:
        self._ensure_open()
        return self._native.handle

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
        self._native.release_handle()
        self._closed = True

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("Metrics is closed")


class OTelInterceptor:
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
    @property
    def handle(self) -> str:
        return self._exporter_handle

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

    def on_lifecycle(self, request: dict[str, Any]) -> None:
        self._rust_otel(
            "otel.exporter.on_lifecycle",
            {
            "handle": self._exporter_handle,
            "request": request,
            },
        )
    close = lambda self: self._rust_otel("handle.close", {"handle": self._exporter_handle})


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
