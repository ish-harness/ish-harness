import copy, dataclasses, json, time


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from contextvars import ContextVar
from dataclasses import asdict, dataclass, field
from enum import Enum
from typing import Any, Dict, Optional
from ish import _ish_core

current_trace_id: ContextVar[Optional[str]] = ContextVar(
    "current_trace_id", default=None
)
current_span_id: ContextVar[Optional[str]] = ContextVar("current_span_id", default=None)
current_agent_depth: ContextVar[int] = ContextVar("current_agent_depth", default=0)
current_agent_chain: ContextVar[tuple[str, ...]] = ContextVar(
    "current_agent_chain", default=()
)
parse_traceparent = lambda value: _ish_core.parse_traceparent_py(value)
format_traceparent = lambda trace_id, parent_id, trace_flags="01": (
    _ish_core.format_traceparent_py(trace_id, parent_id, trace_flags)
)
parse_trace_context = lambda traceparent, tracestate=None: (
    _ish_core.parse_trace_context_py(traceparent, tracestate)
)
derive_child_trace_context = lambda traceparent, child_span_id, tracestate=None: (
    _ish_core.derive_child_trace_context_py(traceparent, child_span_id, tracestate)
)


class EntityType(str, Enum):
    AGENT, MODEL, TOOL, SUBAGENT, WORKFLOW = (
        "agent",
        "model",
        "tool",
        "subagent",
        "workflow",
    )


class _BaseTypeMixin:
    model_dump = lambda self, mode="python", exclude_none=False: (
        (d := asdict(self)),
        {k: v for k, v in d.items() if v is not None} if exclude_none else d,
    )[-1]
    model_dump_json = lambda self, *args, **kwargs: json.dumps(
        self.model_dump(), default=str
    )
    model_copy = lambda self, update=None: (
        (c := copy.copy(self)),
        [setattr(c, k, v) for k, v in (update or {}).items()],
        c,
    )[-1]
    dict = lambda self, *args, **kwargs: self.model_dump(*args, **kwargs)
    get = lambda self, key, default=None: getattr(self, key, default)


@dataclass(slots=True)
class ToolCall(_BaseTypeMixin):
    name: str = ""
    arguments: dict[str, Any] = field(default_factory=dict)
    id: str = field(default_factory=lambda: _ish_core.generate_id_py("call_", 8))


@dataclass(slots=True)
class ChatMessage(_BaseTypeMixin):
    role: str
    content: Optional[str] = None
    tool_calls: Optional[list[ToolCall]] = None
    tool_call_id: Optional[str] = None
    name: Optional[str] = None

    def __post_init__(self):
        self.tool_calls is not None and setattr(
            self,
            "tool_calls",
            [ToolCall(**tc) if isinstance(tc, dict) else tc for tc in self.tool_calls],
        )


@dataclass(slots=True)
class ModelResponse(_BaseTypeMixin):
    content: Optional[str] = None
    tool_calls: list[ToolCall] = field(default_factory=list)
    usage: Optional[dict[str, Any]] = None
    prompt_tokens: int = 0
    completion_tokens: int = 0
    model: str = ""
    provider: str = ""
    estimated_cost_usd: Optional[float] = None
    cost_rate_provenance: Optional[dict[str, Any]] = None
    cached_prompt_tokens: int = 0
    cache_write_tokens: int = 0
    reasoning_tokens: int = 0

    def __post_init__(self):
        self.tool_calls and setattr(
            self,
            "tool_calls",
            [ToolCall(**tc) if isinstance(tc, dict) else tc for tc in self.tool_calls],
        )
        if self.usage:
            self.prompt_tokens, self.cached_prompt_tokens = (
                self.prompt_tokens or self.usage.get("prompt_tokens", 0),
                self.cached_prompt_tokens or self.usage.get("cached_prompt_tokens", 0),
            )
            self.cache_write_tokens, self.completion_tokens = (
                self.cache_write_tokens or self.usage.get("cache_write_tokens", 0),
                self.completion_tokens or self.usage.get("completion_tokens", 0),
            )
            self.reasoning_tokens = self.reasoning_tokens or self.usage.get(
                "reasoning_tokens", 0
            )
        else:
            self.usage = {
                "prompt_tokens": self.prompt_tokens,
                "cached_prompt_tokens": self.cached_prompt_tokens,
                "cache_write_tokens": self.cache_write_tokens,
                "completion_tokens": self.completion_tokens,
                "reasoning_tokens": self.reasoning_tokens,
                "total_tokens": self.prompt_tokens + self.completion_tokens,
            }


@dataclass(slots=True)
class LifecycleContext(_BaseTypeMixin):
    trace_id: str
    entity_type: EntityType
    entity_name: str
    span_id: str = field(default_factory=lambda: _ish_core.generate_id_py("span_", 12))
    parent_span_id: Optional[str] = None
    input_payload: Any = None
    output_payload: Any = None
    error: Optional[str] = None
    start_time: float = field(default_factory=time.perf_counter)
    end_time: Optional[float] = None
    duration_ms: Optional[float] = None
    metadata: dict[str, Any] = field(default_factory=dict)

    def __post_init__(self):
        _tc(
            lambda: setattr(self, "entity_type", EntityType(self.entity_type)),
            lambda _e: None,
            ValueError,
        ) if isinstance(self.entity_type, str) else None

    complete = lambda self, output=None, error=None: (
        setattr(self, "end_time", time.perf_counter()),
        setattr(self, "duration_ms", (self.end_time - self.start_time) * 1000.0),
        setattr(self, "error", str(error))
        if error is not None
        else setattr(self, "output_payload", output),
        None,
    )[-1]
    output = property(
        lambda self: self.output_payload,
        lambda self, val: (setattr(self, "output_payload", val), None)[-1],
    )


