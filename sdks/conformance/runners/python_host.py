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
import dataclasses
import threading
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable

from ish import (Agent, AsyncSubagent, AsyncTool, BlobTable, Context, DataPolicy, EventBus, Graph, McpClient, Memory, ObjectTable, Persistence,
                 Plan, Sandbox, SecretMasker, SideEffect, Skills, Subagent, Tool, Workflow, _kernel, _ops)
from ish import types as T
from ish._kernel import Cancellation, decode, encode, parse
from ish._operations import Operations
from ish.errors import IshError
from ish.streams import AgentStream

import python_dispatch

_OPERATIONS: Operations | None = None
_LOCK = threading.Lock()


def text_parts(text: str) -> list:
    """A message's content as the wire has it: a list of typed parts (a plain string is not accepted)."""
    return [{"type": "text", "text": text}]


def content_text(content: Any) -> str:
    """The text of a message's content: its text parts joined (a part list is how every message carries content)."""
    if isinstance(content, list):
        return "".join(part.get("text", "") for part in content if isinstance(part, dict) and part.get("type") == "text")
    return "" if content is None else str(content)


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
    """The JSON details Rust sent with an error (`details` answers a typed record for the classes that document members); a reading
    Rust refuses shows as `{"refused": code}`, never as no details."""
    try:
        return error.raw_details
    except IshError as refused:
        return {"refused": refused.code}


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


# ---- the agent run: the SDK's public Agent class (Rust layers, composes and runs) -----------------------------------------

_RUN_ENTRY = "ish_ffi_agent_run_completion_v2"

_OPTION_OF = {wire_key: member for member, wire_key in Agent._OPTIONS}
# The request members that are objects over a Rust handle (the runner holds the handle; the object never releases it).
_HANDLE_MEMBERS = {"blob_table_handle": BlobTable, "object_table_handle": ObjectTable, "persistence_handle": Persistence,
                   "data_policy_handle": DataPolicy, "secret_masker_handle": SecretMasker, "skill_catalog_handle": Skills,
                   "context_handle": Context, "memory_handle": Memory, "sandbox_handle": Sandbox, "plan_handle": Plan,
                   "event_bus_handle": EventBus}


class _Inexpressible(Exception):
    """A request the public classes cannot express (a descriptor-only tool, an unknown member): it runs through the raw entry."""


def attached(cls: Any, handle: str, owned: bool = False) -> Any:
    """The class over a handle the runner holds (a handle named by a case): an object that never releases it, or (`owned`) that releases
    it with its `close`, as the last holder of an object does in Rust."""
    held: Any = object.__new__(cls)
    held._cell = _kernel.HandleCell(handle, owned, cls.__name__, "handle")
    return held


def _present(members: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in members.items() if value is not None}


def _descriptor_name(descriptor: Any) -> Any:
    return descriptor.get("name") if isinstance(descriptor, dict) else getattr(descriptor, "name", None)


def _primitive(kind: str, item: Any) -> dict[str, Any]:
    """The facts of one host primitive, as given: an absent descriptor or handler is sent absent and Rust decides."""
    return _present({"kind": kind, "name": _descriptor_name(item.descriptor), "has_executor": item.handler is not None, "descriptor": item.descriptor})


_PRIMITIVE_KINDS = {"tools": "tool", "workflows": "workflow", "subagents": "host_subagent"}
# The callbacks the host gives the agent's own layer, in the order of the description: attribute, member, callback, bit, model argument.
_FUNCTION_MEMBERS = (("stream", "on_event", "__ish_event", 32, None), ("lifecycle", "on_lifecycle", "__ish_lifecycle", 2, None),
                     ("model", "model_handler", "__ish_model", 4, "model_provider"), ("draft_model", "draft_model_handler", "__ish_draft_model", 16, "draft_model_provider"),
                     ("policy_decision", "policy_handler", "__ish_policy_decision", 1, None), ("tool_stages", "on_tool_stage", "__ish_tool_stage", 8, None))


