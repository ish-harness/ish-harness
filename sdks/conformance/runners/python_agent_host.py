"""The Python runner's agent host and shared utilities (the port of sdks/conformance/rust/src/main.rs from invoke_failed
through run_operation_sequence): the small helpers every section uses, the protocol host probes, the host callbacks of the
agent cases (tools, host subagents, lifecycle, host model, policy decision, stream events), the agent call itself and the
operation_sequence runner.
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import tempfile
import threading
import time
import uuid
from pathlib import Path
from typing import Any

from ish import Agent, McpServer, Tool, _kernel
from ish import types as T
from ish.errors import IshError

import python_concurrency
import python_host
from python_host import AgentHandlers, InvokeError, invoke, invoke_raw, tool_handler


def invoke_failed(op: str, payload: Any) -> Any:
    try:
        invoke(op, payload)
    except InvokeError as error:
        return {"error": error.message, "code": error.code}
    return None


def canonical_json(value: Any) -> Any:
    if isinstance(value, list):
        return [canonical_json(item) for item in value]
    if isinstance(value, dict):
        return {key: canonical_json(value[key]) for key in sorted(value)}
    return value


def env_str(key: str) -> str:
    return os.environ.get(key, "")


def now_secs() -> float:
    return time.time()


def now_ns() -> int:
    return time.time_ns()


def unique_temp_dir(prefix: str) -> Path:
    directory = Path(tempfile.gettempdir()) / f"{prefix}{uuid.uuid4().hex}"
    directory.mkdir(parents=True, exist_ok=True)
    return directory


class TempDirGuard:
    """Removes the directory when closed (Rust's Drop): use `with`, or call close(); also removed when collected."""

    def __init__(self, path: Any) -> None:
        self.path = Path(path)
        self._closed = False

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            shutil.rmtree(self.path, ignore_errors=True)

    def __enter__(self) -> "TempDirGuard":
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()

    def __del__(self) -> None:
        self.close()


class AgentCallbackState:
    def __init__(self, kind: str, tool_flags: dict | None = None) -> None:
        self.kind = kind
        self.tool_flags = tool_flags if tool_flags is not None else {}
        self.lock = threading.Lock()
        self.events: list[str] = []
        self.tool_arguments: list[Any] = []
        self.tool_metadata_active = 0
        self.tool_metadata_max_active = 0
        self.tool_metadata_arguments: list[str] = []
        self.host_model_requests: list[Any] = []
        self.host_subagent_results: dict | None = None
        self.nested_model: Any = None
        self.stream_summary: list[Any] = []
        self.streamed_content: str | None = None
        self.stream_metrics: Any = None
        self.callback_failure: str | None = None
        self.tool_failure_id: int | None = None

    @classmethod
    def new(cls, kind: str, tool_flags: dict | None = None) -> "AgentCallbackState":
        return cls(kind, tool_flags)


# The bytes every runner serves through the MCP stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
# CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.
PROTOCOL_STDIO_INPUT = (
    '{"jsonrpc":"2.0","id":1,"method":"ping"}\r\n\n{bad\n{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dup","arguments":{}}}'
)


def _get(value: Any, key: Any) -> Any:
    """serde_json's `value[key]`: null for a missing member or a non-container."""
    if isinstance(value, dict):
        return value.get(key)
    if isinstance(value, list) and isinstance(key, int):
        return value[key] if 0 <= key < len(value) else None
    return None


def _str(value: Any) -> str:
    """`as_str().unwrap_or_default()`."""
    return value if isinstance(value, str) else ""


def _joined(value: Any) -> str:
    """A string, or a list of strings put together (so that one can name an earlier answer)."""
    return "".join(map(_str, value)) if isinstance(value, list) else _str(value)


def _to_string(value: Any) -> str:
    """serde_json's compact `Value::to_string()`."""
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def mcp_server_host_tools() -> dict:
    """An McpServer given host tools through the SDK's public surface: Rust keeps the catalog, so the tools are listed and one is run."""

    def add(arguments: Any, _cancellation: Any) -> Any:
        return arguments["a"] + arguments["b"]

    def echo(arguments: Any, _cancellation: Any) -> Any:
        return arguments["text"]

    tools = [Tool("add", "Add two integers.", "a: integer, b: integer", add), Tool("echo", "Echo the text.", "text: string", echo)]
    listing = {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
    server = McpServer(server_name="host-tools", server_version="1.0.0")
    try:
        listed = server.handle(listing, tools)
        called = server.handle({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "add", "arguments": {"a": 40, "b": 2}}}, tools)
        again = server.handle(listing, tools)
    finally:
        server.close()
    listed_tools = _get(_get(listed, "result"), "tools") or []
    result = _get(called, "result")
    return {"mcp_server_host_tools": {
        "listed": [_get(t, "name") for t in listed_tools],
        "descriptions": [_get(t, "description") for t in listed_tools],
        "called": _get(_get(_get(result, "content"), 0), "text"),
        "call_is_error": _get(result, "isError"),
        "listed_after_second_call": [_get(t, "name") for t in (_get(_get(again, "result"), "tools") or [])],
    }}


def protocol_host_probes() -> dict:
    """The protocol probes every SDK runs through its McpServer and A2ARouter. The SDK has no A2A router
    host method, so only the MCP probes run here (a2a_send_response is a generator gap)."""
    out: dict = {}
    dup_tools = [
        {"name": "dup", "description": "first", "inputSchema": {"type": "object"}},
        {"name": "dup", "description": "second", "inputSchema": {"type": "object"}},
    ]
    server = invoke("mcp.server.create", {})["handle"]
    names: set[str] = set()
    for descriptor in dup_tools:
        registered = python_host.call_typed(
            "mcp.server.register", {"handle": server, "kind": "tool", "descriptor": descriptor, "has_handler": True}
        )
        names.add(registered.handler)

    # first registration wins: the host table holds the first handler for tool:dup
    def dup_handler(name: str, _args: Any) -> Any:
        if name == "tool:dup":
            return "first"
        raise IshError(f"unexpected handler {name}", "host_callback_failed", {})

    def tool() -> dict:
        return {name: tool_handler(dup_handler) for name in sorted(names)}

    listed = python_host.entry_call(
        "mcp.server.handle", {"handle": server, "request": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}}, tool()
    )
    called = python_host.entry_call(
        "mcp.server.handle",
        {"handle": server, "request": {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "dup", "arguments": {}}}},
        tool(),
    )
    listed_tools = _get(_get(listed["response"], "result"), "tools")
    out["mcp_duplicate_tools"] = {
        "listed": [_get(t, "description") for t in (listed_tools if isinstance(listed_tools, list) else [])],
        "called": _get(_get(_get(_get(called["response"], "result"), "content"), 0), "text"),
    }
    state_lock = threading.Lock()
    input_cell = [base64.b64encode(PROTOCOL_STDIO_INPUT.encode()).decode()]
    written = [""]
    stdio_handlers = tool()

    def stdio_read(_name: str, _args: Any) -> Any:
        with state_lock:
            taken, input_cell[0] = input_cell[0], None
        return taken if taken is not None else ""

    def stdio_write(_name: str, args: Any) -> Any:
        with state_lock:
            written[0] += _str(_get(args, "data"))
        return None

    stdio_handlers["__ish_stdio_read"] = tool_handler(stdio_read)
    stdio_handlers["__ish_stdio_write"] = tool_handler(stdio_write)
    served = python_host.entry_call("mcp.server.serve_stdio", {"handle": server}, stdio_handlers)
    responses = []
    # Rust's str::lines: split on \n, drop one trailing \r, no final empty line
    lines = written[0].split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    for line in (line[:-1] if line.endswith("\r") else line for line in lines):
        try:
            responses.append(json.loads(line))
        except ValueError:
            responses.append(None)
    stdio_result = {"handled": served.get("messages"), "responses": responses}
    out["mcp_stdio_async"] = stdio_result
    out["mcp_stdio"] = dict(stdio_result)
    invoke("handle.close", {"handle": server})
    return out