@dataclass(slots=True)
class AgentResult(_BaseTypeMixin):
    trace_id: str
    content: str
    history: list[ChatMessage]
    tool_calls_count: int = 0
    duration_ms: float = 0.0
    total_tokens: int = 0
    prompt_tokens: int = 0
    completion_tokens: int = 0
    total_cost_usd: float = 0.0
    cost_is_estimate: bool = True
    data: Optional[Any] = None
    model_usages: list[dict[str, Any]] = field(default_factory=list)
    verification: dict[str, Any] = field(default_factory=dict)
    cost_estimate_complete: bool = True
    reasoning_tokens: int = 0


class ApprovalRequired(Exception):
    def __init__(self, reason: str, snapshot_id: str, action: ToolCall):
        self.reason, self.snapshot_id, self.action = (reason, snapshot_id, action)
        super().__init__(f"Approval Required: {reason} (Snapshot {snapshot_id})")


class BudgetExceededError(Exception):
    def __init__(self, reason: str, total_tokens: int = 0, total_cost_usd: float = 0.0):
        self.reason, self.total_tokens, self.total_cost_usd = (
            reason,
            total_tokens,
            total_cost_usd,
        )
        super().__init__(
            f"Budget Exceeded: {reason} (tokens: {total_tokens}, cost: ${total_cost_usd:.4f})"
        )


class GuardrailViolationError(PermissionError):
    def __init__(self, stage: str, violation_type: str, message: str):
        self.stage, self.violation_type, self.message = (stage, violation_type, message)
        super().__init__(f"{stage} guardrail failed ({violation_type}): {message}")


class RecursionDepthExceededError(RuntimeError):
    def __init__(self, depth: int, max_depth: int, chain: tuple[str, ...]):
        self.depth, self.max_depth, self.chain = (depth, max_depth, chain)
        super().__init__(
            f"Subagent recursion depth {depth} exceeded max_depth={max_depth}. Delegation chain: {' -> '.join(chain)}"
        )


class CircularDelegationError(RuntimeError):
    def __init__(self, target_agent: str, chain: tuple[str, ...]):
        self.target_agent, self.chain = (target_agent, chain)
        super().__init__(
            f"Circular subagent delegation detected: agent '{target_agent}' is already active in delegation chain: {' -> '.join(chain + (target_agent,))}"
        )


@dataclass(slots=True)
class StreamEvent(_BaseTypeMixin):
    event_type: str
    data: Any
    timestamp: float = field(default_factory=time.time)
    event_id: Optional[str] = None
    trace_id: Optional[str] = None
    session_id: Optional[str] = None
    sequence: Optional[int] = None
    tool_call_id: Optional[str] = None
    def to_sse(self) -> str:
        payload = {
            "event": self.event_type,
            "data": self.data,
            "timestamp": self.timestamp,
            **{
                key: value
                for key, value in {
                    "event_id": self.event_id,
                    "trace_id": self.trace_id,
                    "session_id": self.session_id,
                    "sequence": self.sequence,
                    "tool_call_id": self.tool_call_id,
                }.items()
                if value is not None
            },
        }
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "server.stream_record",
                json.dumps(
                    {
                        "format": "sse",
                        "event_type": self.event_type,
                        "data": payload,
                    },
                    separators=(",", ":"),
                    allow_nan=False,
                ),
            )
        )
        if not response.get("ok"):
            raise ValueError(response.get("error", "Rust SSE encoding failed"))
        return response["data"]["record"]


extract_schema_for_type = lambda target_type: (
    (s := target_type.model_json_schema())
    if hasattr(target_type, "model_json_schema")
    and callable(target_type.model_json_schema)
    else (
        (
            tm := {
                int: "integer",
                float: "number",
                str: "string",
                bool: "boolean",
                list: "array",
                dict: "object",
            }
        ),
        (
            props := (
                {
                    f.name: {"type": tm.get(f.type, "string")}
                    for f in dataclasses.fields(target_type)
                }
                if dataclasses.is_dataclass(target_type)
                else {
                    k: {"type": tm.get(v, "string")}
                    for k, v in target_type.__annotations__.items()
                }
            )
        ),
        (
            req := (
                [
                    f.name
                    for f in dataclasses.fields(target_type)
                    if f.default is dataclasses.MISSING
                    and f.default_factory is dataclasses.MISSING
                ]
                if dataclasses.is_dataclass(target_type)
                else list(target_type.__annotations__.keys())
            )
        ),
        (
            s := {
                "type": "object",
                "properties": props,
                "required": req,
                "title": getattr(target_type, "__name__", "StructuredOutput"),
            }
        ),
    )
    if dataclasses.is_dataclass(target_type) or hasattr(target_type, "__annotations__")
    else (
        s := {
            "type": "object",
            "title": getattr(target_type, "__name__", str(target_type)),
        }
    ),
    (s, json.dumps(s, indent=2)),
)[-1]


def parse_structured_output(target_type: type, content: str) -> Any:
    data = json.loads(_ish_core.extract_structured_json_py(content))
    if hasattr(target_type, "model_validate") and callable(target_type.model_validate):
        return target_type.model_validate(data)
    if dataclasses.is_dataclass(target_type):
        return (
            target_type(
                **{
                    k: v
                    for k, v in data.items()
                    if k in {f.name for f in dataclasses.fields(target_type)}
                }
            )
            if isinstance(data, dict)
            else target_type(data)
        )
    if isinstance(target_type, type) and issubclass(target_type, dict):
        return data
    if callable(target_type):
        try:
            return target_type(**data) if isinstance(data, dict) else target_type(data)
        except Exception:
            return data
    return data
