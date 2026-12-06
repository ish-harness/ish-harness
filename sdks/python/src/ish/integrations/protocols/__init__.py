import inspect, json
from dataclasses import dataclass, field
from typing import Any, Callable, ClassVar, Literal, Optional, Union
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
    request = json.dumps(
        payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
    )
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, request))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", "Rust AG-UI operation failed"))
    return envelope.get("data")


def _a2a_operation(operation: str, **payload: Any) -> Any:
    request = json.dumps(
        payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
    )
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, request))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", "Rust A2A operation failed"))
    return envelope.get("data")


def _serialize_a2a_json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


@dataclass(slots=True)
class ACPMessage(_BaseTypeMixin):
    jsonrpc: str = "2.0"
    id: Optional[Union[int, str]] = None
    method: Optional[str] = None
    params: Optional[dict[str, Any]] = None
    result: Optional[Any] = None
    error: Optional[dict[str, Any]] = None


class ACPServer:
    def __init__(self, agent_runner):
        self.agent_runner = agent_runner
        self._handle = _a2a_operation("acp.create")["handle"]
        self._closed = False

    async def handle_message(self, line: str) -> Optional[dict[str, Any]]:
        planned = _a2a_operation(
            "acp.handle_rpc", handle=self._handle, request=line
        )
        if not planned["needs_agent_prompt"]:
            return planned["response"]
        result = await self.agent_runner.run(planned["prompt"])
        response = getattr(result, "content", str(result))
        return _a2a_operation(
            "acp.complete_turn",
            id_json=json.dumps(planned["id"], separators=(",", ":")),
            response=response,
            session_id=planned.get("session_id"),
        )

    def session_status(self, session_id: str) -> Optional[str]:
        return _a2a_operation(
            "acp.session_status", handle=self._handle, session_id=session_id
        )["status"]

    def close(self):
        if self._closed:
            return
        _a2a_operation("handle.close", handle=self._handle)
        self._closed = True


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
        if not self.message_id:
            self.message_id = generated["message_id"]
        if not self.timestamp:
            self.timestamp = generated["timestamp"]
        if self.correlation_id == "":
            self.correlation_id = generated.get("correlation_id")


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

    @property
    def _message_log(self):
        return self.get_history()

    def create_message(self, sender, recipient, action, payload, correlation_id=None):
        message = _a2a_operation(
            "a2a.message.create",
            handle=self._handle,
            sender=sender,
            recipient=recipient,
            action=action,
            payload=payload,
            correlation_id=correlation_id,
        )["message"]
        return A2AMessage(**message)

    def register_endpoint(self, agent_name, handler):
        _a2a_operation("a2a.endpoint.register", handle=self._handle, name=agent_name)
        self._endpoints[agent_name] = handler

    def unregister_endpoint(self, agent_name):
        removed = _a2a_operation(
            "a2a.endpoint.unregister", handle=self._handle, name=agent_name
        )["removed"]
        self._endpoints.pop(agent_name, None)
        return removed

    def append_message(self, message: A2AMessage):
        return _a2a_operation(
            "a2a.message.append",
            handle=self._handle,
            message=message.model_dump(),
        )["appended"]

    async def send(self, message: A2AMessage) -> Any:
        handler = self._endpoints.get(message.recipient)
        route = _a2a_operation(
            "a2a.message.route", handle=self._handle, message=message.model_dump()
        )
        if route["status"] != "dispatched":
            return route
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
        return _a2a_operation("a2a.clear", handle=self._handle)

    def close(self):
        if self._closed:
            return
        _a2a_operation("handle.close", handle=self._handle)
        self._endpoints.clear()
        self._closed = True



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

    def to_sse(self):
        return _agui_operation('agui.event.sse', event_type=self.event_type, data=self.data, timestamp=self.timestamp)['sse']


class AGUIStream:
    """Shared Rust AG-UI stream with FIFO delivery."""

    def __init__(self) -> None:
        self._handle = _agui_operation("agui.stream.create")["handle"]

    def emit(
        self, event_type: str, data: Any, timestamp: float | None = None
    ) -> float:
        return _agui_operation(
            "agui.stream.emit",
            handle=self._handle,
            event_type=event_type,
            data=data,
            timestamp=timestamp,
        )["timestamp"]

    def receive(self) -> dict[str, Any]:
        """Read the next queued event, or return its empty or closed status."""
        return _agui_operation("agui.stream.receive", handle=self._handle)

    def close(self) -> None:
        """Finish the stream. Queued events remain available to receive."""
        _agui_operation("agui.stream.close", handle=self._handle)

    def dispose(self) -> None:
        """Release the stream handle and discard any unread events."""
        _agui_operation("handle.close", handle=self._handle)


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