_DONE_KEYS = (
    "content",
    "prompt_tokens",
    "completion_tokens",
    "reasoning_tokens",
    "total_tokens",
    "total_cost_usd",
    "cost_is_estimate",
    "cost_estimate_complete",
    "tool_calls_count",
    "data",
    "model_usages",
    "verification",
)


def on_stream_event(state: AgentCallbackState, event: Any) -> None:
    """Summarizes one stream event the way every runner reports it (the done event keeps its listed members only)."""
    event_type = _str(_get(event, "event_type"))
    raw_data = _get(event, "data")
    data = raw_data
    if event_type == "done" and isinstance(raw_data, dict):
        data = {key: raw_data.get(key) for key in _DONE_KEYS}
        content = raw_data.get("content")
        with state.lock:
            state.streamed_content = content if isinstance(content, str) else None
            state.stream_metrics = raw_data
    with state.lock:
        state.stream_summary.append({"event_type": event_type, "data": data})


def on_policy_decision(req: Any) -> Any:
    """The host policy decision of the policy cases: sanitize rewrites one ticket, everything else is allowed."""
    if _get(req, "action") == "sanitize":
        payload = _str(_get(req, "payload"))
        sanitized = payload.replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]")
        return {"allowed": True, "sanitized_payload": sanitized}
    return {"allowed": True}


