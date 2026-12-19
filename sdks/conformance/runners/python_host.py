"""The Python runner's glue over the generated `ish` SDK (the port of sdks/conformance/rust/src/host.rs): the operation layer,
the typed call of an operation from a JSON payload (python_dispatch.py, generated), the coded error shape every probe reads and the
host handlers (tools, host model, lifecycle, policy decision) every agent probe builds from a plain function.

The public SDK has no client and no handler wrappers: an Agent, a Tool and every class are values built from members. The runner
drives raw operations and raw host callbacks by name, which the public classes cannot express, so it uses the SDK's internal layer
(`ish._operations.Operations`, the typed op layer, and `ish._kernel`, the completion entry points and the codec). The handler
classes below are the runner's own: each is a route `(callback_name, args, cancel, rid)` over a plain function, as the kernel serves.
"""

from __future__ import annotations

import asyncio
import threading
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable

from ish import _kernel, _ops
from ish import types as T
from ish._kernel import Cancellation, decode, encode, parse
from ish._operations import Operations
from ish.errors import IshError
from ish.streams import AgentStream

import python_dispatch

_OPERATIONS: Operations | None = None
_LOCK = threading.Lock()


def client() -> Operations:
    """The one operation layer of the runner (one typed method per operation, the request a JSON object)."""
    global _OPERATIONS
    with _LOCK:
        if _OPERATIONS is None:
            _OPERATIONS = Operations()
        return _OPERATIONS


class InvokeError(Exception):
    """An SDK error as the probes read it: Rust's message, code and details, and the message of the host error that caused it."""

    def __init__(self, message: str, code: str | None = None, details: Any = None, cause: str | None = None) -> None:
        super().__init__(message)
        self.message, self.code, self.details, self.cause = message, code, details, cause

    @classmethod
    def from_error(cls, error: BaseException) -> "InvokeError":
        if not isinstance(error, IshError):
            return cls(str(error))
        details = raw_details(error) or None
        cause = None if error.cause is None else str(error.cause)
        return cls(error.message, error.code, details, cause)


def raw_details(error: IshError) -> dict:
    """The JSON details Rust sent with an error (`details` answers a typed record for the classes that document members)."""
    return error._raw_details


def wire(value: Any) -> Any:
    """The plain JSON value of a typed request or response."""
    return parse(encode(value))


def typed(cls: Any, value: Any) -> Any:
    """The SDK type `cls` of a JSON value (an IshError of code invalid_argument when it does not fit)."""
    return decode(cls, value)


def to_json(value: Any) -> Any:
    return wire(value)


# ---- the runner's host handlers (the routes the kernel serves) -------------------------------------------------------