def _compose(request: dict, handlers: AgentHandlers) -> tuple[Any, dict[str, Any], int]:
    """Reports the handlers' facts to Rust's request composition and builds the table of handlers Rust's answer names. The host's callbacks are the
    agent's own layer; its tools, workflows, subagents and persistence hooks are the run's own layer (what Rust's runner gives `agent_of`)."""
    lists = {"tools": handlers.tools, "workflows": handlers.workflows, "subagents": handlers.host_subagents}
    functions = [("async_model_handler" if member == "model_handler" and getattr(handlers, attr) is not None and getattr(handlers, attr)._asynchronous else member, callback, bit, getattr(handlers, attr), provider)
                 for attr, member, callback, bit, provider in _FUNCTION_MEMBERS]
    agent_members = [_present({"member": member, "model_arguments": [{"field": provider, "host_provider": True}] if provider else None})
                     for member, _, _, handler, provider in functions if handler is not None]
    run_members = [{"member": name, "primitives": [_primitive(_PRIMITIVE_KINDS[name], item) for item in items]} for name, items in lists.items() if items]
    run_members += [{"member": "persistence_hooks", "persistence_hooks": list(handlers.host_persistence)}] if handlers.host_persistence else []
    composed = _kernel.native_call(_ops.AGENT_REQUEST_COMPOSE, encode({"request": request, "host": {"layers": [{"members": agent_members}, {"members": run_members}]}}))
    routes: dict[str, Any] = {}
    subagents: dict[str, Any] = {}
    for chosen in composed["host_primitives"]:
        handler = lists[chosen["member"]][chosen["index"]].handler
        if chosen["member"] == "subagents":
            subagents[chosen["name"]] = handler
        elif handler is not None:
            routes[chosen["name"]] = handler._route()
    routes["__ish_host_subagent"] = _kernel.selected_routes({name: handler._route() for name, handler in subagents.items()}, "subagent_name", "subagent")
    routes["__ish_host_persistence"] = _kernel.selected_routes({name: handler._route() for name, handler in handlers.host_persistence.items()}, "hook", "host_persistence")
    chosen_members = {choice["member"] for choice in composed["host_members"]}
    mask = 0
    for member, callback, bit, handler, _ in functions:
        if member in chosen_members:
            routes[callback] = handler._route()
            mask += bit
    return composed["request"], routes, mask


def agent_request(request: Any) -> dict:
    """The agent request of a JSON payload: a JSON object (an IshError when it is not one). The request is not decoded as
    `types.AgentRunRequest` here: that type names the public `Tool` values (its `tools` member), not the wire descriptors the
    cases send, so Rust alone checks the members."""
    return decode(dict[str, Any], request)


def _tool_function(handler: ToolHandler, name: Any) -> Callable[..., Any]:
    """The function of a public Tool, Workflow or Subagent over a runner handler (the handler gets the primitive's own name)."""
    if handler._asynchronous:
        async def served_async(args: Any, cancel: Any) -> Any:
            return await handler._function(name, args, cancel)

        return served_async

    def served(args: Any, cancel: Any) -> Any:
        return handler._function(name, args, cancel)

    return served


def _value_of(cls: Any, asynchronous_cls: Any, descriptor: Any, handler: ToolHandler) -> Any:
    """A public Tool or Subagent value from a wire descriptor: the descriptor's members, served by the runner handler."""
    members = descriptor if isinstance(descriptor, dict) else {}
    names = {wire_key: member for member, wire_key in cls._WIRE}
    if any(key not in names for key in members):
        raise _Inexpressible()
    given = {names[key]: (attached(Skills, value) if key == "skill_catalog_handle" and isinstance(value, str) else value) for key, value in members.items()}
    required = [given.pop(member, None) for member in (("name", "description", "parameters") if cls is Tool else ("name", "description"))]
    kind = asynchronous_cls if handler._asynchronous else cls
    return kind(*required, _tool_function(handler, members.get("name")), **given)