def on_lifecycle(state: AgentCallbackState, req: Any) -> Any:
    """The host lifecycle hook: records the event and, per case kind, answers a changed context (None: no change)."""
    event = _str(_get(req, "event"))
    with state.lock:
        state.events.append(event)
    ctx = _get(req, "context")
    if state.kind == "model_lifecycle" and event == "before_model" and _get(req, "chunk") is None:
        arr = _get(ctx, "input_payload")
        if isinstance(arr, list):
            arr.append({"role": "system", "content": python_host.text_parts("conformance-before-model")})
        return ctx
    if state.kind == "model_lifecycle" and event == "after_model":
        obj = _get(ctx, "output_payload")
        if isinstance(obj, dict):
            obj["content"] = "conformance-after-model"
        return ctx
    if state.kind == "tool_lifecycle" and event == "before_tool":
        obj = _get(ctx, "input_payload")
        if isinstance(obj, dict):
            obj["value"] = "conformance-mutated"
        return ctx
    if state.kind == "tool_lifecycle" and event == "after_tool":
        if isinstance(ctx, dict):
            ctx["output_payload"] = "conformance-after-tool"
        return ctx
    if state.kind == "before_model_failure" and event == "before_model":
        with state.lock:
            state.callback_failure = "conformance lifecycle failure"
        raise IshError("conformance lifecycle failure", "host_callback_failed", {})
    return None


def on_model_call(state: AgentCallbackState, req: Any) -> Any:
    """The host model of the host-model cases: the first call asks for a tool, the next one answers."""
    with state.lock:
        state.host_model_requests.append(req)
        call_index = len(state.host_model_requests)
    if call_index == 1:
        return {
            "content": None,
            "tool_calls": [{"id": "host-call-1", "name": "lookup", "arguments": {"key": "parity"}}],
            "prompt_tokens": 2,
            "completion_tokens": 1,
        }
    return {
        "content": '{"answer":"host provider worked"}',
        "tool_calls": [],
        "prompt_tokens": 3,
        "completion_tokens": 2,
    }


class _HostError(Exception):
    """A host callback's `Err(String)`."""


def host_subagent_invocation(state: AgentCallbackState, args: Any) -> str:
    """Rust-owned host-subagent dispatch: Rust has already normalised the arguments, routed by name,
    and guarded delegation; the host only runs the child it declared. Raises _HostError for Rust's Err(String)."""
    with state.lock:
        if state.host_subagent_results is None:
            state.host_subagent_results = {}
        results = state.host_subagent_results
        nested_model = state.nested_model
    kind = state.kind
    if kind == "host_subagent_normalized_arguments":
        prompt = _str(_get(args, "prompt"))
        with state.lock:
            state.tool_arguments.append(prompt)
            results["subagent_name"] = _get(args, "subagent_name")
            results["prompt"] = _get(args, "prompt")
            results["context"] = _get(args, "context")
            results["delegation_depth"] = _get(_get(args, "delegation"), "depth")
            results["delegation_chain"] = _get(_get(args, "delegation"), "chain")
        return "host-child-result"
    if kind == "host_subagent_unknown_name":
        with state.lock:
            previous = results.get("host_invocations")
            count = (previous if isinstance(previous, int) and not isinstance(previous, bool) else 0) + 1
            results["host_invocations"] = count
        return "host-child-result"
    if kind == "host_subagent_nested_depth":
        with state.lock:
            previous = results.get("outer_invocations")
            count = (previous if isinstance(previous, int) and not isinstance(previous, bool) else 0) + 1
            results["outer_invocations"] = count
        nested = {
            "name": "reviewer",
            "model_config": nested_model,
            "instructions": "Follow the user instruction exactly.",
            "user_prompt": "nested",
            "delegation": _get(args, "delegation"),
        }
        nested_state = AgentCallbackState("nested", {})
        try:
            call_agent(nested, False, False, False, False, nested_state)
        except InvokeError as error:
            with state.lock:
                results["nested_error"] = error.message
                results["nested_error_code"] = error.code
        return "nested run refused"
    raise _HostError(f"unexpected host subagent invocation for kind {kind}")


