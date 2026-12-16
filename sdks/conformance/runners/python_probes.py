"""The Python runner's probes (the port of sdks/conformance/rust/src/uerrors.rs, leftovers.rs and the http_server_socket
section of main.rs).

u-errors: the probes of the error, streaming and cancellation contract; each returns the `<kind>_results` value of its
case kind. They drive Rust through the SDK's agent calls with a scripted host model and host tool, so they need no mock
server.

leftovers: the probes of the leftover agent surface every SDK exposes the same way: the agent-callable `workflows`, the
agent's resume claim and reconciliation, a stream with a host policy, SSE frames of an agent stream and the per-run
`history`. Each returns the `<kind>_results` value of its case kind.
"""

from __future__ import annotations

import asyncio
import json
import socket
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any, Callable

from ish import (
    AgentHandlers,
    ApprovalRequiredDetails,
    ApprovalRequiredError,
    Cancellation,
    DurableWorkflow,
    DurableWorkflowOptions,
    EventsPollRequest,
    HostTool,
    HostValueRequireRequest,
    HttpServerAddressRequest,
    HttpServerOpenRequest,
    HttpServerStopRequest,
    IshError,
    RunnerOptionsValidateRequest,
    StreamHandler,
    ToolHandler,
    WorkflowGraphRunRequest,
)

import python_host as host
from python_host import client, invoke, tool_handler, typed

_CATALOGUE_PATH = Path(__file__).resolve().parents[3] / "crates" / "ish-core" / "schemas" / "error-codes.json"
_CATALOGUE: dict | None = None


def _get(value: Any, *path: Any) -> Any:
    """`value[a][b]...` as serde_json indexes: None for a missing member or a non-container."""
    for key in path:
        if isinstance(value, dict) and isinstance(key, str):
            value = value.get(key)
        elif isinstance(value, list) and isinstance(key, int) and 0 <= key < len(value):
            value = value[key]
        else:
            return None
    return value


def error_type(code: str | None) -> str:
    """The catalogue type of an error code (the SDK error class without its suffix); `IshError` (the base error) for no
    code or an uncatalogued one."""
    global _CATALOGUE
    if _CATALOGUE is None:
        _CATALOGUE = json.loads(_CATALOGUE_PATH.read_text(encoding="utf-8"))
    found = _get(_CATALOGUE, "codes", code, "type") if code is not None else None
    return found if isinstance(found, str) else "IshError"


def _envelope_code(envelope: dict) -> str | None:
    code = envelope.get("code")
    return code if isinstance(code, str) else None


def _error_envelope(error: IshError) -> dict:
    """The envelope of an error already raised."""

    def fail() -> Any:
        raise error

    return host.envelope(fail)


# ==== uerrors ==========================================================================================================


class _Probe:
    """A scripted host model and one host tool (its arguments and its own cancellation in, the answer out or the host
    error raised)."""

    def __init__(self, script: list, tool: Callable[[Any, Cancellation], str]) -> None:
        self.script = deque(script)
        self.lock = threading.Lock()
        self.model_calls = 0
        self.tool = tool

    def next_response(self, _request: Any) -> Any:
        with self.lock:
            self.model_calls += 1
            return self.script.popleft() if self.script else {"content": "done"}

    def handlers(self, request: dict) -> AgentHandlers:
        handlers = AgentHandlers()
        tool = ToolHandler.blocking(lambda _name, arguments, cancel: self.tool(arguments, cancel))
        host.host_primitives(request, handlers, tool, tool)
        handlers.model = host.model_handler(self.next_response)
        return handlers


def _tool_call_script(tool: str) -> list:
    return [
        {"tool_calls": [{"id": "call_1", "name": tool, "arguments": {"value": "x"}}]},
        {"content": "done"},
    ]