def _host_values(request: dict, handlers: AgentHandlers) -> dict[str, Any]:
    """The Agent members the handlers make: host tools, workflows and subagents as public values, the callbacks as functions."""
    if any(request.get(key) for key in ("tools", "workflows")):
        raise _Inexpressible()  # descriptors Rust runs itself (an `operation`) are no host function of the public Tool
    members: dict[str, Any] = {}
    if handlers.tools:
        members["tools"] = [_value_of(Tool, AsyncTool, item.descriptor, item.handler) for item in handlers.tools]
    if handlers.workflows:
        members["workflows"] = [_value_of(Tool, AsyncTool, item.descriptor, item.handler) for item in handlers.workflows]
    if handlers.host_subagents:
        members["subagents"] = [_value_of(Subagent, AsyncSubagent, item.descriptor, item.handler) for item in handlers.host_subagents]
    if handlers.host_persistence:
        members["persistence_hooks"] = {name: _tool_function(handler, name) for name, handler in handlers.host_persistence.items()}
    if handlers.stream is not None:
        members["on_event"] = lambda event: handlers.stream._function(wire(event), None)
    if handlers.lifecycle is not None:
        members["on_lifecycle"] = lambda event: handlers.lifecycle._function(event, None)
    if handlers.model is not None:
        model = handlers.model
        if model._asynchronous:
            async def model_async(event: Any, chunks: Any) -> Any:
                return await model._function(event, chunks, None)

            members["async_model_handler"] = model_async
        else:
            members["model_handler"] = lambda event, chunks: model._function(event, chunks, None)
    if handlers.draft_model is not None:
        draft = handlers.draft_model
        members["draft_model_handler"] = lambda event, chunks: draft._function(event, chunks, None)
    if handlers.policy_decision is not None:
        members["policy_handler"] = lambda args: handlers.policy_decision._function(args, None)
    if handlers.tool_stages is not None:
        members["on_tool_stage"] = lambda args, cancel: handlers.tool_stages._function("", args, cancel)
    return members


def _overrides(request: dict) -> dict[str, Any]:
    """The per-run options of a request: its members under the public names, the handle members as objects over those handles."""
    overrides: dict[str, Any] = {}
    for key, value in request.items():
        member = _OPTION_OF.get(key)
        if member is None:
            raise _Inexpressible()
        if key in _HANDLE_MEMBERS and isinstance(value, str):
            value = attached(_HANDLE_MEMBERS[key], value)
        elif key == "mcp_client_handles" and isinstance(value, list) and all(isinstance(item, str) for item in value):
            value = [attached(McpClient, item) for item in value]
        overrides[member] = value
    return overrides


def _public(request: Any, handlers: AgentHandlers) -> tuple[Agent, str, dict[str, Any]]:
    """The Agent over the handlers, the prompt and the per-run options of a request: what Rust's runner builds with `agent_of`."""
    request = dict(agent_request(request))
    prompt = request.pop("user_prompt", "")
    if not isinstance(prompt, str):
        raise _Inexpressible()
    overrides = _overrides({key: value for key, value in request.items() if key not in ("tools", "workflows")})
    members = _host_values(request, handlers)
    # The callbacks are the agent's own members; the tools, workflows, subagents and persistence hooks are the run's own (what Rust's runner gives `agent_of`).
    given = {name: members.pop(name) for name in ("tools", "workflows", "subagents", "persistence_hooks") if name in members}
    return Agent(**members), prompt, {**overrides, **given}


def _raw(request: Any, handlers: AgentHandlers) -> tuple[dict, dict[str, Any], int]:
    """A request the public classes cannot express (tools Rust runs itself, which no host function serves): Rust's layering of it,
    then the composition, whose primitives name those tools as Rust's own typed tools do (no executor)."""
    request = dict(agent_request(request))
    prompt = request.pop("user_prompt", "")
    rust_run = [HostTool(descriptor=item, handler=None) for item in request.pop("tools", None) or []]
    rust_workflows = [HostWorkflow(descriptor=item, handler=None) for item in request.pop("workflows", None) or []]
    layered = _kernel.native_call(_ops.AGENT_REQUEST_LAYER, encode({"layers": [{}, request, {"user_prompt": prompt}]}))["request"]
    return _compose(layered, dataclasses.replace(handlers, tools=[*rust_run, *handlers.tools], workflows=[*rust_workflows, *handlers.workflows]))


