"""The Python runner's glue over the generated `ish` SDK (the port of sdks/conformance/rust/src/host.rs): one shared client,
the typed call of an operation from a JSON payload (python_dispatch.py, generated), the coded error shape every probe reads and the
host handlers (tools, host model, lifecycle, policy decision) every agent probe builds from a plain function.

Everything here goes through the public SDK; the JSON <-> typed conversions use the SDK's own codec (`ish._kernel`).
"""

from __future__ import annotations

import asyncio
import threading
from typing import Any, Callable

from ish import (
    AgentHandlers,
    AgentRunRequest,
    IshClient,
    ClientOptions,
    HostSubagent,
    HostTool,
    HostWorkflow,
    IshError,
    LifecycleHandler,
    ModelHandler,
    ModelResponse,
    PolicyDecisionHandler,
    StorageHandler,
    ToolHandler,
)
from ish import (A2ARouter, A2aMessageSendRequest, ACPServer, AcpServeRpcRequest, HostSubagentDescriptor, McpServer, McpServerHandleRequest,
                 McpServerServeStdioRequest, ToolDescriptor, ToolHandler)
from ish._kernel import bind, decode, encode, parse

import python_dispatch

_CLIENT: IshClient | None = None
_LOCK = threading.Lock()


def client() -> IshClient:
    """The one client of the runner."""
    global _CLIENT
    with _LOCK:
        if _CLIENT is None:
            _CLIENT = IshClient.open(ClientOptions())
        return _CLIENT


class InvokeError(Exception):
    """An SDK error as the probes read it: Rust's message, code and details, and the message of the host error that caused it."""

    def __init__(self, message: str, code: str | None = None, details: Any = None, cause: str | None = None) -> None:
        super().__init__(message)
        self.message, self.code, self.details, self.cause = message, code, details, cause

    @classmethod
    def from_error(cls, error: BaseException) -> "InvokeError":
        if not isinstance(error, IshError):
            return cls(str(error))
        details = error.details if error.details else None
        cause = None if error.cause is None else str(error.cause)
        return cls(error.message, error.code, details, cause)


def wire(value: Any) -> Any:
    """The plain JSON value of a typed request or response."""
    return parse(encode(value))


def typed(cls: Any, value: Any) -> Any:
    """The SDK type `cls` of a JSON value (an IshError of code invalid_argument when it does not fit)."""
    return decode(cls, value)


def to_json(value: Any) -> Any:
    return wire(value)


# The entry-only operations: the typed entry method of the facade that wraps each one.
ENTRY_ONLY = {
    "a2a.message.send": (A2ARouter, "send", A2aMessageSendRequest),
    "acp.serve_rpc": (ACPServer, "serve_rpc", AcpServeRpcRequest),
    "mcp.server.handle": (McpServer, "handle", McpServerHandleRequest),
    "mcp.server.serve_stdio": (McpServer, "serve_stdio", McpServerServeStdioRequest),
}


def call_entry(operation: str, payload: dict) -> Any:
    """An entry-only operation through its facade's typed entry method: the payload's `handle` names the borrowed facade, and the
    typed request carries the rest of the payload (`registered_handlers` included) with no host handler given, as in every SDK."""
    cls, method, request_type = ENTRY_ONLY[operation]
    given = dict(payload)
    facade = bind(cls, client(), given.pop("handle"), False)
    return wire(getattr(facade, method)(typed(request_type, given), {}, None))


def call(operation: str, payload: Any) -> Any:
    """The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON."""
    row = python_dispatch.TABLE.get(operation)
    if row is None and operation == "agent.run":
        return run_agent(payload, AgentHandlers(), None)
    if operation in ENTRY_ONLY:
        return call_entry(operation, payload)
    if row is None:
        raise RuntimeError(f"the typed SDK has no method for operation {operation}: the case must exercise only the public SDK path")
    method, request_type = row
    request = typed(request_type, payload)
    return wire(getattr(client(), method)(request))


def invoke(operation: str, payload: Any) -> Any:
    """`call`, with an error as an InvokeError."""
    try:
        return call(operation, payload)
    except IshError as error:
        raise InvokeError.from_error(error) from error


def envelope(action: Callable[[], Any]) -> dict[str, Any]:
    """`{"ok": true, "data"}` or the error envelope of a call, for the probes that read a whole envelope."""
    try:
        return {"ok": True, "data": action()}
    except IshError as error:
        out = {"ok": False, "error": error.message, "code": error.code}
        if error.details:
            out["details"] = error.details
        return out


def call_envelope(operation: str, payload: Any) -> dict[str, Any]:
    return envelope(lambda: call(operation, payload))


def agent_request(request: Any) -> AgentRunRequest:
    """The typed agent request of a JSON payload."""
    return typed(AgentRunRequest, request)


