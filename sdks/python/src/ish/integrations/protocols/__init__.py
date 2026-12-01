import asyncio, inspect, json
from dataclasses import dataclass, field
from typing import Any, AsyncIterator, Callable, ClassVar, Literal, Optional, Union
from ish import _ish_core
from ish.primitives.types import _BaseTypeMixin
from .mcp import (
    MCPClient,
    MCPPromptDefinition,
    MCPResourceDefinition,
    MCPResourceTemplateDefinition,
    MCPServer,
    MCPToolDefinition,
    MCPToolSet,
    RemoteMCPClient,
    load_mcp_tools,
)

_A2A_MESSAGE_FACTORY = _ish_core.NativeA2AMessageLog()


def _agui_operation(operation: str, **payload: Any) -> Any:
    try:
        request = json.dumps(
            payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(f"AG-UI event must contain finite JSON data: {exc}") from exc
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, request))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", "Rust AG-UI operation failed"))
    return envelope.get("data")


def _a2a_operation(operation: str, **payload: Any) -> Any:
    try:
        request = json.dumps(
            payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(f"A2A operation arguments must be finite JSON: {exc}") from exc
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, request))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", "Rust A2A operation failed"))
    return envelope.get("data")


def _serialize_a2a_json(value: Any) -> str:
    try:
        return json.dumps(
            value, ensure_ascii=False, separators=(",", ":"), allow_nan=False
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(
            f"A2A messages must contain finite JSON values: {exc}"
        ) from exc


@dataclass(slots=True)
class ACPMessage(_BaseTypeMixin):
    jsonrpc: str = "2.0"
    id: Optional[Union[int, str]] = None
    method: Optional[str] = None
    params: Optional[dict[str, Any]] = None
    result: Optional[Any] = None
    error: Optional[dict[str, Any]] = None


class ACPServer:
    __init__ = lambda self, agent_runner: (
        (
            setattr(self, "agent_runner", agent_runner),
            setattr(self, "_native", _ish_core.NativeAcpSessionManager()),
        ),
        None,
    )[-1]

    async def handle_message(self, line: str) -> Optional[dict[str, Any]]:
        needs_agent, resp_or_id, sid, prompt = self._native.handle_rpc(line)
        if not needs_agent:
            return json.loads(resp_or_id)
        res = await self.agent_runner.run(prompt)
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                "acp.complete_turn",
                json.dumps({"id_json": resp_or_id, "response": getattr(res, "content", str(res)), "session_id": sid}),
            )
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "Rust ACP completion failed"))
        return envelope["data"]

    def session_status(self, session_id: str) -> Optional[str]:
        return self._native.get_session_status(session_id)


@dataclass(slots=True)
class A2AMessage(_BaseTypeMixin):
    sender: str
    recipient: str
    payload: Any
    message_id: str = ""
    action: Literal["query", "delegate", "handoff", "response", "event"] = "query"
    correlation_id: Optional[str] = None
    timestamp: float = 0.0

    def __post_init__(self):
        payload_json = _serialize_a2a_json(self.payload)
        if self.message_id and self.timestamp:
            return
        generated = json.loads(
            _A2A_MESSAGE_FACTORY.create_message_json(
                self.sender,
                self.recipient,
                self.action,
                payload_json,
                self.correlation_id,
            )
        )
        not self.message_id and setattr(self, "message_id", generated["message_id"])
        not self.timestamp and setattr(self, "timestamp", generated["timestamp"])
        self.correlation_id == "" and setattr(
            self, "correlation_id", generated.get("correlation_id")
        )