def _run_raw(request: Any, handlers: AgentHandlers, cancellation: Cancellation | None, loop: Any) -> Any:
    composed, routes, mask = _raw(request, handlers)
    return decode(T.AgentRunResponse, _kernel.run_call(_RUN_ENTRY, composed, None, routes, cancellation, loop, mask))


def open_stream(request: Any, handlers: AgentHandlers, cancel: Any = None, loop: Any = None) -> AgentStream:
    """Opens one streamed agent run (the first pull starts it)."""
    try:
        agent, prompt, overrides = _public(request, handlers)
    except _Inexpressible:
        stream = _kernel.native_call(_ops.AGENT_STREAM_OPEN, encode({}))["stream"]
        composed, routes, mask = _raw(request, handlers)
        session = _kernel.Session(routes, None, loop)
        composed["stream_handle"] = stream
        session.spawn(_RUN_ENTRY, encode(composed), cancel, 0, mask)
        return AgentStream._start(stream, session)
    return agent.stream(prompt, cancellation=cancel, **overrides)


def run_agent_typed(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """One agent run with the handlers given; the typed response."""
    try:
        agent, prompt, overrides = _public(request, handlers)
    except _Inexpressible:
        return _run_raw(request, handlers, cancel, None)
    return agent.run(prompt, cancellation=cancel, **overrides)


def run_agent(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """One agent run with the handlers given; the typed response as JSON."""
    return wire(run_agent_typed(request, handlers, cancel))


async def run_agent_coroutine(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """The async form of the run (on a worker thread, its handlers served on the running loop); the typed response."""
    try:
        agent, prompt, overrides = _public(request, handlers)
    except _Inexpressible:
        return await _kernel.offload(cancel, _run_raw, request, handlers)
    return await agent.run_async(prompt, cancellation=cancel, **overrides)


def run_agent_async(request: Any, handlers: AgentHandlers, cancel: Any = None) -> Any:
    """`run_agent` through the async form: the only form whose handlers Rust lets run concurrently (a blocking call serves one at a time)."""
    return wire(asyncio.run(run_agent_coroutine(request, handlers, cancel)))


def stream_result(stream: AgentStream) -> Any:
    """The response of a stream: None after an early stop (Rust's `stream_not_finished`, or a response with no member set)."""
    try:
        response = stream.result()
    except IshError as error:
        if error.code == "stream_not_finished":
            return None
        raise
    return None if not any(value not in (None, 0, False, "", [], {}) for value in wire(response).values()) else response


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
        result = stream_result(stream)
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
    routes = {name: handler._route() for name, handler in handlers.items() if handler is not None}
    body = {**payload, "registered_handlers": list(routes)}
    return _kernel.run_call("ish_ffi_call_with_completion_handlers", {"operation": operation, "payload": body}, None, routes, cancel, loop)


# ---- objects over a Rust handle (what the old facades and entry points answered) -------------------------------------------


class Over:
    """A Rust handle and its operations: `obj.method(request)` calls `<prefix>.<method>` with the handle; `close()` releases it once."""

    def __init__(self, handle: str, prefix: str, answer: Any = None, session: Any = None) -> None:
        self._cell = _kernel.HandleCell(handle, True, "", "handle", answer)
        self._prefix, self._session = prefix, session

    def opened(self, member: str) -> Any:
        """One member of the answer that opened the handle."""
        return self._cell.member("member", member, None)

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
            return call_typed(operation, _kernel.layered(None, dict(request or {}), {"handle": self.handle_id()}))

        return method


def _table_route(table: dict[str, ToolHandler]) -> Any:
    """A route serving every callback name from a table of handlers; Rust answers a name that is not in it."""

    def serve(name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
        return table[_kernel.picked(table, "name", "handler", {"name": name})]._route()(name, args, cancel, rid)

    return serve


def _open_entry(entry: str, request: dict, handlers: dict[str, ToolHandler], closed: str, prefix: str) -> Over:
    data, session = _kernel.open_call(entry, request, _table_route(handlers), {}, (closed,))
    return Over(_kernel.created_handle(data), prefix, data, session)


def open_async_fleet(request: Any, handlers: dict[str, ToolHandler]) -> Over:
    """A fleet of asynchronous subagent jobs run by host handlers; the handlers' names are the request's subagents."""
    return _open_entry("ish_ffi_async_jobs_open_fleet_completion", {**dict(request or {}), "subagents": list(handlers)}, handlers, "__ish_fleet_closed", "async_fleet")


def open_http_server(request: Any, handlers: dict[str, ToolHandler]) -> Over:
    """The agent HTTP server: Rust owns the socket, the host serves the routes; the handlers' names are the request's handlers."""
    return _open_entry("ish_ffi_http_server_open_completion", {**dict(request or {}), "handlers": list(handlers)}, handlers, "__ish_http_server_closed", "http_server")


def open_persistence_connector(request: Any, storage: StorageHandler, storage_close: StorageCloseHandler | None = None) -> Over:
    """A persistence store whose records the host stores (a storage connector)."""
    routes = {"__ish_storage": storage._route()}
    if storage_close is not None:
        routes["__ish_storage_close"] = storage_close._route()
    session = _kernel.Session(routes, None, None, ("__ish_storage_closed",), True)
    options = {**dict(request or {}), "close_function": storage_close is not None}
    data = _kernel.open_retained("ish_ffi_persistence_open_connector_completion", encode(options), session)
    return Over(_kernel.created_handle(data), "persistence", data, session)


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


def _step(handlers: Any, key: str) -> Callable[..., Any]:
    """The function of one graph node: the runner's handler of that name, or the one handler that serves every node (an unknown
    name is Rust's `not_registered`)."""
    handler = handlers if isinstance(handlers, ToolHandler) else handlers.get(key)
    if handler is None:
        def missing(_args: Any, _cancel: Any) -> Any:
            call_typed("host.state.require", {"subject": "handler", "state": "not_registered", "name": key})

        return missing
    return _tool_function(handler, key)


def _graph_of(spec: Any, handlers: Any, fallback: ToolHandler | None) -> Graph:
    """The graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers), built through the Graph class (wf.rs `graph_of`)."""
    spec = spec if isinstance(spec, dict) else {}
    created = {key: spec[key] for key in ("entry", "max_steps") if spec.get(key) is not None}
    if spec.get("compensate_on_failure") is True:
        created["compensate_on_failure"] = True
    graph = Graph(**created)
    for node in spec.get("nodes") or []:
        flat = {key: value for key, value in dict(node).items() if key != "id"}
        flat["name"] = node.get("id", node.get("name"))
        name = flat.pop("name") if isinstance(flat.get("name"), str) else ""
        key = flat["handler"] if isinstance(flat.get("handler"), str) else name
        if fallback is None:
            graph.add_node(name, _step(handlers, key), **flat)
        else:
            # The fallback handler serves every node: the node is added without a function of its own.
            call_typed("workflow.graph.add_node", {**flat, "name": name, "handle": graph._handle()})
    for source, targets in (spec.get("edges") or {}).items():
        for target in targets or []:
            graph.add_edge(source, target)
    for source, edge in (spec.get("conditional_edges") or {}).items():
        graph.add_branch(source, edge.get("branches"), edge.get("default") or "")
    for source, targets in (spec.get("parallel_edges") or {}).items():
        graph.add_parallel(source, targets)
    for field_name, reducer in (spec.get("reducers") or {}).items():
        graph.set_reducer(field_name, reducer)
    return graph


class WorkflowOver:
    """The durable workflow runs over a persistence handle: graph runs and host callback steps through the Workflow and Graph classes."""

    def __init__(self, handle: str) -> None:
        self.handle = handle

    def _workflow(self, request: dict) -> Workflow:
        workflow_id = request.get("workflow_id")
        workflow = attached(Workflow, self.handle)  # the persistence handle is the runner's: constructing a Workflow would create another one
        workflow._members = {"workflow_id": workflow_id if isinstance(workflow_id, str) else ""}
        return workflow

    def _prepared(self, request: Any, handlers: Any, fallback: ToolHandler | None) -> tuple[Workflow, Graph, Any, dict]:
        request = dict(request)
        graph = _graph_of(request.get("graph"), handlers, fallback)
        initial_state = request.get("initial_state")
        options = {key: value for key, value in request.items() if key not in ("graph", "initial_state", "handle", "workflow_id")}
        return self._workflow(request), graph, initial_state, options

    @staticmethod
    def _fallback(fallback: ToolHandler | None) -> Callable[..., Any] | None:
        return None if fallback is None else _tool_function(fallback, "")

    def run_graph(self, request: Any, handlers: Any, fallback: ToolHandler | None = None, cancel: Any = None) -> Any:
        workflow, graph, initial_state, options = self._prepared(request, handlers, fallback)
        try:
            return workflow.run_graph(graph, initial_state, fallback=self._fallback(fallback), cancellation=cancel, **options)
        finally:
            graph.close()

    async def run_graph_async(self, request: Any, handlers: Any, fallback: ToolHandler | None = None, cancel: Any = None) -> Any:
        workflow, graph, initial_state, options = self._prepared(request, handlers, fallback)
        try:
            return await workflow.run_graph_async(graph, initial_state, fallback=self._fallback(fallback), cancellation=cancel, **options)
        finally:
            graph.close()

    def run_host_step(self, request: Any, handler: ToolHandler, cancel: Any = None) -> Any:
        request = dict(request)
        name = request.get("step_name") if isinstance(request.get("step_name"), str) else ""
        key = request.get("step_key") if isinstance(request.get("step_key"), str) else ""
        options = {member: value for member, value in request.items() if member not in ("step_name", "step_key", "handle", "workflow_id")}
        return self._workflow(request).run_step(name, key, _tool_function(handler, name), cancellation=cancel, **options)


def workflow_over(handle: str) -> WorkflowOver:
    return WorkflowOver(handle)


def side_effect_execute(store: Persistence, request: Any, handler: ToolHandler, status_lookup: ToolHandler | None = None, cancel: Any = None) -> Any:
    """`SideEffect.execute` over a persistence object: the tool's handler, and the status lookup when given."""
    request = dict(request)
    options = {key: request[key] for key in ("idempotency_key", "arguments") if request.get(key) is not None}
    text = lambda key: request[key] if isinstance(request.get(key), str) else ""  # noqa: E731
    lookup = None if status_lookup is None else _tool_function(status_lookup, "__ish_status_lookup")
    return SideEffect(store).execute(text("intent_id"), text("step_id"), text("tool_name"), request.get("capability_tier"),
                                     _tool_function(handler, text("tool_name")), status_lookup=lookup, cancellation=cancel, **options)


def policy_engine_call(policy: DataPolicy, operation: str, request: Any, engine: ToolHandler | None, cancel: Any = None) -> Any:
    """A data policy engine operation (check, sanitize, unmask) through the DataPolicy class, with the host engine when given."""
    members = dict(wire(request))
    masker = members.pop("masker_handle", None)
    for key in ("handle",):
        members.pop(key, None)
    text = lambda key: members.pop(key) if isinstance(members.get(key), str) else ""  # noqa: E731
    function = None if engine is None else _tool_function(engine, "engine")
    if operation == "data_policy.engine.check":
        return wire(policy.check(text("source_tool"), text("target_tool"), engine=function, cancellation=cancel, **members))
    if operation == "data_policy.engine.sanitize":
        return {"sanitized": policy.sanitize(text("payload"), engine=function, cancellation=cancel, **members)}
    return {"value": policy.unmask(attached(SecretMasker, masker if isinstance(masker, str) else ""), engine=function, cancellation=cancel, **members)}


# ---- handlers from plain functions -----------------------------------------------------------------------------------


def tool(name: str, handler: ToolHandler) -> Any:
    """A public Tool value served by `handler` under `name` (a tool of the case's own: no descriptor members)."""
    return _value_of(Tool, AsyncTool, {"name": name}, handler)


def subagent(name: str, handler: ToolHandler) -> Any:
    """A public Subagent value served by `handler` under `name`."""
    return _value_of(Subagent, AsyncSubagent, {"name": name}, handler)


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