def run_agent(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """One agent run with the handlers given; the typed response as JSON."""
    return wire(client().agent_run(agent_request(request), handlers, cancel))


def run_agent_async(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """`run_agent` through the async form: the only form whose handlers Rust lets run concurrently (a blocking call serves one at a time)."""
    return wire(asyncio.run(client().agent_run_async(agent_request(request), handlers, cancel)))


def stream_agent(request: Any, handlers: AgentHandlers, cancel: Any = None, on_event: Callable[[Any], None] = lambda event: None) -> Any:
    """One streamed agent run: `on_event` sees every event as it is pulled; the run's response (None after an early stop)."""
    stream = client().agent_stream(agent_request(request), handlers, cancel)
    failure = None
    try:
        for event in stream:
            on_event(wire(event))
    except IshError as error:
        failure = error
    result = None
    result_error = None
    try:
        result = stream.result()
    except IshError as error:
        result_error = error
    close_error = None
    try:
        stream.close()
    except IshError as error:
        close_error = error
    if failure is not None:
        raise failure
    if result_error is not None:
        raise result_error
    if close_error is not None:
        raise close_error
    return None if result is None else wire(result)


# ---- handlers from plain functions -----------------------------------------------------------------------------------


def tool_handler(handler: Callable[[str, Any], Any]) -> ToolHandler:
    """A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out."""
    return ToolHandler.blocking(lambda name, args, cancel: handler(name, args))


def model_handler(handler: Callable[[Any], Any]) -> ModelHandler:
    """A host model: the request as JSON in, the response as JSON out."""
    return ModelHandler.blocking(lambda request, chunks, cancel: typed(ModelResponse, handler(wire(request))))


def lifecycle_handler(handler: Callable[[Any], Any]) -> LifecycleHandler:
    """A host lifecycle hook: the request as JSON in, the replacement context (None: none) out."""
    return LifecycleHandler.blocking(lambda request, cancel: handler(wire(request)))


def policy_handler(handler: Callable[[Any], Any]) -> PolicyDecisionHandler:
    """A host policy decision: the request as JSON in, the decision out."""
    return PolicyDecisionHandler.blocking(lambda request, cancel: handler(request))


def host_primitives(request: dict, handlers: AgentHandlers, tool: ToolHandler, subagent: ToolHandler) -> None:
    """Moves the host tools and host workflows (descriptors without an `operation`) and the host subagents out of the request into the handlers;
    the SDK composes `registered_tools` and the callback order from them."""
    kept = []
    for descriptor in request.get("tools") or []:
        if descriptor.get("operation") is not None:
            kept.append(descriptor)
        else:
            handlers.tools = [*(handlers.tools or []), HostTool(descriptor=typed(ToolDescriptor, descriptor), handler=tool)]
    if isinstance(request.get("tools"), list):
        request["tools"] = kept
    workflows = []
    for descriptor in request.get("workflows") or []:
        if descriptor.get("operation") is not None:
            workflows.append(descriptor)
        else:
            handlers.workflows = [*(handlers.workflows or []), HostWorkflow(descriptor=typed(ToolDescriptor, descriptor), handler=tool)]
    if isinstance(request.get("workflows"), list):
        request["workflows"] = workflows
    for descriptor in request.pop("host_subagents", None) or []:
        handlers.host_subagents = [*(handlers.host_subagents or []), HostSubagent(descriptor=typed(HostSubagentDescriptor, descriptor), handler=subagent)]
    request.pop("registered_tools", None)


# ---- an in-memory host storage connector ------------------------------------------------------------------------------


def _compare(left: Any, right: Any) -> int:
    if left is None and right is None:
        return 0
    if left is None or right is None:
        return -1 if left is None else 1
    if isinstance(left, (int, float)) and isinstance(right, (int, float)):
        return (left > right) - (left < right)
    a, b = (left, right) if isinstance(left, str) and isinstance(right, str) else (str(left), str(right))
    return (a > b) - (a < b)


class MemoryConnector:
    """A host-owned record map served as a persistence storage connector (the connector bridge of every SDK)."""

    def __init__(self) -> None:
        self.rows: dict[tuple[str, str], Any] = {}
        self.lock = threading.Lock()

    def get(self, collection: str, key: str) -> Any:
        with self.lock:
            return self.rows.get((collection, key))

    def put(self, collection: str, key: str, record: Any) -> None:
        with self.lock:
            self.rows[(collection, key)] = record

    def all(self, collection: str) -> list[Any]:
        return [value for (name, _), value in self.rows.items() if name == collection]

    def handler(self) -> StorageHandler:
        """The storage handler of this connector."""
        return StorageHandler.blocking(lambda request, cancel: self.serve(wire(request)))

    def serve(self, request: dict) -> Any:
        collection, key = request.get("collection") or "", request.get("key") or ""
        operation = request.get("op") or ""
        with self.lock:
            return self.operations(operation, collection, key, request)

    def operations(self, operation: str, collection: str, key: str, request: dict) -> Any:
        if operation == "get":
            return self.rows.get((collection, key))
        if operation == "put":
            self.rows[(collection, key)] = request.get("record")
            return None
        if operation == "put_if":
            return self.put_if(collection, key, request)
        if operation in ("query", "scan"):
            return self.query(collection, request)
        if operation == "delete":
            return self.rows.pop((collection, key), None) is not None
        raise IshError(f"unsupported storage operation {operation}", "host_callback_failed")

    def put_if(self, collection: str, key: str, request: dict) -> bool:
        slot = (collection, key)
        expected = request.get("expected_revision")
        existing = self.rows.get(slot)
        if existing is None:
            allowed = expected is None
        else:
            allowed = expected is not None and existing.get("revision") == expected
        if allowed:
            self.rows[slot] = request.get("record")
        return allowed

    def query(self, collection: str, request: dict) -> list[Any]:
        import functools

        filters = request.get("filters")
        rows = [row for row in self.all(collection)
                if not isinstance(filters, dict) or all(row.get(k) == v for k, v in filters.items())]
        order_by = request.get("order_by")
        if isinstance(order_by, str):
            rows.sort(key=functools.cmp_to_key(lambda a, b: _compare(a.get(order_by), b.get(order_by)) or _compare(a.get("key"), b.get("key"))))
            if request.get("descending") is True:
                rows.reverse()
        limit = request.get("limit")
        return rows if limit is None else rows[:limit]