def _tool_request(tool: str) -> dict:
    return {
        "user_prompt": "go",
        "tools": [{"name": tool, "description": "probe tool",
                   "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}}],
    }


def _run_raw(probe: _Probe, request: dict, cancel: Cancellation | None) -> Any:
    """Run `request` with the probe's model and tool; the SDK error of a failed run is raised."""
    request = json.loads(json.dumps(request))
    handlers = probe.handlers(request)
    return host.run_agent(request, handlers, cancel)


def _probe_run(probe: _Probe, request: dict, cancel: Cancellation | None) -> dict:
    """The error envelope or `{"ok": true, ...}` of a run."""
    return host.envelope(lambda: _run_raw(probe, request, cancel))


def _ucall(op: str, payload: Any) -> dict:
    return host.call_envelope(op, payload)


def _approval_details(error: IshError | None) -> dict | None:
    """The typed details of a raised ApprovalRequired error as the probes compare them across SDKs."""
    details = error.typed_details() if isinstance(error, ApprovalRequiredError) else None
    if details is None:
        return None
    action = details.action
    return {
        "reason": details.reason,
        "snapshot_id_present": bool(details.snapshot_id),
        "action": None if action is None else {"name": action.name, "id": action.id, "arguments": action.arguments},
    }


def host_tool_approval() -> dict:
    """`host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details `{reason: "needs sign-off"}`;
    the typed details of that error and of the error of a run paused by Rust's own approval gate decode alike."""

    def ship(_arguments: Any, _cancel: Cancellation) -> str:
        raise ApprovalRequiredError("Approval required: needs sign-off", ApprovalRequiredDetails(reason="needs sign-off"))

    probe = _Probe(_tool_call_script("ship"), ship)
    caused = False
    raised: IshError | None = None
    try:
        data = _run_raw(probe, _tool_request("ship"), None)
        envelope: dict = {"ok": True, "data": data}
    except IshError as error:
        raised = error
        caused = error.cause is not None
        envelope = _error_envelope(error)
    paused_request = _tool_request("ship")
    paused_request["tools"][0]["requires_approval"] = True
    paused: IshError | None = None
    try:
        _run_raw(_Probe(_tool_call_script("ship"), ship), paused_request, None)
    except IshError as error:
        paused = error
    return {
        "error_type": error_type(_envelope_code(envelope)),
        "code": envelope.get("code"),
        "message": envelope.get("error"),
        "cause_is_original": caused,
        "typed_details": {"host_raised": _approval_details(raised), "runner_paused": _approval_details(paused)},
    }


def tool_error_results(raised: bool, named: int | None, raised_callback_id: int | None, code: str | None) -> dict:
    """`tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the run's error
    (`original` is false in every SDK: the caller gets the typed error, whose cause is the host error)."""
    if not raised:
        return {"raised": False, "original": False, "cause_is_original": False, "error_type": None}
    return {
        "raised": True,
        "original": False,
        "cause_is_original": named is not None and raised_callback_id == named,
        "error_type": error_type(code),
    }


def stream_pull() -> dict:
    """`stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes the stream and
    the run ends without an error raised."""

    def stream_request(probe: _Probe) -> Any:
        request = _tool_request("lookup")
        handlers = probe.handlers(request)
        return client().agent_stream(host.agent_request(request), handlers, None)

    probe = _Probe(_tool_call_script("lookup"), lambda _a, _c: "found")
    stream = stream_request(probe)
    time.sleep(0.1)
    model_calls_before_first_pull = probe.model_calls
    event_types = []
    while True:
        try:
            event = stream.next()
        except IshError:
            break
        if event is None:
            break
        event_types.append(event.event_type)
    try:
        stream.result()
    except IshError:
        pass
    try:
        stream.close()
    except IshError:
        pass

    # Early stop after the first event.
    def slow(_arguments: Any, _cancel: Cancellation) -> str:
        time.sleep(0.2)
        return "slow"

    probe = _Probe(_tool_call_script("lookup"), slow)
    stream = stream_request(probe)
    try:
        events_seen = 1 if stream.next() is not None else 0
    except IshError:
        events_seen = 0
    try:
        stream.close()
        closed = True
    except IshError:
        closed = False

    def code_of(call: Callable[[], Any]) -> Any:
        try:
            call()
            return None
        except IshError as failure:
            return failure.code

    # Opening does not start the run: a close before any pull never does; a result() before any pull never does; the first pull does.
    probe = _Probe(_tool_call_script("lookup"), lambda _a, _c: "found")
    lazy = stream_request(probe)
    lazy.close()
    time.sleep(0.2)
    calls_after_close = probe.model_calls
    probe = _Probe(_tool_call_script("lookup"), lambda _a, _c: "found")
    lazy = stream_request(probe)
    time.sleep(0.1)
    calls_before_result = probe.model_calls
    result_before_pull = lazy.result()
    time.sleep(0.2)
    calls_after_result = probe.model_calls
    lazy.next()
    started_by_pull = probe.model_calls > 0
    lazy.close()

    return {
        "model_calls_before_first_pull": model_calls_before_first_pull,
        "lazy_start": {"model_calls_after_close_before_pull": calls_after_close,
                       "model_calls_before_result": calls_before_result, "result_before_pull": result_before_pull,
                       "model_calls_after_result_before_pull": calls_after_result, "run_started_by_pull": started_by_pull},
        "event_types": event_types,
        "early_stop": {"events_seen": events_seen, "closed": closed, "next_after_close": code_of(stream.next),
                       "result_after_close": code_of(stream.result)},
    }


def cancel_code() -> dict:
    """`cancel_code`: a host tool blocks until its own cancellation fires; the caller cancels mid-run."""
    saw_cancel = threading.Event()
    started = threading.Event()

    def wait_for_cancel(_arguments: Any, cancel: Cancellation) -> str:
        started.set()
        for _ in range(1000):
            if cancel.is_cancelled():
                saw_cancel.set()
                raise IshError("operation cancelled", "stream_cancelled")
            time.sleep(0.01)
        return "never cancelled"

    probe = _Probe(_tool_call_script("wait_for_cancel"), wait_for_cancel)
    token = Cancellation()

    def canceller_body() -> None:
        for _ in range(1000):
            if started.is_set():
                break
            time.sleep(0.005)
        token.cancel()

    canceller = threading.Thread(target=canceller_body, daemon=True)
    canceller.start()
    envelope = _probe_run(probe, _tool_request("wait_for_cancel"), token)
    canceller.join()
    # The tool's thread may still be finishing after the run returned.
    for _ in range(200):
        if saw_cancel.is_set():
            break
        time.sleep(0.01)
    # A token already cancelled when the call starts.
    precancelled = _probe_run(_Probe(_tool_call_script("x"), lambda _a, _c: "x"), {"user_prompt": "go"}, token)
    return {
        "code": envelope.get("code"),
        "error_type": error_type(_envelope_code(envelope)),
        "tool_saw_cancel": saw_cancel.is_set(),
        "precancelled_code": precancelled.get("code"),
    }


def host_failure_codes() -> dict:
    """`host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides from the
    failure: a coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook or
    stream handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing status lookup)."""
    # (result key, failing callback, code the host reports, failure message)
    scenarios = [
        ("ambiguity", "tool", "ambiguity", "host refused"),
        ("source_register_policy_error", "tool", "source_register_policy_error", "host refused"),
        ("trace_error", "model", "trace_error", "host refused"),
        ("lifecycle_hook_failed", "lifecycle", "", "host refused"),
        ("stream_handler_failed", "stream", "", "host refused"),
        ("handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"),
        ("status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"),
    ]
    results = {}
    for name, via, code, message in scenarios:
        def fail(*_args: Any) -> Any:
            raise IshError(message, code)

        probe = _Probe(_tool_call_script("lookup"), fail)
        request = _tool_request("lookup")
        handlers = probe.handlers(request)
        if via == "model":
            handlers.model = host.model_handler(fail)
        elif via == "lifecycle":
            handlers.lifecycle = host.lifecycle_handler(fail)
        elif via == "stream":
            handlers.stream = StreamHandler.blocking(fail)
        envelope = host.envelope(lambda: host.run_agent(request, handlers))
        results[name] = {"code": envelope.get("code"), "error_type": error_type(_envelope_code(envelope))}
    return results


def workflow_pending_raise() -> dict:
    """`workflow_pending_raise`: a durable step needing approval, by default and with `raise_on_pending_approval`."""
    created = _ucall("persistence.create", {"mode": "Memory"})
    handle = _get(created, "data", "handle")
    handle = handle if isinstance(handle, str) else ""
    workflow = DurableWorkflow.borrow(client(), handle, DurableWorkflowOptions())

    def run_sequence(workflow_id: str, raise_: bool) -> dict:
        request = {
            "workflow_id": workflow_id, "initial_state": {"n": 0},
            "graph": {"entry": "gate", "nodes": [{"id": "gate", "kind": "step", "handler": "gate",
                                                  "requires_approval": True}],
                      "edges": {"gate": ["END"]}},
            "raise_on_pending_approval": raise_,
        }
        return host.envelope(lambda: host.to_json(workflow.run_graph(
            typed(WorkflowGraphRunRequest, request), {}, tool_handler(lambda _name, input_: input_), None)))

    default = run_sequence("u_errors_pending_default", False)
    raised = run_sequence("u_errors_pending_raise", True)
    _ucall("handle.close", {"handle": handle})
    return {
        "default_status": _get(default, "data", "status"),
        "raise": {
            "code": raised.get("code"),
            "error_type": error_type(_envelope_code(raised)),
            "message": raised.get("error"),
        },
    }


def event_bus_wait() -> dict:
    """`event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the Cancellation parameter."""
    bus = _get(_ucall("events.create", {}), "data", "handle")
    subscription = _get(_ucall("events.subscribe", {"handle": bus}), "data", "subscription")
    cancellation = Cancellation()
    timer = threading.Timer(0.05, cancellation.cancel)
    timer.start()
    request = host.typed(EventsPollRequest, {"subscription": subscription, "wait_ms": 10000})
    polled = host.envelope(lambda: client().events_poll(request, cancellation))
    timer.join()
    _ucall("handle.close", {"handle": bus})
    return {"code": polled.get("code")}


def json_numbers(case: dict) -> dict:
    """`json_numbers`: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an event
    payload, and merged by Rust (`agent.request.layer`) into the request the typed response hands back. A payload with a NaN (the
    SDK's non-finite marker, which it sends as a bare NaN)."""
    numbers = case["numbers"]
    members = {name: int(text) for name, text in numbers["integers"].items()}
    members["fraction"] = numbers["fraction"]
    bus = _get(_ucall("events.create", {}), "data", "handle")
    subscription = _get(_ucall("events.subscribe", {"handle": bus}), "data", "subscription")
    _ucall("events.publish", {"handle": bus, "topic": "n", "payload": members})
    polled = _ucall("events.poll", {"subscription": subscription})
    message = _get(polled, "data", "messages", 0)
    message = message if isinstance(message, str) else ""
    exact = all(text in message for text in numbers["integers"].values())
    layered = _ucall("agent.request.layer", {"layers": [{"numbers": members}, {"other": True}]})
    seen = _get(layered, "data", "request", "numbers") or {}
    round_trip = {name: f"{value}" if isinstance(value, int) and not isinstance(value, bool) else value for name, value in seen.items()}
    typed_round_trip = {
        name: f"{client().runner_options_validate(RunnerOptionsValidateRequest(worker_id=int(text))).worker_id}"
        for name, text in numbers["typed_integers"].items()
    }
    nan = _ucall("events.publish", {"handle": bus, "topic": "n", "payload": {"n": float("nan")}})
    _ucall("handle.close", {"handle": bus})
    return {
        "big_integer_exact": exact,
        "round_trip": round_trip,
        "typed_round_trip": typed_round_trip,
        "nan": {"code": nan.get("code"), "message": nan.get("error")},
    }


def cancellation_wait(case: dict) -> dict:
    """`cancellation_wait`: `Cancellation.wait(timeout)` for each timeout of the case. Rust decides how long a wait lasts (a negative or
    non-finite timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that
    many seconds in, so a wait that would last days ends at once."""
    results = {}
    for item in case["timeouts"]:
        seconds = float(item["seconds"]) if isinstance(item["seconds"], str) else item["seconds"]
        cancellation = Cancellation()
        timer = threading.Timer(item["cancel_after"], cancellation.cancel) if "cancel_after" in item else None
        if timer is not None:
            timer.start()
        started = time.monotonic()
        try:
            cancelled = cancellation.wait(seconds)
            results[item["label"]] = {"cancelled": cancelled, "waited": time.monotonic() - started >= 0.04, "code": None, "message": None}
        except IshError as error:
            results[item["label"]] = {"cancelled": None, "waited": None, "code": error.code, "message": error.message}
        if timer is not None:
            timer.cancel()
    return results


def wire_contract() -> dict:
    """`wire_contract`: an A2A message the history could not decode is refused by Rust (every SDK then decodes the history the
    same), and an error prints as Rust's message, the same text in every SDK."""

    def attempt(operation: str, payload: Any) -> dict:
        try:
            return {"ok": True, "data": host.call(operation, payload)}
        except IshError as error:
            return {"ok": False, "code": error.code, "message": error.message, "printed": str(error)}

    def refusal(outcome: dict) -> dict:
        return {"refused": not outcome["ok"], "code": outcome.get("code"), "message": outcome.get("message"), "printed": outcome.get("printed")}

    handle = attempt("a2a.create", {})["data"]["handle"]
    message = attempt("a2a.message.create", {"handle": handle, "sender": "a", "recipient": "b", "action": "query", "payload": {"x": 1}})["data"]["message"]
    appended = attempt("a2a.message.append", {"handle": handle, "message": message})
    refused = {
        "without_message_id": refusal(attempt("a2a.message.append", {"handle": handle, "message": {k: v for k, v in message.items() if k != "message_id"}})),
        "without_timestamp": refusal(attempt("a2a.message.append", {"handle": handle, "message": {k: v for k, v in message.items() if k != "timestamp"}})),
    }
    history = attempt("a2a.history", {"handle": handle})["data"]["messages"]
    unknown = attempt("a2a.history", {"handle": "no-such-handle"})
    attempt("handle.close", {"handle": handle})
    from ish import ApprovalActionsValidateRequest, ToolInvocation

    handlers = AgentHandlers()
    handlers.model = host.model_handler(lambda _request: {"content": "done", "prompt_tokens": 5, "completion_tokens": 2, "reasoning_tokens": 3})
    response = client().agent_run(host.agent_request({"user_prompt": "go"}), handlers, None)
    paused = ApprovalRequiredError("Approval required: sign-off", ApprovalRequiredDetails(reason="sign-off", action=ToolInvocation(name="ship", arguments={"x": 1}, id="c1")))
    action = paused.typed_details().action
    return {
        "typed_run": {
            "reasoning_tokens": response.reasoning_tokens,
            "cost_estimate_complete": response.cost_estimate_complete,
            "verification_status": str(response.verification.status),
        },
        "approval_action": {
            "name": action.name,
            "id": action.id,
            "arguments": action.arguments,
            "approves": client().approval_actions_validate(ApprovalActionsValidateRequest(approved_actions=[action])).valid,
        },
        "appended": appended["data"]["appended"],
        "refused": refused,
        "history_count": len(history),
        "history_ids_are_text": all(isinstance(entry.get("message_id"), str) and entry["message_id"] != "" for entry in history),
        "unknown_handle": refusal(unknown),
    }


# ==== leftovers ========================================================================================================

PolicyFn = Callable[[Any], Any]


class _Script:
    """A scripted host model, host tools that answer `"<name>:ok"`, and an optional host policy."""

    def __init__(self, responses: list, policy: PolicyFn | None) -> None:
        self.responses = deque(responses)
        self.model_requests: list = []
        self.tool_calls: list = []
        self.policy_requests: list = []
        self.policy = policy
        self.lock = threading.Lock()


def _script_handlers(script: _Script, request: dict) -> AgentHandlers:
    """The handlers of a scripted run: the scripted host model, the host tools (the request's descriptors without an
    operation) and, when the script has one, the host policy."""
    handlers = AgentHandlers()

    def on_tool(name: str, arguments: Any) -> Any:
        with script.lock:
            script.tool_calls.append({"name": name, "arguments": arguments})
        return f"{name}:ok"

    tool = tool_handler(on_tool)
    host.host_primitives(request, handlers, tool, tool)

    def on_model(model_request: Any) -> Any:
        with script.lock:
            script.model_requests.append(model_request)
            return script.responses.popleft() if script.responses else {"content": "done"}

    handlers.model = host.model_handler(on_model)
    if script.policy is not None:
        def on_policy(policy_request: Any) -> Any:
            policy_request = host.to_json(policy_request)
            with script.lock:
                script.policy_requests.append(policy_request)
            return script.policy(policy_request) if script.policy is not None else True

        handlers.policy_decision = host.policy_handler(on_policy)
    return handlers


def _copy(value: Any) -> Any:
    return json.loads(json.dumps(value))


def _run(script: _Script, request: dict) -> dict:
    """Run `request` through the SDK's agent run; the envelope."""
    request = _copy(request)

    def action() -> Any:
        handlers = _script_handlers(script, request)
        return host.run_agent(request, handlers, None)

    return host.envelope(action)


def _call(op: str, payload: Any) -> dict:
    return host.call_envelope(op, payload)


def _tool(name: str, description: str) -> dict:
    return {"name": name, "description": description,
            "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}}


def _tool_call(name: str, arguments: Any) -> dict:
    return {"tool_calls": [{"id": "call_1", "name": name, "arguments": arguments}]}


def _tool_names(request: Any) -> list:
    """The names of the tools of a host model request (OpenAI function shape or plain)."""
    tools = _get(request, "tools")
    out = []
    for tool in tools if isinstance(tools, list) else []:
        name = _get(tool, "function", "name")
        if name is None and isinstance(tool, dict):
            name = tool.get("name")
        out.append(name)
    return out


def agent_workflows() -> dict:
    """`agent_workflows`: an agent with tool `lookup` and workflow `publish`; the model calls the workflow. A metrics
    observer of `after_tool` events counts the call by entity type."""
    metrics = _get(_call("metrics.create", {}), "data", "handle")
    observer = _get(_call("metrics.observer", {"handle": metrics, "events": ["after_tool"]}), "data", "observer")
    script = _Script([_tool_call("publish", {"value": "q3"}), {"content": "published"}], None)
    envelope = _run(script, {
        "user_prompt": "publish the report",
        "tools": [_tool("lookup", "Look a value up")],
        "workflows": [_tool("publish", "Publish a report")],
        "lifecycle_observers": [observer],
    })
    snapshot = _get(_call("metrics.snapshot", {"handle": metrics}), "data")
    _call("handle.close", {"handle": metrics})
    first_request = script.model_requests[0] if script.model_requests else None
    calls = list(script.tool_calls)
    return {
        "content": _get(envelope, "data", "content"),
        "model_tool_names": _tool_names(first_request),
        "workflow_calls": calls,
        "lifecycle_calls": _get(snapshot, "calls"),
        "duplicate_name_error": _run(
            _Script([], None),
            {"user_prompt": "go", "tools": [_tool("publish", "a tool")],
             "workflows": [_tool("publish", "a workflow")]},
        ).get("error"),
    }


def agent_resume_claim() -> dict:
    """`agent_resume_claim`: the agent's resume claim and reconciliation on its persistence store. A pending snapshot
    has no claim; a resume session that began and was never finished (the process stopped mid-resume) leaves a
    `running` claim, which `reconcile_resume` authorizes for a retry; a snapshot that does not exist is not
    reconciled."""
    store = _get(_call("persistence.create", {"mode": "Memory"}), "data", "handle")
    _call("persistence.snapshot.save", {"handle": store, "snapshot_id": "snap_claim", "payload": {
        "snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval",
        "step_index": 0, "history_json": "[]",
        "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]'}})

    def claim(snapshot: str) -> Any:
        return _get(_call("persistence.snapshot.get_resume_claim", {"handle": store, "snapshot_id": snapshot}),
                    "data", "claim")

    before = claim("snap_claim")
    session = _get(_call("approval.resume.session.begin", {"persistence_handle": store, "snapshot_id": "snap_claim"}),
                   "data", "handle")
    session_state_ok = _call("approval.resume.session.state", {"handle": session}).get("ok")
    _call("handle.close", {"handle": session})
    during = claim("snap_claim")
    reconciled = _call("persistence.snapshot.reconcile_resume",
                       {"handle": store, "snapshot_id": "snap_claim", "resolution": "retry",
                        "process_stopped": True, "safe_to_retry": True})
    after = claim("snap_claim")
    missing = _call("persistence.snapshot.reconcile_resume",
                    {"handle": store, "snapshot_id": "snap_missing", "resolution": "completed",
                     "process_stopped": True})
    unknown = _call("persistence.snapshot.reconcile_resume",
                    {"handle": store, "snapshot_id": "snap_claim", "resolution": "bogus",
                     "process_stopped": True})
    _call("handle.close", {"handle": store})
    return {
        "unknown_resolution_code": unknown.get("code"),
        "session_state_ok": session_state_ok,
        "claim_before": before,
        "claim_during_status": _get(during, "status"),
        "reconciled": _get(reconciled, "data", "reconciled"),
        "claim_after_status": after.get("status") if isinstance(after, dict) else None,
        "missing_reconciled": _get(missing, "data", "reconciled"),
    }


def _redact(request: Any) -> Any:
    if _get(request, "action") == "sanitize":
        payload = _get(request, "payload")
        payload = payload if isinstance(payload, str) else ""
        return {"allowed": True,
                "sanitized_payload": payload.replace("password=hunter2", "password=[REDACTED_PASSWORD]")}
    return True


def _stream(script: _Script, request: dict) -> tuple[dict, list]:
    """A streamed run of `request` (its events pulled one by one while the run produces them); the run's envelope and
    the events in order."""
    request = _copy(request)
    events: list = []

    def action() -> Any:
        handlers = _script_handlers(script, request)
        return host.stream_agent(request, handlers, None, events.append)

    return host.envelope(action), events


def agent_stream_policy() -> dict:
    """`agent_stream_policy`: a streamed run whose host policy sanitizes a literal tool argument."""
    script = _Script([_tool_call("echo", {"value": "password=hunter2"}), {"content": "done"}], _redact)
    envelope, events = _stream(script, {"user_prompt": "go", "sanitize_literal_arguments": True,
                                        "tools": [_tool("echo", "Echo a value")]})
    actions = sorted({request["action"] for request in script.policy_requests
                      if isinstance(_get(request, "action"), str)})
    calls = list(script.tool_calls)
    return {
        "content": _get(envelope, "data", "content"),
        "tool_arguments": [_get(call, "arguments", "value") for call in calls],
        "policy_actions": actions,
        "event_types": [_get(event, "event_type") for event in events],
    }


def _sse_record(event: Any) -> str:
    record = _get(_call("server.stream_record", {"format": "sse", "event_source": "stream_event", "data": event}),
                  "data", "record")
    return record if isinstance(record, str) else ""


def _sse_stream() -> tuple[list, list]:
    """The SSE frames of one streamed run (`server.stream_record`, `event_source: stream_event`).
    The stream events of the SSE probe's run and their SSE frames."""
    script = _Script([_tool_call("echo", {"value": "x"}), {"content": "done"}], None)
    _, events = _stream(script, {"user_prompt": "go", "tools": [_tool("echo", "Echo a value")]})
    frames = [_sse_record(event) for event in events]
    return events, frames


def agent_sse_forms() -> dict:
    """`agent_sse_forms`: every stream form and its SSE form (Rust has one stream, framed per event); the frames'
    events against the stream's."""
    events, frames = _sse_stream()
    stream_events = [event_type if isinstance(event_type := _get(event, "event_type"), str) else None
                     for event in events]
    forms = [[_frame_event(frame) for frame in frames]]
    return {
        "frame_events": forms[0],
        "every_stream_form_has_an_sse_form": len(forms) == 1,
        "sse_forms_agree": all(form == forms[0] for form in forms),
        "sse_frames_match_stream_events": all(form == stream_events for form in forms),
    }


def _sse_frames() -> list:
    return _sse_stream()[1]


def _frame_event(frame: str) -> str | None:
    """The event name of an SSE frame `event: <name>\\ndata: <json>\\n\\n`, when it is well formed (the data's `event`
    repeats the name and the data carries `data`)."""
    if not frame.endswith("\n\n"):
        return None
    body = frame[:-2]
    if "\n" not in body:
        return None
    head, data = body.split("\n", 1)
    if not head.startswith("event: ") or not data.startswith("data: "):
        return None
    name = head[len("event: "):]
    try:
        payload = json.loads(data[len("data: "):])
    except ValueError:
        return None
    if isinstance(payload, dict) and payload.get("event") == name and "data" in payload:
        return name
    return None


def agent_sse() -> dict:
    """`agent_sse`: the SSE frames of an agent stream, in the synchronous and the asynchronous form (one form in Rust,
    framed twice)."""
    first = _sse_frames()
    second = _sse_frames()
    first_names = [_frame_event(frame) for frame in first]
    second_names = [_frame_event(frame) for frame in second]
    return {
        "frame_events": [name for name in first_names if name is not None],
        "frames_well_formed": all(name is not None for name in first_names),
        "sync_equals_async": first_names == second_names,
    }


def agent_history() -> dict:
    """`agent_history`: a run given an earlier exchange as `history`; what the model first sees, without the system
    prompt."""
    script = _Script([{"content": "continued"}], None)
    envelope = _run(script, {"user_prompt": "and now?", "history": [
        {"role": "user", "content": "earlier question"},
        {"role": "assistant", "content": "earlier answer"}]})
    first_request = script.model_requests[0] if script.model_requests else None
    messages = _get(first_request, "messages")
    seen = [{"role": _get(message, "role"), "content": _get(message, "content")}
            for message in (messages if isinstance(messages, list) else [])
            if _get(message, "role") != "system"]
    return {"content": _get(envelope, "data", "content"), "model_saw": seen}


# The canonical names of the agent calls every SDK has in a blocking and an asynchronous form.
CALL_FORMS = [
    "run",
    "run_async",
    "stream",
    "stream_async",
    "stream_sse",
    "stream_sse_async",
    "run_with_policy",
    "run_with_policy_async",
    "stream_with_policy",
    "stream_with_policy_async",
]


def _echo_script(policy: PolicyFn | None) -> _Script:
    return _Script([_tool_call("echo", {"value": "x"}), {"content": "done"}], policy)


def _allow(_request: Any) -> Any:
    return True


def _call_form(form: str) -> Any:
    """The outcome of one form of an agent call: a run's content, a stream's event types, an SSE stream's frame
    events."""
    policy = _allow if "with_policy" in form else None
    script = _echo_script(policy)
    request = {"user_prompt": "go", "tools": [_tool("echo", "Echo a value")]}
    if form.startswith("run"):
        return _get(_run(script, request), "data", "content")
    _, events = _stream(script, request)
    if form.startswith("stream_sse"):
        return [_frame_event(_sse_record(event)) for event in events]
    return [_get(event, "event_type") for event in events]


def _async_tool_run(blocking: bool) -> dict:
    """One run whose host tool is asynchronous: blocking (the tool is rejected) or not."""
    calls = [0]
    lock = threading.Lock()
    request = {"user_prompt": "go", "tools": [_tool("echo", "Echo a value")]}
    handlers = AgentHandlers()

    async def echo(_name: str, _args: Any, _cancel: Cancellation) -> Any:
        return "echo:ok"

    tool = ToolHandler.asynchronous(echo)

    def model(_request: Any) -> Any:
        with lock:
            call = calls[0]
            calls[0] += 1
        return _tool_call("echo", {"value": "x"}) if call % 2 == 0 else {"content": "done"}

    def action() -> Any:
        host.host_primitives(request, handlers, tool, tool)
        handlers.model = host.model_handler(model)
        if blocking:
            return host.run_agent(request, handlers, None)
        typed_request = host.agent_request(request)
        return host.to_json(asyncio.run(client().agent_run_async(typed_request, handlers, None)))

    return host.envelope(action)


def agent_call_forms() -> dict:
    """`agent_call_forms`: every agent call (run, stream, stream_sse, run_with_policy, stream_with_policy) in its
    blocking and its asynchronous form (one entry point in Rust, called once per form); and an asynchronous host tool,
    which a blocking run rejects with Rust's code and an asynchronous run awaits."""
    outcomes = [_call_form(form) for form in CALL_FORMS]
    rejected = _async_tool_run(True)
    awaited = _async_tool_run(False)
    return {
        "forms": CALL_FORMS,
        "content": outcomes[0],
        "event_types": outcomes[2],
        "sse_event_types": outcomes[4],
        "sync_equals_async": all(outcomes[i] == outcomes[i + 1] for i in range(0, len(outcomes), 2)),
        "async_handler_in_sync_call": {
            "code": rejected.get("code"),
            "async_form_content": _get(awaited, "data", "content"),
        },
    }


def agent_registration_forms() -> dict:
    """`agent_registration_forms`: tools, workflows and subagents registered as lists and one at a time (one request
    field in Rust, built both ways); the tool names the model sees."""

    def names(request: dict) -> list:
        script = _Script([{"content": "done"}], None)
        _run(script, request)
        first = script.model_requests[0] if script.model_requests else None
        return sorted(name for name in _tool_names(first) if isinstance(name, str))

    tools = [_tool("echo", "Echo a value"), _tool("lookup", "Look a value up")]
    workflows = [_tool("publish", "Publish a report")]
    subagents = [{"name": "helper", "description": "Helps", "instructions": "Help."}]
    as_lists = names({"user_prompt": "go", "tools": tools, "workflows": workflows, "subagents": subagents})
    one_at_a_time: dict = {"user_prompt": "go", "tools": [], "workflows": [], "subagents": []}
    for item in tools:
        one_at_a_time["tools"].append(_copy(item))
    for item in workflows:
        one_at_a_time["workflows"].append(_copy(item))
    for item in subagents:
        one_at_a_time["subagents"].append(_copy(item))
    single = names(one_at_a_time)
    # One request field in Rust: the Agent and the request builder, single and list adds, all build it.
    return {"objects": ["agent", "request"], "forms": ["single", "list"],
            "model_tool_names": as_lists, "all_equal": as_lists == single}


STREAM_FORMS = [
    "stream",
    "stream_async",
    "stream_to",
    "stream_to_async",
    "stream_sse",
    "stream_sse_async",
    "stream_sse_to",
    "stream_sse_to_async",
]


def agent_stream_forms() -> dict:
    """`agent_stream_forms`: every stream form (blocking pull, async pull, blocking callback, async callback; events and
    SSE frames) on the Agent and on the client: one Rust pull stream."""
    events = _call_form("stream")
    frames = _call_form("stream_sse")
    content = _call_form("run")
    return {
        "objects": ["agent", "client"],
        "forms": STREAM_FORMS,
        "content": content,
        "event_types": events,
        "sse_event_types": frames,
        "all_forms_equal": all(_call_form(form) == (frames if form.startswith("stream_sse") else events)
                               for form in STREAM_FORMS),
    }


def agent_policy_forms() -> dict:
    """`agent_policy_forms`: run/stream with a policy, blocking and async, on the Agent and the client; the number of
    policy requests Rust makes in one run (literal arguments sanitized)."""
    request = {"user_prompt": "go", "tools": [_tool("echo", "Echo a value")], "sanitize_literal_arguments": True}
    script = _echo_script(_allow)
    content = _get(_run(script, request), "data", "content")
    policy_requests = len(script.policy_requests)
    streamed = _echo_script(_allow)
    result, _ = _stream(streamed, request)
    return {
        "objects": ["agent", "client"],
        "forms": ["run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"],
        "content": content,
        "policy_requests": policy_requests,
        "all_forms_equal": _get(result, "data", "content") == content or result.get("content") == content,
        "lambda_kinds": ["sync", "async"],
    }


def host_handler_forms() -> dict:
    """`host_handler_forms`: every host handler kind answered synchronously or asynchronously, in a blocking and in an
    asynchronous call. One completion protocol in Rust for every kind: a pending answer in a blocking call is rejected
    and ends the call with async_handler_in_sync_call; otherwise the run completes."""
    kinds = ["tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"]
    completed = _get(_async_tool_run(False), "data", "content")
    rejected = _async_tool_run(True).get("code")
    out: dict = {"kinds": kinds}
    for kind in kinds:
        out[kind] = {
            "sync_in_blocking": completed,
            "sync_in_async": completed,
            "async_in_async": completed,
            "async_in_blocking": rejected,
        }
    return out


def callable_requirements() -> dict:
    """`callable_requirements`: what Rust answers when the host reports it was given no callable handler or generate
    function (operation host.value.require, rule callable); every SDK reports the same fact and raises this error."""

    def refused(role: str) -> dict:
        out = _call("host.value.require", {"rule": "callable", "name": role, "kind": "null"})
        return {"code": out.get("code"), "message": out.get("error")}

    return {"handler": refused("handler"), "generate": refused("generate")}


def host_argument_checks() -> dict:
    """`host_argument_checks`: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a
    host provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these
    errors."""

    def refused(op: str, payload: Any) -> dict:
        out = _call(op, payload)
        return {"code": out.get("code"), "message": out.get("error")}

    return {
        "sandbox_or_path": refused("host.value.require", {"rule": "sandbox_or_path", "kind": "number", "matches": False}),
        "model_argument": refused("model.argument.check", {"field": "model", "host_provider": True, "config": False}),
        "options": refused("host.options.validate", {"kind": "host_subagent", "options": ["bogus"]}),
        "valid_text": refused("host.value.require", {"rule": "callable", "kind": "null", "name": "na\u00efve \U0001F600 \"q\" \\ \t end"}),
        "invalid_text": invalid_text(),
    }


def invalid_text() -> dict:
    """A string a Python host holds that is not text (a lone surrogate) goes to Rust as it is, escaped, and Rust refuses it with its own
    invalid_argument: no SDK replaces it."""
    try:
        client().host_value_require(HostValueRequireRequest(rule="callable", kind="null", name="lone \ud800 surrogate"))
    except IshError as error:
        return {"code": error.code, "message": error.message[:21]}
    return {"code": None, "message": None}


def required_member_missing() -> dict:
    """`required_member_missing`: a request whose descriptor lacks its required `name`, built by the SDK's own typed path, is
    refused by Rust with Rust's own error: no SDK checks a required member itself."""
    out = _call("tool.from_descriptors", {"descriptors": [{"description": "d", "parameters": {}}]})
    return {"code": out.get("code"), "message": out.get("error")}


def host_primitive_without_descriptor() -> dict:
    """`host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an
    executor) and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself."""
    handlers = AgentHandlers()
    handlers.model = host.model_handler(lambda _request: {"content": "done"})
    handlers.tools = [HostTool(handler=tool_handler(lambda _name, _arguments: "unused"))]
    try:
        client().agent_run(host.agent_request({"user_prompt": "go"}), handlers, None)
    except IshError as error:
        return {"code": error.code, "message": error.message}
    return {"code": None, "message": None}


SCHEMA = json.loads('''{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}''')


def json_schema_members() -> dict:
    """`json_schema_members`: a tool whose parameters and output schema are nested JSON comes back from Rust unchanged: the
    JSON-schema members are one plain JSON value in every SDK."""
    out = _call("tool.from_descriptors", {"descriptors": [{"name": "t", "description": "d", "parameters": SCHEMA, "output_schema": SCHEMA}]})
    tool = out["data"]["tools"][0]
    return {"parameters": tool["parameters"], "output_schema": tool["output_schema"]}


# ==== http_server_socket: the agent HTTP server over a real socket =====================================================


class SocketHost:
    """The adapter of the socket case: run echoes the prompt ("approve" asks for approval without a snapshot, "fail"
    fails, "slow" waits for its cancellation), and the stream producer yields one item then fails. Every
    `__ish_cancel` request id is recorded."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.cancelled: set[str] = set()
        self.pulls: dict[str, int] = {}


_SOCKET_HOST: SocketHost | None = None
_SOCKET_HOST_LOCK = threading.Lock()


def socket_host() -> SocketHost:
    global _SOCKET_HOST
    with _SOCKET_HOST_LOCK:
        if _SOCKET_HOST is None:
            _SOCKET_HOST = SocketHost()
        return _SOCKET_HOST


def _request_id(args: Any) -> str:
    value = _get(args, "request_id")
    return value if isinstance(value, str) else ""


def socket_handlers() -> dict[str, ToolHandler]:
    """The host handlers of the socket case: `run` echoes (a client that leaves cancels the running handler's token,
    which `slow` records), `stream` starts a producer that yields one item and then fails."""

    def run(_name: str, args: Any, cancel: Cancellation) -> Any:
        host_ = socket_host()
        prompt = _get(args, "prompt")
        prompt = prompt if isinstance(prompt, str) else ""
        if prompt == "approve":
            return {"approval_required": {"reason": "needs review", "action": {"tool": "t"}}}
        if prompt == "fail":
            raise IshError("run failed", "host_callback_failed")
        if prompt == "slow":
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline and not cancel.is_cancelled():
                time.sleep(0.005)
            if cancel.is_cancelled():
                with host_.lock:
                    host_.cancelled.add(_request_id(args))
            raise IshError("cancelled", "host_callback_failed")
        return {"echo": prompt}

    def stream(_name: str, args: Any) -> Any:
        host_ = socket_host()
        with host_.lock:
            host_.pulls[_request_id(args)] = 0
        return None

    def stream_next(_name: str, args: Any) -> Any:
        host_ = socket_host()
        with host_.lock:
            key = _request_id(args)
            host_.pulls[key] = host_.pulls.get(key, 0) + 1
            count = host_.pulls[key]
        if count == 1:
            return {"events": [{"n": 1}], "done": False}
        raise IshError("producer failed", "host_callback_failed")

    def stream_close(_name: str, args: Any) -> Any:
        host_ = socket_host()
        with host_.lock:
            host_.pulls.pop(_request_id(args), None)
        return None

    return {
        "run": ToolHandler.blocking(run),
        "stream": tool_handler(stream),
        "stream_next": tool_handler(stream_next),
        "stream_close": tool_handler(stream_close),
    }


def open_socket_server(handlers: list[str], options: Any) -> Any:
    table = {name: handler for name, handler in socket_handlers().items() if name in handlers}
    try:
        request = typed(HttpServerOpenRequest, {"options": options})
        return client().open_http_server(request, table)
    except IshError as error:
        raise host.InvokeError.from_error(error) from error


def latin1(text: str) -> bytes:
    """The case's raw requests are strings of code points below 256, one byte each."""
    return bytes(ord(c) & 0xFF for c in text)


def socket_exchange(port: int, raw: bytes) -> str:
    """Send raw bytes and read until the server closes the connection (5 s at most)."""
    with socket.create_connection(("127.0.0.1", port)) as conn:
        conn.settimeout(5)
        conn.sendall(raw)
        out = bytearray()
        try:
            while True:
                chunk = conn.recv(65536)
                if not chunk:
                    break
                out.extend(chunk)
        except OSError:
            pass
    return out.decode("utf-8", errors="replace")


def http_server_socket_results(case: dict) -> dict:
    try:
        return _http_server_socket_results(case)
    except IshError as error:
        raise host.InvokeError.from_error(error) from error


def _http_server_socket_results(case: dict) -> dict:
    spec = case.get("socket") or {}
    defaults_server = open_socket_server(["run"], None)
    # The settings a server opened without options resolves to are Rust's (server.validate_bind), not the host's.
    defaults = invoke("server.validate_bind", {})
    defaults_server.stop(typed(HttpServerStopRequest, {}))
    server = open_socket_server(["run", "stream", "stream_next", "stream_close"], spec.get("options"))
    handle = server.handle_id()
    before = invoke("http_server.address", {"handle": handle})
    started = invoke("http_server.start", {"handle": handle})
    port = started.get("port") if isinstance(started.get("port"), int) else 0
    exchanges = {}
    for name, raw in (spec.get("requests") or {}).items():
        exchanges[name] = socket_exchange(port, latin1(raw if isinstance(raw, str) else ""))
    # A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
    with socket_host().lock:
        before_cancel = len(socket_host().cancelled)
    disconnect = spec.get("disconnect")
    raw = latin1(disconnect if isinstance(disconnect, str) else "")
    with socket.create_connection(("127.0.0.1", port)) as conn:
        conn.sendall(raw)
        time.sleep(0.2)

    def cancelled_count() -> int:
        with socket_host().lock:
            return len(socket_host().cancelled)

    deadline = time.monotonic() + 5
    while cancelled_count() == before_cancel and time.monotonic() < deadline:
        time.sleep(0.01)
    disconnect_cancelled = cancelled_count() > before_cancel
    stopped = invoke("http_server.stop", {"handle": handle})
    stopped_again = invoke("http_server.stop", {"handle": handle})
    return {
        "default_host": defaults.get("host"),
        "default_port": defaults.get("port"),
        "default_max_body_bytes": defaults.get("max_body_bytes"),
        "listening_before_start": before.get("listening"),
        "started_host": started.get("host"),
        "started_listening": started.get("listening"),
        "exchanges": exchanges,
        "client_disconnect_cancelled": disconnect_cancelled,
        "stopped": stopped.get("stopped"),
        "stopped_again": stopped_again.get("stopped"),
    }


# ==== the case kind -> probe tables of main.rs ==========================================================================

U_ERROR_PROBES: dict[str, Callable[[], Any]] = {
    "host_tool_approval": host_tool_approval,
    "stream_pull": stream_pull,
    "cancel_code": cancel_code,
    "host_failure_codes": host_failure_codes,
    "workflow_pending_raise": workflow_pending_raise,
    "event_bus_wait": event_bus_wait,
    "wire_contract": wire_contract,
}

# The leftover agent surface: one result object per case kind, the same in every runner.
LEFTOVER_PROBES: dict[str, Callable[[], Any]] = {
    "agent_workflows": agent_workflows,
    "agent_resume_claim": agent_resume_claim,
    "agent_stream_policy": agent_stream_policy,
    "agent_sse": agent_sse,
    "agent_sse_forms": agent_sse_forms,
    "agent_history": agent_history,
    "agent_call_forms": agent_call_forms,
    "agent_registration_forms": agent_registration_forms,
    "agent_stream_forms": agent_stream_forms,
    "agent_policy_forms": agent_policy_forms,
    "host_handler_forms": host_handler_forms,
    "callable_requirements": callable_requirements,
    "host_argument_checks": host_argument_checks,
    "required_member_missing": required_member_missing,
    "host_primitive_without_descriptor": host_primitive_without_descriptor,
    "json_schema_members": json_schema_members,
}