class _Handler:
    """A host handler over a plain function: blocking, or asynchronous (an async handler in a blocking call is refused by Rust
    before it runs, `async_handler_in_sync_call`)."""

    def __init__(self, function: Callable[..., Any], asynchronous: bool = False) -> None:
        self._function, self._asynchronous = function, asynchronous

    @classmethod
    def blocking(cls, run: Callable[..., Any]) -> Any:
        """A handler that runs to completion on the calling worker."""
        return cls(run)

    @classmethod
    def asynchronous(cls, run: Callable[..., Awaitable[Any]]) -> Any:
        """An asynchronous handler (usable with the async forms of the calls)."""
        return cls(run, True)

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        raise NotImplementedError

    def _route(self) -> Callable[[str, Any, Cancellation, int], Any]:
        def route(name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
            _kernel.refuse_async(self._asynchronous, rid, cancel)
            return self._invoke(name, args, cancel, rid)

        return route


class ToolHandler(_Handler):
    """Tool, workflow step, subagent, MCP handler, ...: `(name, arguments, cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(name, args, cancel)


class StreamHandler(_Handler):
    """Stream events: `(event, cancel)`, the event as JSON."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(decode(dict[str, Any], args), cancel)


class LifecycleHandler(_Handler):
    """Lifecycle hook: `(LifecycleRequest, cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(decode(T.LifecycleRequest, args), cancel)


class ModelHandler(_Handler):
    """Host model: `(HostModelRequest, chunks, cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(decode(T.HostModelRequest, args), _kernel._model_chunks(rid), cancel)


class PolicyDecisionHandler(_Handler):
    """Host policy decision: `(request JSON, cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(args, cancel)


class StorageHandler(_Handler):
    """Host storage connector: `(StorageRequest, cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(decode(T.StorageRequest, args), cancel)


class StorageCloseHandler(_Handler):
    """The close of a host storage connector: `(cancel)`."""

    def _invoke(self, name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return self._function(cancel)


@dataclass
class HostTool:
    """A host tool: its descriptor and the handler that runs it."""

    descriptor: Any = None
    handler: ToolHandler | None = None


@dataclass
class HostWorkflow:
    """A host workflow: its descriptor and the handler that runs it."""

    descriptor: Any = None
    handler: ToolHandler | None = None


@dataclass
class HostSubagent:
    """A host subagent: its descriptor and the handler that runs it."""

    descriptor: Any = None
    handler: ToolHandler | None = None


@dataclass
class AgentHandlers:
    """The host handlers of one raw agent run, by role; the runner reports their facts to `agent.request.compose`."""

    tools: list[HostTool] = field(default_factory=list)
    workflows: list[HostWorkflow] = field(default_factory=list)
    host_subagents: list[HostSubagent] = field(default_factory=list)
    host_persistence: dict[str, ToolHandler] = field(default_factory=dict)
    stream: StreamHandler | None = None
    lifecycle: LifecycleHandler | None = None
    model: ModelHandler | None = None
    draft_model: ModelHandler | None = None
    policy_decision: PolicyDecisionHandler | None = None
    tool_stages: ToolHandler | None = None


# ---- the raw agent run: Rust composes the wire request from the handlers' facts ------------------------------------------

_RUN_ENTRY = "ish_ffi_agent_run_completion_v2"
_MASKED = (("stream", 32, "__ish_event"), ("lifecycle", 2, "__ish_lifecycle"), ("model", 4, "__ish_model"),
           ("draft_model", 16, "__ish_draft_model"), ("policy_decision", 1, "__ish_policy_decision"), ("tool_stages", 8, "__ish_tool_stage"))


def _present(members: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in members.items() if value is not None}


def _descriptor_name(descriptor: Any) -> Any:
    return descriptor.get("name") if isinstance(descriptor, dict) else getattr(descriptor, "name", None)


def _primitive(kind: str, item: Any) -> dict[str, Any]:
    """The facts of one host primitive, as given: an absent descriptor or handler is sent absent and Rust decides."""
    return _present({"kind": kind, "name": _descriptor_name(item.descriptor), "has_executor": item.handler is not None, "descriptor": item.descriptor})


def _compose(request: dict, handlers: AgentHandlers) -> tuple[Any, dict[str, Any], int]:
    """Reports the handlers' facts to Rust's request composition and builds the table of handlers Rust's answer names."""
    primitives = ([(_primitive("tool", item), item.handler) for item in handlers.tools]
                  + [(_primitive("workflow", item), item.handler) for item in handlers.workflows]
                  + [(_primitive("host_subagent", item), item.handler) for item in handlers.host_subagents])
    models = [{"field": name, "host_provider": True} for name, handler in (("model_provider", handlers.model), ("draft_model_provider", handlers.draft_model))
              if handler is not None]
    host = _present({"primitives": [primitive for primitive, _ in primitives], "persistence_hooks": list(handlers.host_persistence),
                     "model_arguments": models, "model_provider_options": request.get("model_config")})
    composed = _kernel.native_call(_ops.AGENT_REQUEST_COMPOSE, encode({"request": request, "host": host}))
    order = composed.get("primitive_order")
    count = len(handlers.tools) + len(handlers.workflows)
    routes: dict[str, Any] = {order[i]: primitives[i][1]._route() for i in range(count) if primitives[i][1] is not None}
    subagents = {order[i]: primitives[i][1] for i in range(count, len(primitives))}
    routes["__ish_host_subagent"] = _kernel.selected_route(subagents, "subagent_name", "subagent")
    routes["__ish_host_persistence"] = _kernel.selected_route(handlers.host_persistence, "hook", "host_persistence")
    mask = 0
    for attr, bit, callback in _MASKED:
        handler = getattr(handlers, attr)
        if handler is not None:
            routes[callback] = handler._route()
            mask += bit
    return composed["request"], routes, mask


def agent_request(request: Any) -> dict:
    """The agent request of a JSON payload: a JSON object (an IshError when it is not one). The request is not decoded as
    `types.AgentRunRequest` here: that type names the public `Tool` values (its `tools` member), not the wire descriptors the
    cases send, so Rust alone checks the members."""
    return decode(dict[str, Any], request)


def _run(request: dict, handlers: AgentHandlers, cancellation: Cancellation | None, loop: Any) -> Any:
    composed, routes, mask = _compose(request, handlers)
    return decode(T.AgentRunResponse, _kernel.run_call(_RUN_ENTRY, composed, None, routes, cancellation, loop, mask))


class RunnerStream(AgentStream):
    """The SDK's agent stream; `result()` answers None after an early stop."""

    def result(self) -> Any:
        answer = _kernel.native_call(_ops.AGENT_STREAM_RESULT, encode({"stream": self._stream.id()}), self._session)
        return None if not answer else decode(T.AgentRunResponse, answer)


def open_stream(request: Any, handlers: AgentHandlers, cancel: Any = None, loop: Any = None) -> RunnerStream:
    """Opens one streamed raw agent run (the first pull starts it)."""
    request = agent_request(request)
    opened = decode(T.AgentStreamOpenResponse, _kernel.native_call(_ops.AGENT_STREAM_OPEN, encode({})))
    composed, routes, mask = _compose(request, handlers)
    session = _kernel.Session(routes, None, loop)
    composed["stream_handle"] = opened.stream
    session.spawn(_RUN_ENTRY, encode(composed), cancel, 0, mask)
    return RunnerStream._start(opened.stream, session)


def run_agent_typed(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """One agent run with the handlers given; the typed response."""
    return _run(agent_request(request), handlers, cancel, None)


def run_agent(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """One agent run with the handlers given; the typed response as JSON."""
    return wire(run_agent_typed(request, handlers, cancel))


async def run_agent_coroutine(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """The async form of the raw run (on a worker thread, its handlers served on the running loop); the typed response."""
    return await _kernel.offload(cancel, _run, agent_request(request), handlers)


def run_agent_async(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """`run_agent` through the async form: the only form whose handlers Rust lets run concurrently (a blocking call serves one at a time)."""
    return wire(asyncio.run(run_agent_coroutine(request, handlers, cancel)))


def stream_agent(request: Any, handlers: AgentHandlers, cancel: Any = None, on_event: Callable[[Any], None] = lambda event: None) -> Any:
    """One streamed agent run: `on_event` sees every event as it is pulled; the run's response (None after an early stop)."""
    stream = open_stream(request, handlers, cancel)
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


# ---- operations ------------------------------------------------------------------------------------------------------


# The entry-only operations (served through the handler-taking entry point) and their response types.
ENTRY_ONLY = {
    "a2a.message.send": T.A2aMessageSendResponse,
    "acp.serve_rpc": T.AcpServeRpcResponse,
    "mcp.server.handle": T.McpServerHandleResponse,
    "mcp.server.serve_stdio": T.McpServerServeStdioResponse,
}


def call_entry(operation: str, payload: dict) -> Any:
    """An entry-only operation through the handler-taking entry point with no host handler given: the payload (its `handle` and
    `registered_handlers` included) goes to Rust unchanged."""
    data = _kernel.run_call(_ops.CALL_WITH_HANDLERS, {"operation": operation, "payload": payload}, None, {}, None, None)
    return wire(decode(ENTRY_ONLY[operation], data))


def entry_call(operation: str, payload: dict, handlers: dict[str, Any], cancel: Any = None) -> Any:
    """An entry-only operation with host handlers: `registered_handlers` names them; the typed response as JSON."""
    return wire(decode(ENTRY_ONLY[operation], call_with_handlers(operation, payload, handlers, cancel)))


def call(operation: str, payload: Any) -> Any:
    """The typed call of one operation: the payload is the request JSON, the typed response comes back as JSON."""
    row = python_dispatch.TABLE.get(operation)
    if row is None and operation == "agent.run":
        return run_agent(payload, AgentHandlers(), None)
    if operation in ENTRY_ONLY:
        return call_entry(operation, payload)
    if row is None:
        raise RuntimeError(f"the typed SDK has no method for operation {operation}: the case must exercise only the public SDK path")
    method, _request_type = row
    return wire(getattr(client(), method)(payload))


def call_typed(operation: str, payload: Any) -> Any:
    """The typed response of one operation (not converted to JSON)."""
    method, _request_type = python_dispatch.TABLE[operation]
    return getattr(client(), method)(payload)


def invoke_raw(operation: str, payload: Any) -> Any:
    """One operation as the wire has it: the payload goes to Rust as written, below the typed request (a step with `raw: true`)."""
    try:
        return _kernel.native_call(operation, encode(payload))
    except IshError as error:
        raise InvokeError.from_error(error) from error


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
        if raw_details(error):
            out["details"] = raw_details(error)
        return out


def call_envelope(operation: str, payload: Any) -> dict[str, Any]:
    return envelope(lambda: call(operation, payload))


def call_with_handlers(operation: str, payload: dict, handlers: dict[str, Any], cancel: Any = None, loop: Any = None) -> Any:
    """An operation through the handler-taking entry point: `registered_handlers` names the handlers given (None entries left out)."""
    return _kernel.run_handlers(operation, payload, handlers, cancel, loop)


# ---- objects over a Rust handle (what the old facades and entry points answered) -------------------------------------------


class Over:
    """A Rust handle and its operations: `obj.method(request)` calls `<prefix>.<method>` with the handle; `close()` releases it once."""

    def __init__(self, handle: str, prefix: str, created: Any = None, session: Any = None) -> None:
        self._cell = _kernel.HandleCell(handle, True, "")
        self._prefix, self._created, self._session = prefix, created, session

    def opened(self) -> Any:
        return self._created

    def handle_id(self) -> str:
        return self._cell.id()

    def close(self) -> None:
        self._cell.close()

    def __enter__(self) -> "Over":
        return self

    def __exit__(self, *_exception: Any) -> None:
        self.close()

    def __getattr__(self, name: str) -> Callable[..., Any]:
        if name.startswith("_"):
            raise AttributeError(name)
        operation = f"{self._prefix}.{name}"

        def method(request: Any = None) -> Any:
            return call_typed(operation, _kernel.layered(dict(request or {}), {"handle": self.handle_id()}))

        return method


def _open_entry(entry: str, request: dict, handlers: dict[str, ToolHandler], closed: str, response_type: Any, prefix: str) -> Over:
    data, session = _kernel.open_call(entry, request, _kernel.table_route(handlers), {}, (closed,))
    created = _kernel.adopt(response_type, data, session)
    return Over(_kernel.created_handle(data), prefix, created, session)


def open_async_fleet(request: Any, handlers: dict[str, ToolHandler]) -> Over:
    """A fleet of asynchronous subagent jobs run by host handlers; the handlers' names are the request's subagents."""
    return _open_entry("ish_ffi_async_jobs_open_fleet_completion", {**dict(request or {}), "subagents": list(handlers)}, handlers, "__ish_fleet_closed",
                       T.AsyncJobsOpenFleetResponse, "async_fleet")


def open_http_server(request: Any, handlers: dict[str, ToolHandler]) -> Over:
    """The agent HTTP server: Rust owns the socket, the host serves the routes; the handlers' names are the request's handlers."""
    return _open_entry("ish_ffi_http_server_open_completion", {**dict(request or {}), "handlers": list(handlers)}, handlers, "__ish_http_server_closed",
                       T.HttpServerOpenResponse, "http_server")


def open_persistence_connector(request: Any, storage: StorageHandler, storage_close: StorageCloseHandler | None = None) -> Over:
    """A persistence store whose records the host stores (a storage connector)."""
    session = _kernel.Session({"__ish_storage": storage._route()}, None, None, ("__ish_storage_closed",), True)
    if storage_close is not None:
        route = storage_close._route()
        session.on_closed = lambda: _kernel.settle_sync(route("", None, Cancellation(), 0))
    data = _kernel.open_retained("ish_ffi_persistence_open_connector_completion", encode(dict(request or {})), session)
    created = _kernel.adopt(T.PersistenceOpenConnectorResponse, data, session)
    return Over(_kernel.created_handle(data), "persistence", created, session)


def build_graph(spec: Any) -> str:
    """A graph spec (entry, nodes, edges, conditional and parallel edges, reducers) built in Rust; the handle of the built graph."""
    spec = spec if isinstance(spec, dict) else {}
    created = {key: spec[key] for key in ("entry", "max_steps", "compensate_on_failure") if spec.get(key) is not None}
    handle = wire(call_typed("workflow.graph.create", created))["handle"]
    for node in spec.get("nodes") or []:
        flat = {key: value for key, value in dict(node).items() if key != "id"}
        flat["name"] = node.get("id", node.get("name"))
        call_typed("workflow.graph.add_node", {"handle": handle, **flat})
    for source, targets in (spec.get("edges") or {}).items():
        for target in targets or []:
            call_typed("workflow.graph.add_edge", {"handle": handle, "source": source, "target": target})
    for source, edge in (spec.get("conditional_edges") or {}).items():
        call_typed("workflow.graph.add_conditional", {"handle": handle, "source": source, "branches": edge.get("branches"), "default": edge.get("default")})
    for source, targets in (spec.get("parallel_edges") or {}).items():
        call_typed("workflow.graph.add_parallel", {"handle": handle, "source": source, "targets": targets})
    for name, reducer in (spec.get("reducers") or {}).items():
        call_typed("workflow.graph.set_reducer", {"handle": handle, "field": name, "reducer": reducer})
    return handle


class WorkflowOver:
    """The durable workflow runs over a persistence handle: graph runs and host callback steps with host step handlers."""

    def __init__(self, handle: str) -> None:
        self.handle = handle

    def _layered(self, request: Any) -> dict:
        return _kernel.layered(dict(request), {"handle": self.handle})

    def _run_graph(self, request: Any, handlers: dict[str, ToolHandler], fallback: ToolHandler | None, cancel: Any, loop: Any) -> Any:
        request = dict(request)
        if "graph" in request:
            request["graph_handle"] = build_graph(request.pop("graph"))
        payload = self._layered(request)
        if fallback is None:
            payload = _kernel.with_member(payload, "registered_handlers", list(handlers))
        data = _kernel.run_call("ish_ffi_workflow_graph_run_completion", payload, None if fallback is None else fallback._route(),
                                _kernel.routes_of(handlers), cancel, loop)
        return decode(T.WorkflowGraphRunResponse, data)

    def run_graph(self, request: Any, handlers: dict[str, ToolHandler], fallback: ToolHandler | None = None, cancel: Any = None) -> Any:
        return self._run_graph(request, handlers, fallback, cancel, None)

    async def run_graph_async(self, request: Any, handlers: dict[str, ToolHandler], fallback: ToolHandler | None = None, cancel: Any = None) -> Any:
        return await _kernel.offload(cancel, self._run_graph, request, handlers, fallback)

    def run_host_step(self, request: Any, handler: ToolHandler, cancel: Any = None) -> Any:
        data = _kernel.run_call("ish_ffi_workflow_callback_step_run_completion", wire(self._layered(request)), handler._route(), {}, cancel, None)
        return decode(T.WorkflowCallbackStepRunResponse, data)


def workflow_over(handle: str) -> WorkflowOver:
    return WorkflowOver(handle)


def side_effect_execute(handle: str, request: Any, handler: ToolHandler, status_lookup: ToolHandler | None = None, cancel: Any = None) -> Any:
    """A transactional side effect over a persistence handle: the tool's handler, and the reserved status lookup when given."""
    payload = wire(_kernel.layered(dict(request), {"handle": handle}))
    reserved = {"__ish_status_lookup": status_lookup}
    payload = _kernel.with_member(payload, "registered_handlers", _kernel.registered(payload.get("tool_name"), reserved))
    data = _kernel.run_call("ish_ffi_transactional_side_effect_run_completion", payload, handler._route(), _kernel.routes_of(reserved), cancel, None)
    return decode(Any, data)


def policy_engine_call(handle: str, operation: str, request: Any, engine: ToolHandler | None, cancel: Any = None) -> Any:
    """A data policy engine operation (check, sanitize, unmask) with the host engine, when given, under the name `policy_engine`."""
    response_type = {"data_policy.engine.check": T.DataPolicyEngineCheckResponse, "data_policy.engine.sanitize": T.DataPolicyEngineSanitizeResponse,
                     "data_policy.engine.unmask": T.DataPolicyEngineUnmaskResponse}[operation]
    payload = _kernel.layered(dict(request), {"handle": handle})
    return decode(response_type, _kernel.run_handlers(operation, payload, {"policy_engine": engine}, cancel, None))


# ---- handlers from plain functions -----------------------------------------------------------------------------------


def tool_handler(handler: Callable[[str, Any], Any]) -> ToolHandler:
    """A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out."""
    return ToolHandler.blocking(lambda name, args, cancel: handler(name, args))


def model_handler(handler: Callable[[Any], Any]) -> ModelHandler:
    """A host model: the request as JSON in, the response as JSON out."""
    return ModelHandler.blocking(lambda request, chunks, cancel: typed(T.ModelResponse, handler(wire(request))))


def lifecycle_handler(handler: Callable[[Any], Any]) -> LifecycleHandler:
    """A host lifecycle hook: the request as JSON in, the replacement context (None: none) out."""
    return LifecycleHandler.blocking(lambda request, cancel: handler(wire(request)))


def policy_handler(handler: Callable[[Any], Any]) -> PolicyDecisionHandler:
    """A host policy decision: the request as JSON in, the decision out."""
    return PolicyDecisionHandler.blocking(lambda request, cancel: handler(request))


def host_primitives(request: dict, handlers: AgentHandlers, tool: ToolHandler, subagent: ToolHandler) -> None:
    """Moves the host tools and host workflows (descriptors without an `operation`) and the host subagents out of the request into the handlers;
    the runner composes `registered_tools` and the callback order from them."""
    kept = []
    for descriptor in request.get("tools") or []:
        if descriptor.get("operation") is not None:
            kept.append(descriptor)
        else:
            handlers.tools = [*(handlers.tools or []), HostTool(descriptor=descriptor, handler=tool)]
    if isinstance(request.get("tools"), list):
        request["tools"] = kept
    workflows = []
    for descriptor in request.get("workflows") or []:
        if descriptor.get("operation") is not None:
            workflows.append(descriptor)
        else:
            handlers.workflows = [*(handlers.workflows or []), HostWorkflow(descriptor=descriptor, handler=tool)]
    if isinstance(request.get("workflows"), list):
        request["workflows"] = workflows
    for descriptor in request.pop("host_subagents", None) or []:
        handlers.host_subagents = [*(handlers.host_subagents or []), HostSubagent(descriptor=descriptor, handler=subagent)]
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
        raise IshError(f"unsupported storage operation {operation}", "host_callback_failed", {})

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