class A2ARouter:
    def __init__(
        self, max_messages: Optional[int] = None, max_bytes: Optional[int] = None
    ):
        options = {}
        if max_messages is not None:
            options["max_messages"] = max_messages
        if max_bytes is not None:
            options["max_bytes"] = max_bytes
        self._endpoints = {}
        self._handle = _a2a_operation("a2a.create", **options)["handle"]
        self._closed = False

    _message_log = property(lambda self: self.get_history())
    def register_endpoint(self, agent_name, handler):
        self._ensure_open()
        _a2a_operation("a2a.endpoint.register", handle=self._handle, name=agent_name)
        self._endpoints[agent_name] = handler

    async def send(self, message: A2AMessage) -> Any:
        self._ensure_open()
        handler = self._endpoints.get(message.recipient)
        route = _a2a_operation(
            "a2a.message.route", handle=self._handle, message=message.model_dump()
        )
        if route["status"] == "unknown_recipient":
            raise KeyError(route["error"])
        if route["status"] == "history_full":
            raise BufferError(route["error"])
        if handler is None:
            raise RuntimeError("Rust A2A routing accepted an endpoint without a callback")
        return (
            await handler(message)
            if inspect.iscoroutinefunction(handler)
            else handler(message)
        )

    async def request(
        self, sender: str, recipient: str, action: str, payload: Any
    ) -> Any:
        return await self.send(
            A2AMessage(
                sender=sender,
                recipient=recipient,
                action=action,
                payload=payload,
                correlation_id="",
            )
        )

    def get_history(self, correlation_id=None, limit=None):
        self._ensure_open()
        return [
            A2AMessage(**message)
            for message in _a2a_operation(
                "a2a.history",
                handle=self._handle,
                correlation_id=correlation_id,
                limit=limit,
            )["messages"]
        ]

    def clear(self):
        self._ensure_open()
        return _a2a_operation("a2a.clear", handle=self._handle)

    def close(self):
        if self._closed:
            return
        _a2a_operation("handle.close", handle=self._handle)
        self._endpoints.clear()
        self._closed = True

    def _ensure_open(self):
        if self._closed:
            raise RuntimeError("A2ARouter is closed")


@dataclass(slots=True)
class AGUIEvent(_BaseTypeMixin):
    event_type: Literal[
        "thought",
        "token",
        "tool_call",
        "tool_result",
        "todos_updated",
        "subagent_event",
        "approval_required",
        "widget",
        "status",
        "done",
    ]
    data: Any
    timestamp: Optional[float] = None
    _EVENT_TYPES: ClassVar[frozenset[str]] = frozenset(
        {
            "thought",
            "token",
            "tool_call",
            "tool_result",
            "todos_updated",
            "subagent_event",
            "approval_required",
            "widget",
            "status",
            "done",
        }
    )

    def __post_init__(self) -> None:
        normalized = _agui_operation(
            "agui.event.validate",
            event_type=self.event_type,
            data=self.data,
            **({} if self.timestamp is None else {"timestamp": self.timestamp}),
        )
        self.timestamp = float(normalized["timestamp"])

    to_sse = lambda self: _agui_operation(
        "agui.event.sse",
        event_type=self.event_type,
        data=self.data,
        timestamp=self.timestamp,
    )["sse"]


class AGUIStream:
    def __init__(self):
        self._queue: asyncio.Queue[Optional[AGUIEvent]] = asyncio.Queue()
        self._closed = False

    async def emit(self, event_type: str, data: Any) -> None:
        self._closed and (_ for _ in ()).throw(RuntimeError("AG-UI stream is closed"))
        await self._queue.put(AGUIEvent(event_type=event_type, data=data))

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        await self._queue.put(None)

    async def events(self) -> AsyncIterator[AGUIEvent]:
        while True:
            ev = await self._queue.get()
            if ev is None:
                self._queue.put_nowait(None)
                return
            yield ev

    async def sse_stream(self) -> AsyncIterator[str]:
        async for event in self.events():
            yield event.to_sse()


__all__ = [
    "MCPClient",
    "MCPToolDefinition",
    "MCPResourceDefinition",
    "MCPResourceTemplateDefinition",
    "MCPPromptDefinition",
    "MCPServer",
    "MCPToolSet",
    "RemoteMCPClient",
    "load_mcp_tools",
    "ACPServer",
    "ACPMessage",
    "A2AMessage",
    "A2ARouter",
    "AGUIEvent",
    "AGUIStream",
]