def _number_kinds(value: Any) -> Any:
    """Each number of a tool's arguments as the kind the SDK gave the host: "integer:<digits>" (every digit, whatever its size) or "float"."""
    if isinstance(value, dict):
        return {key: _number_kinds(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_number_kinds(item) for item in value]
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return value
    return f"integer:{value}" if isinstance(value, int) else "float"


def tool_call(state: AgentCallbackState, name: str, args: Any) -> str:
    """The host tools of the agent cases, answered by name. Raises _HostError for Rust's Err(String)."""

    def push(value: Any) -> None:
        with state.lock:
            state.tool_arguments.append(value)

    if name == "__ish_host_subagent":
        return host_subagent_invocation(state, args)
    if name == "review_document":
        push(_str(_get(args, "case_id")))
        return "bundle-tool-result"
    if name == "lookup":
        key = _str(_get(args, "key"))
        push(key)
        return f"value:{key}"
    if name == "read_metrics":
        push("read_metrics")
        return "CPU: 42%"
    if name == "write_metrics":
        push("write_metrics")
        return "written"
    if name in ("metadata_a", "metadata_b"):
        value = _str(_get(args, "value"))
        with state.lock:
            state.tool_metadata_active += 1
            if state.tool_metadata_active > state.tool_metadata_max_active:
                state.tool_metadata_max_active = state.tool_metadata_active
            state.tool_metadata_arguments.append(value)
        time.sleep(0.1)
        with state.lock:
            state.tool_metadata_active = max(0, state.tool_metadata_active - 1)
        return f"metadata:{value}"
    if name == "flaky_query":
        push(_str(_get(args, "query")))
        return "Not found"
    if name == "large_output":
        push(_str(_get(args, "value")))
        return f"large-output:{'x' * 128}"
    if name in ("zip_pairs", "cartesian_pairs", "invalid_pairs"):
        pair = f"{_str(_get(args, 'left'))}/{_str(_get(args, 'right'))}"
        push(pair)
        return f"pair:{pair}"
    if name == "failing_lookup":
        push(_str(_get(args, "value")))
        with state.lock:
            state.tool_failure_id = 1
        raise _HostError("conformance tool failure")
    if name == "batch_lookup":
        items = _str(_get(args, "items"))
        push(items)
        return f"lookup:{items}"
    if name == "task" and state.kind == "host_subagent_callback":
        try:
            norm = invoke("subagent.task.normalize", {"arguments": args})
        except InvokeError as err:
            raise _HostError(err.message) from err
        sname = _str(_get(norm, "subagent_name"))
        prompt = _str(_get(norm, "prompt"))
        if sname != "reviewer":
            return f"Error: Unknown subagent '{sname}'. Available: reviewer"
        push(prompt)
        return "host-child-result"
    if name == "echo" and state.kind == "tool_number_kinds":
        push(_number_kinds(args))
        return "numbers observed"
    if name == "echo":
        value = _get(args, "value")
        rendered = value if isinstance(value, str) else _to_string(value)
        push(rendered)
        if state.kind == "sovereign_secret_masking":
            return f'password="{rendered}"'
        return f"received:{rendered}"
    _ = state.tool_flags
    raise _HostError(f"Unknown host tool '{name}'")


def call_agent(
    request: Any,
    stream: bool,
    has_policy: bool,
    has_lifecycle: bool,
    has_host_model: bool,
    state: AgentCallbackState,
) -> Any:
    """Runs one agent request through the SDK: the host tools and host subagents the request lists become handlers
    (the SDK composes the registered tools), the hooks given become the lifecycle, model and policy handlers."""
    request = json.loads(json.dumps(request))
    handlers = AgentHandlers()

    def tool_fn(name: str, args: Any) -> Any:
        try:
            return tool_call(state, name, args)
        except _HostError as error:
            raise IshError(str(error), "host_callback_failed", {}) from None

    def subagent_fn(_name: str, args: Any) -> Any:
        try:
            return host_subagent_invocation(state, args)
        except _HostError as error:
            raise IshError(str(error), "host_callback_failed", {}) from None

    tool = tool_handler(tool_fn)
    subagent = tool_handler(subagent_fn)
    try:
        if state.kind != "host_tool_unregistered":  # that case hands Rust a tool descriptor no handler serves
            python_host.host_primitives(request, handlers, tool, subagent)
    except IshError as error:
        raise InvokeError.from_error(error) from error
    if has_policy:
        handlers.policy_decision = python_host.policy_handler(lambda req: on_policy_decision(req))
    if has_lifecycle:
        handlers.lifecycle = python_host.lifecycle_handler(lambda req: on_lifecycle(state, req))
    if has_host_model:
        handlers.model = python_host.model_handler(lambda req: on_model_call(state, req))
    try:
        if stream:
            return python_host.stream_agent(request, handlers, None, lambda event: on_stream_event(state, event))
        if state.kind == "tool_metadata_batch":  # parallel-safe tools batch only where Rust lets handlers run together: the async form
            return python_host.run_agent_async(request, handlers, None)
        return python_host.run_agent(request, handlers, None)
    except IshError as error:
        failure = InvokeError.from_error(error)
        with state.lock:
            message, state.callback_failure = state.callback_failure, None
        if message is not None:
            failure.message = message
        raise failure from error


def assemble_agent_prompt(base_instructions: str, subagents: list, context_block: str | None) -> str:
    sa = [{"name": n, "description": d} for (n, d) in subagents]
    request = {"base_instructions": base_instructions, "subagents": sa, "context_projections": []}
    if context_block is not None:
        request["context_block"] = context_block  # an unset option is absent, never null
    res = invoke("prompt.assemble", request)
    return _str(_get(res, "prompt"))


_AGENT_FIELDS = (
    "max_turns",
    "timeout",
    "context_window_tokens",
    "max_unfolded_calls",
    "tool_errors",
    "max_depth",
    "pass_by_reference",
    "initial_source_data",
    "inherited_source_data",
    "max_total_tokens",
    "max_cost_usd",
    "guardrails",
    "on_budget_exceeded",
    "structured_output_schema",
    "structured_output_retries",
    "max_artifact_retries",
    "enable_circuit_breaker",
    "resolve_source_data_in_rust",
    "skip_rust_deref",
    "preset",
    "prompt_cost_per_million_tokens",
    "completion_cost_per_million_tokens",
    "cost_rate_provenance",
    "cached_prompt_cost_per_million_tokens",
    "cache_write_cost_per_million_tokens",
    "sanitize_literal_arguments",
    "known_secrets",
    "sovereign",
)


def copy_agent_fields(test_case: Any, req: dict) -> None:
    for key in _AGENT_FIELDS:
        val = _get(test_case, key)
        if val is False and key == "skip_rust_deref":
            continue
        if val is not None:
            req[key] = val
    opts = _get(test_case, "agent_options")
    if isinstance(opts, dict):
        for k, v in opts.items():
            if v is not None:
                req[k] = v


def normalize_provider_entry(provider: Any, mock_url: str) -> dict:
    obj = dict(provider) if isinstance(provider, dict) else {}
    if "name" in obj:
        name = obj.pop("name")
        obj.setdefault("model", name)
    obj["base_url"] = mock_url
    obj["api_key"] = "conformance-test-key"
    return obj


def _definition_of(data: dict, mock_url: str) -> T.SubagentDefinition:
    """One case definition as a typed `SubagentDefinition`; the mock model's address is filled in, nested children are typed the same way."""
    members = json.loads(json.dumps(data).replace("$env:ISH_CONFORMANCE_MOCK_URL", mock_url))
    children = members.pop("subagents", None)
    definition: T.SubagentDefinition = {"name": members.pop("name"), **members}
    if children is not None:
        definition["subagents"] = [_definition_of(child, mock_url) for child in children]
    return definition


def subagent_definitions_of(test_case: Any, mock_url: str) -> list[T.SubagentDefinition]:
    """The case's `subagent_definitions` (the one source of the children Rust runs itself) as typed values."""
    definitions = _get(test_case, "subagent_definitions")
    return [_definition_of(item, mock_url) for item in definitions] if isinstance(definitions, list) else []


def build_subagents_json(test_case: Any, mock_url: str) -> list:
    """The typed definitions as the request's `subagents`: the SDK's own wire form of `Agent.subagent_definitions`."""
    definitions = subagent_definitions_of(test_case, mock_url)
    return _kernel.agent_wire(Agent(subagent_definitions=definitions)).get("subagents", []) if definitions else []


def _path_step(found: Any, part: str) -> Any:
    if isinstance(found, list):
        return found[int(part)] if part.isdigit() and int(part) < len(found) else None
    if isinstance(found, dict):
        return found.get(part)
    return None


def sequence_ref(value: Any, results: dict, test_case: Any) -> Any:
    """Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
    "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable."""
    if isinstance(value, str) and value.startswith("$ref:"):
        parts = value[5:].split(".")
        found = results.get(parts[0])
        for part in parts[1:]:
            found = _path_step(found, part)
        return found
    if isinstance(value, str) and (value.startswith("$case:") or value.startswith("$env:")):
        rest = value[value.find(":") + 1:]
        slash = rest.find("/")
        name, suffix = (rest, "") if slash < 0 else (rest[:slash], rest[slash:])
        base = _str(_get(test_case, name)) if value.startswith("$case:") else env_str(name)
        return f"{base}{suffix}"
    if isinstance(value, list):
        return [sequence_ref(item, results, test_case) for item in value]
    if isinstance(value, dict):
        return {name: sequence_ref(item, results, test_case) for name, item in value.items()}
    return value


def sequence_field(value: Any, path: str) -> Any:
    found = value
    for part in path.split("."):
        if isinstance(found, (list, dict)):
            found = _path_step(found, part)
        else:
            return None
    return found


def open_sequence_fleet(spec: Any) -> Any:
    """An `open_async_fleet` step: opens an async delegation fleet whose host subagents answer `echo` ("done: <prompt>") or
    fail (`fail`); the later steps address it by its handle."""
    handlers = {}
    for name, behaviour in (_get(spec, "handlers") or {}).items():
        if behaviour == "echo":
            handlers[name] = tool_handler(lambda _name, args: f"done: {_str(_get(args, 'prompt'))}")
        else:
            def failing(_name: str, _args: Any) -> Any:
                raise RuntimeError("subagent failed")
            handlers[name] = tool_handler(failing)
    fleet = python_host.open_async_fleet({}, handlers)
    return fleet, {"handle": fleet.handle_id()}


def mark_poll(mark: str, note: dict) -> None:
    """A note in Rust's ABI trace around the tries of a `poll_seconds` step: how many there are depends on the machine's speed
    (operation_exercise.py counts them as one call)."""
    if path := os.environ.get("ISH_ABI_TRACE_FILE"):
        with open(path, "a", encoding="utf-8", newline="") as trace:
            trace.write(f"{mark}\t{json.dumps(note)}\n")


def run_operation_sequence(test_case: Any) -> Any:
    """Calls each operation_sequence step through the ABI and records its answer. `expect_error`
    true records the error message; a string records `error_contains` when the message contains
    it. `fields` records only those dotted paths; `record: false` keeps a step for later `$ref`s.
    An `open_async_fleet` step opens a fleet over host subagents (see open_sequence_fleet) and answers its handle."""
    # python_probes ports uerrors.rs (error_type) and imports this module, so it is imported here, at call time.
    from python_probes import error_type

    steps = _get(test_case, "operation_sequence")
    if not isinstance(steps, list):
        return None
    results: dict = {}
    recorded: dict = {}
    opened: list = []
    for step in steps:
        key = _str(_get(step, "key"))
        if step.get("open_async_fleet") is not None:
            fleet, answer = open_sequence_fleet(step["open_async_fleet"])
            opened.append(fleet)
            results[key] = answer
            if step.get("record") is not False:
                recorded[key] = answer
            continue
        probe = next((name for name in python_concurrency.STEPS if step.get(name) is not None), None)
        if probe is not None:
            answer = python_concurrency.STEPS[probe](step[probe])
            fields = step.get("fields")
            shown = {name: answer[name] for name in fields} if isinstance(fields, list) else answer
            results[key] = answer
            if step.get("record") is not False:
                recorded[key] = shown
            continue
        if step.get("mock_signal") is not None:
            # `mock_signal`: tells the mock that this point was reached (a scripted answer with `wait_for_signal` waits for it).
            import urllib.request

            urllib.request.urlopen(f"{os.environ['ISH_CONFORMANCE_MOCK_URL']}/__signal/{step['mock_signal']}", timeout=10).read()
            results[key] = {}
            continue
        if step.get("socket_exchange") is not None:
            # `socket_exchange`: {port, request, held}: `held` idle connections are opened first (see held_connections), then
            # the raw request is sent on a new one and the answer read until the server closes it. A `request` that is a list is its
            # parts joined (so a part can be a `$ref`); a `body`, a list of parts too, follows
            # it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
            from python_probes import held_connections, latin1, socket_exchange

            spec = sequence_ref(step["socket_exchange"], results, test_case)
            held = held_connections(int(spec.get("port") or 0), spec.get("held"))
            try:
                request = spec.get("request")
                raw = "".join(map(_str, request)) if isinstance(request, list) else _str(request)
                # `fill`: what an earlier step answered (a session id), put where the request names it.
                for name, value in (spec.get("fill") or {}).items():
                    raw = raw.replace(name, _str(value))
                if isinstance(spec.get("body"), list):
                    body = "".join(map(_str, spec["body"]))
                    raw += f"Content-Length: {len(latin1(body))}\r\n\r\n{body}"
                response = socket_exchange(int(spec.get("port") or 0), latin1(raw))
                wanted = spec.get("contains")
                answer = {"response": response} if wanted is None else {"contains": [text for text in wanted if text in response]}
            finally:
                for conn in held:
                    conn.close()
            results[key] = answer
            if step.get("record") is not False:
                recorded[key] = answer
            continue
        operation = _str(_get(step, "operation"))
        payload = sequence_ref(step.get("payload", {}), results, test_case)
        expect = step.get("expect_error")
        if expect is None or expect is False:
            expect = None
        # `poll_seconds`: an outcome that does not match the step's expectation yet (a success where an error is expected, or
        # the other way round) is tried again every 20 ms until that many seconds have passed (work Rust finishes on a thread
        # of its own, such as closing a released handle).
        deadline = time.monotonic() + float(step.get("poll_seconds") or 0)
        if step.get("poll_seconds"):
            mark_poll("~poll", {"step": key})
        while True:
            try:
                value = invoke_raw(operation, payload) if step.get("raw") is True else invoke(operation, payload)
                failed = None
            except InvokeError as error:
                failed = error
            if (failed is None) == (expect is None) or time.monotonic() >= deadline:
                break
            time.sleep(0.02)
        if step.get("poll_seconds"):
            mark_poll("~polled", {"answered": (failed is None) == (expect is None), "step": key})
        if failed is None and expect is not None:
            raise InvokeError(f"{key}: {operation} succeeded but an error was expected")
        if failed is not None and expect is None:
            raise failed
        if failed is not None:
            if isinstance(expect, str) and expect in failed.message:
                shown = {"error_contains": expect}
            else:
                shown = {"error": failed.message}
            shown["code"] = failed.code
            shown["error_type"] = error_type(failed.code)
            # `fields` of a failed step names members of the error's details, as `details.<path>`.
            for name in step.get("fields") or []:
                found = sequence_field({"details": failed.details}, name)
                if found is not None:
                    shown[name] = found
            value = shown
        if step.get("record") is not False:
            fields = step.get("fields")
            if isinstance(fields, list) and expect is None:
                shown = {name: found for name in fields if isinstance(name, str) and (found := sequence_field(value, name)) is not None}
            else:
                shown = value
            recorded[key] = shown
        results[key] = value
    for fleet in opened:
        fleet.close()
    return recorded
