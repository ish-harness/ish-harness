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
import base64
import inspect
import json
import os
import re
import shutil
import socket
import tempfile
import threading
import urllib.request
import time
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Callable

import ish
from ish import (Agent, AsyncSubagent, AsyncTool, BlobTable, Cancellation, Context, DataPolicy, DocumentIndex, Evaluation, EventBus, Fleet, Graph, HttpServer, Mailbox, McpClient, McpServer, ObjectTable, Persistence,
                 Sandbox, SandboxBackend, SecretMasker, Security, SideEffect, Skills, Subagent, Tool, Trace, Workflow)
from ish import _kernel, errors, types, values
from ish.errors import ApprovalRequiredDetails, ApprovalRequiredError, IshError
from ish.types import ToolInvocation

import python_host as host
from python_public_surface import public_surface
from python_host import AgentHandlers, HostTool, StreamHandler, ToolHandler, client, invoke, tool_handler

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
                   "schema": {"type": "object", "properties": {"value": {"type": "string"}}}}],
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
    details = error.details if isinstance(error, ApprovalRequiredError) else None
    if details is None:
        return None
    action = details.action
    return {
        "reason": details.reason,
        "snapshot_id_present": bool(details.snapshot_id),
        "action": None if action is None else {"name": action.get("name"), "id": action.get("id"), "arguments": action.get("arguments")},
        "spent": None if details.spent is None else {"turns": details.spent.get("turns"), "tool_calls": details.spent.get("tool_calls")},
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
    def unreadable(_arguments: Any, _cancel: Cancellation) -> str:
        spent = types.RunSpent(turns=1, tool_calls=1, prompt_tokens=0, completion_tokens=0, reasoning_tokens=0, cost_usd=-1.0, cost_estimate_complete=True, duration_ms=0.0)
        raise ApprovalRequiredError("Approval required: needs sign-off", ApprovalRequiredDetails(reason="needs sign-off", spent=spent))

    # a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
    # run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
    store = _call("persistence.create", {"mode": "memory"})["data"]["handle"]
    _call("persistence.snapshot.save", {"handle": store, "snapshot_id": "snap_unreadable", "payload": {
        "snapshot_id": "snap_unreadable", "trace_id": "tr_unreadable", "status": "pending_approval", "step_index": 0,
        "history_json": "[]", "pending_actions_json": '[{"id":"call_1","name":"ship","arguments":{}}]'}})
    session = _call("approval.resume.session.begin", {"persistence_handle": store, "snapshot_id": "snap_unreadable", "approved": True})["data"]["handle"]
    refused: dict = {}
    refusing = _Probe(_tool_call_script("ship"), unreadable)
    try:
        _run_raw(refusing, _tool_request("ship"), None)
    except IshError as error:
        refused = _error_envelope(error)
    settled = _call("approval.resume.session.settle", {"handle": session, "outcome": "failed"})
    claim = _call("persistence.snapshot.get_resume_claim", {"handle": store, "snapshot_id": "snap_unreadable"})
    _call("handle.close", {"handle": session})
    _call("handle.close", {"handle": store})
    return {
        "error_type": error_type(_envelope_code(envelope)),
        "code": envelope.get("code"),
        "message": envelope.get("error"),
        "cause_is_original": caused,
        "typed_details": {"host_raised": _approval_details(raised), "runner_paused": _approval_details(paused)},
        "unreadable_spent": {"code": refused.get("code"), "names_member": "`spent`" in str(refused.get("error")), "model_calls": refusing.model_calls,
                             "settled_status": settled["data"]["status"], "claim_status": claim["data"]["claim"]["status"]},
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
        return host.open_stream(request, handlers, None)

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
    events_after_end = sum(1 for _ in stream)  # a loop over an ended stream has nothing left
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
    # result() before the end fails with stream_not_finished (it never returns an empty value); the observation is that
    # it answers no result and does not start the run.
    try:
        result_before_pull = lazy.result()
    except IshError as error:
        if error.code != "stream_not_finished":
            raise
        result_before_pull = error.code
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
        "events_after_end": events_after_end,
        "early_stop": {"events_seen": events_seen, "closed": closed, "next_after_close": code_of(stream.next),
                       "result_after_close": code_of(stream.result), "loop_after_close": code_of(lambda: list(stream))},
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
                raise IshError("operation cancelled", "stream_cancelled", {})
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
        "stop_reason": _get(envelope, "data", "stop_reason"),
        "tool_saw_cancel": saw_cancel.is_set(),
        "precancelled_stop_reason": _get(precancelled, "data", "stop_reason"),
    }


def _write_twice() -> tuple[list, dict]:
    """A model that writes two paths in one answer, and the tool: declared parallel, so Rust asks for both calls at once."""
    script = [{"tool_calls": [{"id": f"call_{path}", "name": "write", "arguments": {"path": path}} for path in ("a", "b")]}, {"content": "done"}]
    return script, {"user_prompt": "go", "tools": [{"name": "write", "description": "Write a file.", "parallel_safe": True,
                                                    "schema": {"type": "object", "properties": {"path": {"type": "string"}}}}]}


def queued_tool_after_cancel() -> dict:
    """`queued_tool_after_cancel`: a blocking run is cancelled while the first of two calls that change something runs; the second never starts."""
    started: list = []
    token = Cancellation()

    def write(arguments: Any, cancellation: Any) -> str:
        started.append(arguments["path"])
        time.sleep(0.3)  # the second call is asked for meanwhile
        token.cancel()
        cancellation.wait(10)
        return "written"

    script, request = _write_twice()
    out = _probe_run(_Probe(script, write), request, token)
    return {"started": len(started), "stop_reason": _get(out, "data", "stop_reason"), "tool_calls_count": _get(out, "data", "tool_calls_count")}


def tool_timeout_code() -> dict:
    """`tool_timeout_code`: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors
    ends with `handler_timeout`, the model of the other one reads the error and goes on."""

    def slow(_arguments: Any, _cancellation: Any) -> str:
        time.sleep(3)
        return "late"

    def outcome(tool_errors: str) -> dict:
        out = _probe_run(_Probe(_tool_call_script("slow"), slow), {**_tool_request("slow"), "tool_errors": tool_errors}, None)
        return {"code": out.get("code"), "error_type": error_type(out["code"]) if out.get("code") else None, "content": _get(out, "data", "content")}

    return {"raise": outcome("raise"), "report": outcome("report")}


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
        ("policy_callback", "policy", "ambiguity", "host refused"),
    ]
    results = {}
    for name, via, code, message in scenarios:
        def fail(*_args: Any) -> Any:
            raise IshError(message, code, {})

        probe = _Probe(_tool_call_script("lookup"), fail)
        request = _tool_request("lookup")
        handlers = probe.handlers(request)
        if via == "model":
            handlers.model = host.model_handler(fail)
        elif via == "lifecycle":
            handlers.lifecycle = host.lifecycle_handler(fail)
        elif via == "stream":
            handlers.stream = StreamHandler.blocking(fail)
        elif via == "policy":  # the policy is asked about the tool call's literal argument before the tool runs
            request["sanitize_literal_arguments"] = True
            handlers.policy_decision = host.policy_handler(fail)
        envelope = host.envelope(lambda: host.run_agent(request, handlers))
        results[name] = {"code": envelope.get("code"), "error_type": error_type(_envelope_code(envelope))}

    # (code the host's model reports, its details, the SDK's class of it, the member read from its typed details)
    typed = [
        ("auth_required", {"variables": ["OPENAI_API_KEY", "AZURE_AI_KEY"]}, errors.AuthRequiredError, "variables"),
        ("interrupted", {"stop_reason": "interrupted"}, errors.InterruptedError, "stop_reason"),
        ("job_not_ended", {"job_id": "job-7"}, errors.JobNotEndedError, "job_id"),
    ]
    for code, details, error_class, member in typed:
        def refuse(*_args: Any) -> Any:
            raise IshError("host refused", code, details)

        request = _tool_request("lookup")
        handlers = _Probe(_tool_call_script("lookup"), refuse).handlers(request)
        handlers.model = host.model_handler(refuse)
        raised = None
        try:
            host.run_agent(request, handlers)
        except IshError as error:
            raised = error
        results[code] = {
            "code": raised.code if raised else None,
            "error_type": error_type(raised.code if raised else None),
            "typed_details": {member: getattr(raised.details, member)} if isinstance(raised, error_class) else None,
        }
    return results


def workflow_pending_raise() -> dict:
    """`workflow_pending_raise`: a durable step needing approval, by default and with `raise_on_pending_approval`."""
    created = _ucall("persistence.create", {"mode": "memory"})
    handle = _get(created, "data", "handle")
    handle = handle if isinstance(handle, str) else ""
    workflow = host.workflow_over(handle)

    def run_sequence(workflow_id: str, raise_: bool) -> dict:
        request = {
            "workflow_id": workflow_id, "initial_state": {"n": 0},
            "graph": {"entry": "gate", "nodes": [{"id": "gate", "kind": "step", "handler": "gate",
                                                  "requires_approval": True}],
                      "edges": {"gate": ["END"]}},
            "raise_on_pending_approval": raise_,
        }
        return host.envelope(lambda: host.to_json(workflow.run_graph(request, tool_handler(lambda _name, input_: input_), None, None)))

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
    subscription = _get(_ucall("events.subscribe", {"handle": bus, "pattern": "n"}), "data", "subscription")
    cancellation = Cancellation()
    timer = threading.Timer(0.1, cancellation.cancel)
    timer.start()
    events = host.attached(EventBus, bus, True)
    polled = host.envelope(lambda: events.poll(subscription if isinstance(subscription, str) else "", wait_ms=10000, cancellation=cancellation))
    timer.join()
    events.close()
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
    subscription = _get(_ucall("events.subscribe", {"handle": bus, "pattern": "n"}), "data", "subscription")
    _ucall("events.publish", {"handle": bus, "topic": "n", "payload": members})
    polled = _ucall("events.poll", {"subscription": subscription})
    message = _get(polled, "data", "messages", 0)
    message = message if isinstance(message, str) else ""
    exact = all(text in message for text in numbers["integers"].values())
    layered = _ucall("agent.request.layer", {"layers": [{"numbers": members}, {"other": True}]})
    seen = _get(layered, "data", "request", "numbers") or {}
    round_trip = {name: f"{value}" if isinstance(value, int) and not isinstance(value, bool) else value for name, value in seen.items()}
    typed_round_trip = {
        name: f"{client().runner_options_validate({'worker_id': int(text)}).worker_id}"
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
        try:
            decided = _kernel.native_union_answer("WaitTimeout", seconds)["milliseconds"]
            cancelled = cancellation.wait(seconds)
            results[item["label"]] = {"cancelled": cancelled, "waited": decided > 0, "code": None, "message": None}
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
    def without(member: str) -> dict:
        return attempt("a2a.message.append", {"handle": handle, "message": {k: v for k, v in message.items() if k != member}})

    # Rust fills message_id and timestamp (the append succeeds); a message without sender or recipient is refused.
    filled = {"without_message_id": without("message_id")["ok"], "without_timestamp": without("timestamp")["ok"]}
    refused = {"without_sender": refusal(without("sender")), "without_recipient": refusal(without("recipient"))}
    history = attempt("a2a.history", {"handle": handle})["data"]["messages"]
    unknown = attempt("a2a.history", {"handle": "no-such-handle"})
    attempt("handle.close", {"handle": handle})
    handlers = AgentHandlers()
    handlers.model = host.model_handler(lambda _request: {"content": "done", "prompt_tokens": 5, "completion_tokens": 2, "reasoning_tokens": 3})
    response = host.run_agent_typed({"user_prompt": "go"}, handlers, None)
    paused = ApprovalRequiredError("Approval required: sign-off", ApprovalRequiredDetails(reason="sign-off", action=ToolInvocation(name="ship", arguments={"x": 1}, id="c1")))
    action = paused.details.action
    return {
        "typed_run": {
            "reasoning_tokens": response.reasoning_tokens,
            "cost_estimate_complete": response.cost_estimate_complete,
            "verification_status": str(response.verification.status),
        },
        "approval_action": {
            "name": action.get("name"),
            "id": action.get("id"),
            "arguments": action.get("arguments"),
            "approves": client().approval_actions_validate({"approved_actions": [action]}).valid,
        },
        "appended": appended["data"]["appended"],
        "refused": refused,
        "filled": filled,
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
            "schema": {"type": "object", "properties": {"value": {"type": "string"}}}}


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
    store = _get(_call("persistence.create", {"mode": "memory"}), "data", "handle")
    _call("persistence.snapshot.save", {"handle": store, "snapshot_id": "snap_claim", "payload": {
        "snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval",
        "step_index": 0, "history_json": "[]",
        "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]'}})

    def claim(snapshot: str) -> Any:
        return _get(_call("persistence.snapshot.get_resume_claim", {"handle": store, "snapshot_id": snapshot}),
                    "data", "claim")

    before = claim("snap_claim")
    session = _get(_call("approval.resume.session.begin", {"persistence_handle": store, "snapshot_id": "snap_claim", "approved": True}),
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
        {"role": "user", "content": host.text_parts("earlier question")},
        {"role": "assistant", "content": host.text_parts("earlier answer")}]})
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
        return host.run_agent_async(request, handlers, None)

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
    """Every kind of host function, plain and asynchronous, in `run` and in `run_async`: one run of an agent that calls
    it per cell. "done" only when the run answered and that function ran."""
    kinds = ["tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"]
    out: dict = {"kinds": kinds}
    for kind in kinds:
        out[kind] = {f"{'async' if asynchronous else 'sync'}_in_{'blocking' if blocking else 'async'}":
                     _handler_form(kind, asynchronous, blocking)
                     for asynchronous, blocking in ((False, True), (False, False), (True, False), (True, True))}
    return out


def _handler_form(kind: str, asynchronous: bool, blocking: bool) -> Any:
    calls = {"model": 0, "ran": 0}

    def handler(answer: Any) -> Any:
        def plain(*_given: Any) -> Any:
            calls["ran"] += 1
            return answer(*_given) if callable(answer) else answer

        async def later(*given: Any) -> Any:
            await asyncio.sleep(0)
            return plain(*given)

        return later if asynchronous else plain

    name = {"tool": "echo", "policy": "echo", "workflow": "flow", "subagent": "task"}.get(kind)
    arguments = {"subagent_name": "helper", "prompt": "x"} if kind == "subagent" else {"value": "x"}

    def model(*_given: Any) -> Any:
        calls["model"] += 1
        return _tool_call(name, arguments) if name and calls["model"] == 1 else {"content": "ok"}

    tool = AsyncTool if asynchronous else Tool
    members: dict = {"model": "openai:x", "model_handler": model}
    if kind == "tool":
        members["tools"] = [tool("echo", "Echo", "value: string", handler("v"))]
    elif kind == "workflow":
        members["workflows"] = [tool("flow", "Echo", "value: string", handler("v"))]
    elif kind == "subagent":
        members["subagents"] = [(AsyncSubagent if asynchronous else Subagent)("helper", "Help", handler("v"))]
    elif kind == "model":
        del members["model_handler"]
        members["async_model_handler" if asynchronous else "model_handler"] = handler(model)
    elif kind == "lifecycle":
        members["on_lifecycle"] = handler(None)
    elif kind == "policy":
        members.update(tools=[Tool("echo", "Echo", "value: string", lambda *_given: "v")],
                       policy_handler=handler(True), sanitize_literal_arguments=True)
    else:
        members["persistence_hooks"] = {"start_trace": handler(None)}
    agent = Agent(**members)
    try:
        response = agent.run("go") if blocking else asyncio.run(agent.run_async("go"))
    except Exception as error:  # the cell is what the call did
        return getattr(error, "code", None) or f"{type(error).__name__}: {error}"
    if response.content != "ok":
        return f"content {response.content!r}"
    return "done" if calls["ran"] else "handler_not_run"


def refused_handler_notice() -> dict:
    """`refused_handler_notice`: a function that still runs when a blocking call refuses its request is told so once."""
    told: list[bool] = []
    loop = asyncio.new_event_loop()
    running = loop.create_future()

    def hold(_name: str, _args: Any, cancel: Cancellation, _rid: int) -> Any:
        cancel.on_cancel(lambda: told.append(True))
        return running

    step = {"handle": _get(_call("persistence.create", {"mode": "memory"}), "data", "handle"),
            "workflow_id": "refused", "step_name": "hold", "step_key": "k", "input": {}}
    out = host.envelope(lambda: _kernel.run_call("ish_ffi_workflow_callback_step_run_completion", step, None, {"hold": hold}, None, None))
    deadline = time.monotonic() + 10
    while not told and time.monotonic() < deadline:
        time.sleep(0.01)
    running.set_result(None)
    loop.close()
    return {"code": out.get("code"), "told": len(told)}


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
        "model_config_member": model_config_member(),
        "valid_text": refused("host.value.require", {"rule": "callable", "kind": "null", "name": "na\u00efve \U0001F600 \"q\" \\ \t end"}),
        "invalid_text": invalid_text(),
    }


def model_config_member() -> dict:
    """A `ModelConfig` made with a member it does not have is refused by Rust at construction. Every runner also runs an agent
    with that member in a plain object, the only form the typed SDKs have."""
    _call("agent.run", {"user_prompt": "x", "model_config": {"provider": "openai_chat", "name": "m", "api_key": "test",
                                                           "base_url": "http://127.0.0.1:1", "modle": 1}})
    try:
        types.ModelConfig(modle=1)
    except IshError as error:
        return {"code": error.code, "message": error.message}
    return {"code": None, "message": None}


def invalid_text() -> dict:
    """A string a Python host holds that is not text (a lone surrogate) goes to Rust as it is, escaped, and Rust refuses it with its own
    invalid_argument: no SDK replaces it."""
    try:
        client().host_value_require({"rule": "callable", "kind": "null", "name": "lone \ud800 surrogate"})
    except IshError as error:
        return {"code": error.code, "message": error.message[:21]}
    return {"code": None, "message": None}


def required_member_missing() -> dict:
    """`required_member_missing`: a request whose descriptor lacks its required `name`, built by the SDK's own typed path, is
    refused by Rust with Rust's own error: no SDK checks a required member itself."""
    out = _call("tool.from_descriptors", {"descriptors": [{"description": "d", "schema": {}}]})
    return {"code": out.get("code"), "message": out.get("error")}


def host_primitive_without_descriptor() -> dict:
    """`host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an
    executor) and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself."""
    handlers = AgentHandlers()
    handlers.model = host.model_handler(lambda _request: {"content": "done"})
    handlers.tools = [HostTool(handler=tool_handler(lambda _name, _arguments: "unused"))]
    try:
        host.run_agent_typed({"user_prompt": "go"}, handlers, None)
    except IshError as error:
        return {"code": error.code, "message": error.message}
    return {"code": None, "message": None}


SCHEMA = json.loads('''{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}''')


def json_schema_members() -> dict:
    """`json_schema_members`: a tool whose parameters and output schema are nested JSON comes back from Rust unchanged: the
    JSON-schema members are one plain JSON value in every SDK."""
    out = _call("tool.from_descriptors", {"descriptors": [{"name": "t", "description": "d", "schema": SCHEMA, "output_schema": SCHEMA}]})
    tool = out["data"]["tools"][0]
    return {"parameters": tool["schema"], "output_schema": tool["output_schema"]}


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
            raise IshError("run failed", "host_callback_failed", {})
        if prompt == "slow":
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline and not cancel.is_cancelled():
                time.sleep(0.005)
            if cancel.is_cancelled():
                with host_.lock:
                    host_.cancelled.add(_request_id(args))
            raise IshError("cancelled", "host_callback_failed", {})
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
        raise IshError("producer failed", "host_callback_failed", {})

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
    """The agent HTTP server over the host tools named by `handlers` (the HttpServer class; Rust owns the socket)."""
    tools = [host.tool(name, handler) for name, handler in socket_handlers().items() if name in handlers]
    try:
        return HttpServer(tools, **({} if options is None else dict(options)))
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


def held_connections(port: int, count: Any) -> list:
    """`held_connections`: that many connections opened and kept idle (sending nothing) while the requests are sent, then
    closed; 200 ms after they open, so the server has accepted them."""
    held = [socket.create_connection(("127.0.0.1", port)) for _ in range(count if isinstance(count, int) else 0)]
    if held:
        time.sleep(0.2)
    return held


def refused_server(spec: dict) -> Any:
    """`refused_options`: an HttpServer opened with these options must be refused; Rust's error code and message."""
    options = spec.get("refused_options")
    if options is None:
        return None
    try:
        open_socket_server(spec.get("handlers") or ["run", "stream", "stream_next", "stream_close"], options).close()
    except host.InvokeError as error:
        return {"code": error.code, "error": error.message}
    return {"code": None, "error": None}


def http_server_socket_results(case: dict) -> dict:
    try:
        return _http_server_socket_results(case)
    except IshError as error:
        raise host.InvokeError.from_error(error) from error


def _http_server_socket_results(case: dict) -> dict:
    spec = case.get("socket") or {}
    # The settings a server opened without options resolves to are Rust's (server.validate_bind), not the host's.
    defaults = invoke("server.validate_bind", {})
    server = open_socket_server(spec.get("handlers") or ["run", "stream", "stream_next", "stream_close"], spec.get("options"))
    handle = server._handle()
    before = invoke("http_server.address", {"handle": handle})
    started = invoke("http_server.start", {"handle": handle})
    port = started.get("port") if isinstance(started.get("port"), int) else 0
    held = held_connections(port, spec.get("held_connections"))
    exchanges = {}
    for name, raw in (spec.get("requests") or {}).items():
        exchanges[name] = socket_exchange(port, latin1(raw if isinstance(raw, str) else ""))
    for conn in held:
        conn.close()
    # A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
    with socket_host().lock:
        before_cancel = len(socket_host().cancelled)
    disconnect = spec.get("disconnect")
    raw = latin1(disconnect if isinstance(disconnect, str) else "")
    # Its handler never answers; an answer within 200 ms is a refusal, as while the server still counts the held connections: 5 s at most.
    admitted_by = time.monotonic() + 5
    while True:
        with socket.create_connection(("127.0.0.1", port)) as conn:
            conn.sendall(raw)
            conn.settimeout(0.2)
            try:
                conn.recv(1)
            except TimeoutError:
                break
            except ConnectionError:
                pass
        if time.monotonic() > admitted_by:
            break

    def cancelled_count() -> int:
        with socket_host().lock:
            return len(socket_host().cancelled)

    deadline = time.monotonic() + 5
    while cancelled_count() == before_cancel and time.monotonic() < deadline:
        time.sleep(0.01)
    disconnect_cancelled = cancelled_count() > before_cancel
    stopped = invoke("http_server.stop", {"handle": handle})
    stopped_again = invoke("http_server.stop", {"handle": handle})
    server.close()
    results = {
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
    refused = refused_server(spec)
    if refused is not None:
        results["refused"] = refused
    return results


# ==== the case kind -> probe tables of main.rs ==========================================================================

U_ERROR_PROBES: dict[str, Callable[[], Any]] = {
    "host_tool_approval": host_tool_approval,
    "stream_pull": stream_pull,
    "cancel_code": cancel_code,
    "queued_tool_after_cancel": queued_tool_after_cancel,
    "tool_timeout_code": tool_timeout_code,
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
    "refused_handler_notice": refused_handler_notice,
    "callable_requirements": callable_requirements,
    "host_argument_checks": host_argument_checks,
    "required_member_missing": required_member_missing,
    "host_primitive_without_descriptor": host_primitive_without_descriptor,
    "json_schema_members": json_schema_members,
}


# ---- the simple API (0.2.0): the base run of a case with an `agent_definition`, and one `<kind>_results` object per new case
# kind, through the public `ish` surface (the case descriptions in cases.json say what each observes). Probe runs that must not
# reach the mock provider (its call count is asserted) use a host model function.

_SIMPLE_TRACEPARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"


def _simple_storage(test_case: dict) -> str:
    return str(test_case.get("storage_path") or os.environ.get("ISH_CONFORMANCE_STORAGE_DIR") or "")


def _simple_substitute(value: Any, test_case: dict) -> Any:
    """`$case:storage_path` in a definition member is the case's temporary directory."""
    if isinstance(value, str):
        return value.replace("$case:storage_path", _simple_storage(test_case))
    if isinstance(value, list):
        return [_simple_substitute(item, test_case) for item in value]
    if isinstance(value, dict):
        return {key: _simple_substitute(item, test_case) for key, item in value.items()}
    return value


def _simple_error_type(error: BaseException) -> str:
    name = type(error).__name__
    return name[:-5] if name.endswith("Error") and name != "IshError" else name


def _simple_error(action: Callable[[], Any]) -> IshError:
    try:
        action()
    except IshError as error:
        return error
    raise AssertionError("the call was not refused")


def _simple_code(action: Callable[[], Any]) -> dict:
    try:
        action()
    except IshError as error:
        return {"code": error.code, "error_type": _simple_error_type(error)}
    return {"code": None, "error_type": None}


class _simple_Invocations:
    """Counts the calls of the tool functions of a definition."""

    def __init__(self) -> None:
        self.count = 0


def _simple_tool_of(entry: dict, calls: _simple_Invocations) -> Tool:
    """A definition's tool entry: a `Tool` (an `AsyncTool` when `is_async`) whose function returns the entry's `result`."""
    result = entry.get("result")
    if entry.get("is_async"):
        async def run_async(_arguments: Any, _cancellation: Any) -> Any:
            calls.count += 1
            return result

        return AsyncTool(entry["name"], entry.get("description", ""), entry.get("parameters", ""), run_async)

    def run(_arguments: Any, _cancellation: Any) -> Any:
        calls.count += 1
        return result

    return Tool(entry["name"], entry.get("description", ""), entry.get("parameters", ""), run)


def _simple_write_skills(test_case: dict) -> None:
    """The case's `skills` as SKILL.md files under `<storage_path>/skills/<name>/`."""
    for name, skill in (test_case.get("skills") or {}).items():
        directory = Path(_simple_storage(test_case)) / "skills" / name
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "SKILL.md").write_text(f"---\nname: {name}\ndescription: {skill.get('description', '')}\n---\n{skill.get('body', '')}",
                                            encoding="utf-8", newline="\n")


def _simple_definition_members(test_case: dict, calls: _simple_Invocations, held: list) -> dict:
    """The `Agent` members of the case's `agent_definition` (Python member names)."""
    definition = _simple_substitute(dict(test_case.get("agent_definition") or {}), test_case)
    if isinstance(definition.get("tools"), list):
        definition["tools"] = [_simple_tool_of(entry, calls) for entry in definition["tools"]]
    if isinstance(definition.get("context"), dict):
        context = Context()
        for key, value in (definition["context"].get("set") or {}).items():
            context.set(key, value)
        held.append(context)
        definition["context"] = context
    return definition


def _simple_agent_of(test_case: dict, model_config: Any, calls: _simple_Invocations, held: list, **extra: Any) -> Agent:
    members = _simple_definition_members(test_case, calls, held)
    if "model_handler" not in extra and "async_model_handler" not in extra:
        members["model_config"] = model_config
    members.update(extra)
    return Agent(**members)


def _simple_prompt_of(test_case: dict) -> str:
    prompt = test_case.get("user_prompt")
    return prompt if isinstance(prompt, str) else "Return the expected response."


class _simple_Scripted:
    """A host model function: the first call answers a call of `tool` (when given), every later one the text `ok`; it records
    each request's messages and offered tool names."""

    def __init__(self, tool: str | None = None, arguments: Any = None) -> None:
        self.tool, self.arguments = tool, arguments if arguments is not None else {"city": "x"}
        self.messages: list[Any] = []
        self.tools: list[list[str]] = []

    def __call__(self, request: Any, _chunks: Any) -> Any:
        self.messages.append(host.wire(request.messages))
        self.tools.append([_simple_tool_name(item) for item in (request.tools or [])])
        if self.tool is not None and len(self.messages) == 1:
            return {"tool_calls": [{"id": "call_1", "name": self.tool, "arguments": self.arguments}]}
        return {"content": "ok"}


def _simple_tool_name(item: Any) -> Any:
    item = host.wire(item)
    if isinstance(item, dict):
        function = item.get("function")
        return function.get("name") if isinstance(function, dict) else item.get("name")
    return None


# ---- the base run ----------------------------------------------------------------------------------------------------------


def _simple_base_run(test_case: dict, model_config: Any) -> Any:
    """`Agent(**agent_definition).run(user_prompt)` against the mock model; the response as JSON. The stream probes stream
    over a host model function (the mock answers a streamed request with other content)."""
    _simple_write_skills(test_case)
    calls, held = _simple_Invocations(), []
    try:
        response = _simple_agent_of(test_case, model_config, calls, held).run(_simple_prompt_of(test_case))
    finally:
        for owned in held:
            owned.close()
    _simple_STREAMED["base_response"] = response
    return host.wire(response)


_simple_STREAMED: dict[str, Any] = {}


# ---- the kinds ------------------------------------------------------------------------------------------------------------


def _simple_no_client(test_case: dict) -> dict:
    traceparent = test_case.get("traceparent") or _SIMPLE_TRACEPARENT
    parsed = Trace.parse(traceparent)
    formatted = Trace.format({"trace_id": parsed.traceparent.trace_id, "parent_id": parsed.traceparent.parent_id,
                              "trace_flags": parsed.traceparent.trace_flags})
    sanitized = Security.sanitize("mail me at ann@example.com", mask_pii=True)
    client_names = sorted(name for name in dir(ish) if re.fullmatch(r"(Ish)?Client(Options)?", name))
    codes = {code for name in dir(errors) for code in getattr(getattr(errors, name), "_codes", ()) or ()}
    return {
        "trace_id": parsed.traceparent.trace_id,
        "parent_id": parsed.traceparent.parent_id,
        "formatted_equals_input": formatted == traceparent,
        "email_masked": "ann@example.com" not in sanitized,
        "client_names_exported": client_names,
        "client_closed_in_error_codes": "client_closed" in codes,
    }


def _simple_definition_request(test_case: dict, run_options: dict) -> tuple[dict, host.AgentHandlers]:
    """The same members written out as one agent.run request object (the request form below the public surface)."""
    definition = dict(test_case.get("agent_definition") or {})
    handlers = host.AgentHandlers()
    tools = definition.pop("tools", None) or []
    request = {**definition, **run_options, "user_prompt": _simple_prompt_of(test_case)}
    calls = _simple_Invocations()
    for entry in tools:
        descriptor = {"name": entry["name"], "description": entry.get("description", ""), "parameters": entry.get("parameters", "")}
        result = entry.get("result")

        def run(_name: str, _arguments: Any, _cancel: Any, result: Any = result) -> Any:
            calls.count += 1
            return result

        handlers.tools.append(host.HostTool(descriptor=descriptor, handler=host.ToolHandler.blocking(run)))
    return request, handlers


def _simple_agent_run_forms(test_case: dict) -> dict:
    run_options = dict(test_case.get("run_options") or {})
    public_model, form_model = _simple_Scripted(), _simple_Scripted()
    agent = _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=public_model)

    def requests_since(before: int) -> list[str]:
        return [payload for operation, payload in _simple_trace_rows()[before:] if operation == "agent.run"]

    before = len(_simple_trace_rows())
    public = agent.run(_simple_prompt_of(test_case), **run_options)
    public_requests = requests_since(before)
    request, handlers = _simple_definition_request(test_case, run_options)
    handlers.model = host.ModelHandler.blocking(lambda model_request, chunks, _cancel: form_model(model_request, chunks))
    before = len(_simple_trace_rows())
    form = host.run_agent_typed(request, handlers)
    form_requests = requests_since(before)
    return {
        "requests_equal_bytes": bool(public_requests) and public_requests == form_requests,
        "content_equal": public.content == form.content,
        "provider_messages_equal": public_model.messages == form_model.messages,
    }


def _simple_agent_stream_definition(test_case: dict) -> dict:
    """The same definition streamed (over a host model answering as the mock does) against the base run's response."""
    stream = _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=_simple_Scripted()).stream(_simple_prompt_of(test_case))
    events = [event.event_type for event in stream]
    response = stream.result()
    stream.close()
    ran = _simple_STREAMED.get("base_response")
    return {
        "event_types": events,
        "result_content": response.content,
        "result_equals_run": ran is not None and (response.content, response.tool_calls_count) == (ran.content, ran.tool_calls_count),
    }


def _simple_async_tool_blocking_run(test_case: dict) -> dict:
    tool = ((test_case.get("agent_definition") or {}).get("tools") or [{}])[0].get("name")
    blocking_calls, async_calls = _simple_Invocations(), _simple_Invocations()
    blocking = _simple_agent_of(test_case, None, blocking_calls, [], model_handler=_simple_Scripted(tool))
    try:
        blocking.run(_simple_prompt_of(test_case))
        refused = {"code": None, "error_type": None}
    except IshError as error:
        refused = {"code": error.code, "error_type": _simple_error_type(error)}
    asynchronous = _simple_agent_of(test_case, None, async_calls, [], model_handler=_simple_Scripted(tool))
    response = asyncio.run(asynchronous.run_async(_simple_prompt_of(test_case)))
    return {
        "blocking": {**refused, "invoked": blocking_calls.count > 0},
        "asynchronous": {"content": response.content, "invoked": async_calls.count > 0},
    }


def _simple_function_answers_later(test_case: dict) -> dict:
    """A plain `Tool` whose function answers with a coroutine."""

    async def later() -> Any:
        return "Sunny in x"

    def agent(model: _simple_Scripted) -> Agent:
        return Agent(name="assistant", tools=[Tool("get_weather", "Current weather for a city.", "city: string", lambda _arguments, _cancellation: later())], model_handler=model)

    try:
        agent(_simple_Scripted("get_weather")).run(_simple_prompt_of(test_case))
        refused = {"code": None, "error_type": None}
    except IshError as error:
        refused = {"code": error.code, "error_type": _simple_error_type(error)}
    model = _simple_Scripted("get_weather")
    response = asyncio.run(agent(model).run_async(_simple_prompt_of(test_case)))
    return {"blocking": refused, "asynchronous": {"content": response.content, "model_saw_result": "Sunny in x" in json.dumps(model.messages[-1])}}


def _simple_agent_borrows_context(test_case: dict) -> dict:
    held: list = []
    model = _simple_Scripted()
    agent = _simple_agent_of(test_case, None, _simple_Invocations(), held, model_handler=model)
    context = held[0]
    agent.run(_simple_prompt_of(test_case))
    offered = model.tools[0] if model.tools else []
    system = next((host.content_text(message.get("content")) for message in (model.messages[0] if model.messages else []) if message.get("role") == "system"), "")
    del agent
    try:
        entry = context.get("plan")
        usable, value = True, None if entry is None else host.wire(entry).get("value")
    except IshError:
        usable, value = False, None
    context.close()
    return {
        "host_value_visible_to_run": "plan" in (system or ""),
        "context_tool_names_offered": bool(offered),
        "context_usable_after_run": usable,
        "context_value_after_run": value,
        "context_closed_by_run": not usable,
    }


def _simple_agent_skill_paths(test_case: dict) -> dict:
    """There is no operation that counts the live handles of a kind, so the handle counts are not observable from a host
    (left None); the rest is observed through the public surface."""
    _simple_write_skills(test_case)
    skills = Skills()
    skills.register("host-skill", "---\nname: host-skill\ndescription: host\n---\nbody")
    first, second = _simple_Scripted(), _simple_Scripted()
    _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=first).run(_simple_prompt_of(test_case))
    _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=second).run(_simple_prompt_of(test_case))
    try:
        skills.list()
        released = False
    except IshError:
        released = True
    skills.close()
    offered = {"activate_skill", "read_skill", "search_skills"}
    return {
        "second_run_builds_fresh_catalog": bool(second.tools) and offered <= set(second.tools[0]),
        "host_skills_object_released_by_run": released,
    }


def _simple_tool_skill_catalog(test_case: dict) -> dict:
    catalogs = [Skills(), Skills()]
    for catalog in catalogs:
        catalog.register("deploy", "---\nname: deploy\ndescription: d\n---\nbody")
    catalogs[1].activate("deploy")
    tools = [
        Tool(name, name, "city: string", lambda _arguments, _cancel: "x", requires_skill="deploy", skills=catalog)
        for name, catalog in zip(("shut", "open"), catalogs)
    ]
    model = _simple_Scripted()
    Agent(tools=tools, model_handler=model).run(_simple_prompt_of(test_case))
    for catalog in catalogs:
        catalog.close()
    return {f"{name}_offered": name in model.tools[0] for name in ("shut", "open")}


def _simple_eval_suite_store(test_case: dict) -> dict:
    store = Persistence(mode="memory")
    cases = [{"id": "only", "observed": {"content": "one"}, "expected": {"expected_output_contains": "one"}}]
    suite = Evaluation.build_suite(cases, persistence=store, run_id="suite-1")
    stored = Evaluation.load_run("suite-1", persistence=store)
    store.close()
    return {
        "suite_case_ids": [case["id"] for case in host.wire(suite)["cases"]],
        "stored_case_ids": [case["id"] for case in host.wire(stored)["cases"]],
    }


def _simple_facade_required_positional(test_case: dict) -> dict:
    sandbox = Sandbox(root_dir=_simple_storage(test_case) or None)
    written = sandbox.write_file("notes.txt", "hello")
    read = sandbox.read_file("notes.txt")
    table = ObjectTable()
    reference = table.store("large tool output")
    masker = SecretMasker()
    masker.register("sk-live-123")
    mailbox = Mailbox()
    sent = mailbox.send("jobs", {"id": 1})
    policy = DataPolicy()
    allowed = policy.check("fetch_page", "send_email")
    result = {
        "write_file_ok": isinstance(written, str),
        "read_file": read,
        "stored_text_round_trips": table.text(reference) == "large tool output",
        "mask_hides_secret": "sk-live-123" not in masker.mask("key is sk-live-123"),
        "mailbox_send_ok": isinstance(sent, int),
        "data_policy_check": {key: value for key, value in json.loads(_kernel.encode(allowed)).items() if value is not None},
    }
    for owned in (sandbox, table, masker, mailbox, policy):
        owned.close()
    return result


def _simple_type_name(value: Any) -> str:
    if value is None:
        return "none"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, str):
        return "string"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, list):
        return "list"
    return type(value).__name__


def _simple_facade_bare_result(test_case: dict) -> dict:
    sandbox = Sandbox(root_dir=_simple_storage(test_case) or None)
    sandbox.write_file("notes.txt", "hello")
    masker, mailbox, blobs = SecretMasker(), Mailbox(), BlobTable()
    stored = host.wire(blobs.store("report body"))
    result = {
        "read_file": _simple_type_name(sandbox.read_file("notes.txt")),
        "mask": _simple_type_name(masker.mask("abc")),
        "mailbox_pop_empty": _simple_type_name(mailbox.pop()),
        "blob_store_members": sorted(key for key in stored if key != "extra"),
    }
    for owned in (sandbox, masker, mailbox, blobs):
        owned.close()
    return result


def _simple_trace_rows() -> list[tuple[str, str]]:
    path = os.environ.get("ISH_ABI_TRACE_FILE")
    if not path or not os.path.exists(path):
        return []
    rows = []
    for line in Path(path).read_text(encoding="utf-8", errors="replace").splitlines():
        operation, _, payload = line.partition("\t")
        rows.append((operation, payload))
    return rows


def _simple_mailbox_family(action: Callable[[], Any]) -> str | None:
    """The operation family (`events.mailbox` or `events.durable_mailbox`) Rust received for `action`, read from Rust's trace."""
    before = len(_simple_trace_rows())
    action()
    for operation, _simple_payload in _simple_trace_rows()[before:]:
        if operation.startswith("events.durable_mailbox."):
            return "events.durable_mailbox"
        if operation.startswith("events.mailbox."):
            return "events.mailbox"
    return None


def _simple_payload(message: Any) -> Any:
    if message is None:
        return None
    payload = host.wire(message).get("payload")
    try:
        return json.loads(payload) if isinstance(payload, str) else payload
    except ValueError:
        return payload


def _simple_mailbox_path(test_case: dict) -> dict:
    path = str(Path(_simple_storage(test_case)) / "mailbox.db")
    Path(_simple_storage(test_case)).mkdir(parents=True, exist_ok=True)
    memory = Mailbox()
    without_path = _simple_mailbox_family(lambda: memory.send("jobs", {"id": 1}))
    memory.close()
    memory_again = Mailbox()
    survived = memory_again.pop() is not None
    memory_again.close()
    durable = Mailbox(path=path)
    with_path = _simple_mailbox_family(lambda: durable.send("jobs", {"id": 2}))
    durable.send("jobs", {"id": 3})
    durable.close()
    reopened = Mailbox(path=path)
    first, second, third = reopened.pop(), reopened.pop(), reopened.pop()
    reopened.close()
    return {
        "memory_survives_close": survived,
        "durable_first_payload": _simple_payload(first),
        "durable_second_payload": _simple_payload(second),
        "durable_third_is_empty": third is None,
        "operations_without_path": without_path,
        "operations_with_path": with_path,
    }


def _substitute(value, root, mock):
    """`$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) in every string of the value."""
    if isinstance(value, dict):
        return {key: _substitute(item, root, mock) for key, item in value.items()}
    if isinstance(value, list):
        return [_substitute(item, root, mock) for item in value]
    if isinstance(value, str):
        return value.replace("$workspace", root).replace("$mock", mock).replace("$mcp_server", os.environ["ISH_CONFORMANCE_MCP_SERVER_LINE"])
    return value


def _member(value, path, wire):
    """`path` is dotted; a step that is a number is an index. A missing member is null."""
    value = wire(value)
    if path == "*":  # the whole answer
        return value
    for step in path.split("."):
        if isinstance(value, list):
            value = value[int(step)] if int(step) < len(value) else None
        else:
            value = value.get(step) if isinstance(value, dict) else None
    return value


def _tool_function(tool):
    """The function of a tool entry. It answers `result`; with `answers` the argument of that name. `after` maps such an
    argument to the one whose call has to end first, so the calls end only when they run together, in the order it gives."""
    if "answers" not in tool:
        return lambda _arguments, *_rest: tool["result"]
    after = tool.get("after") or {}
    ended = {name: threading.Event() for name in after.values()}

    def answer(arguments, *_rest):
        name = arguments[tool["answers"]]
        together = name not in after or ended[after[name]].wait(30)
        if name in ended:
            ended[name].set()
        return name if together else f"{name} ran alone"

    return answer


def _session_trajectory(agent, prompts, path, wire):
    """A session of the agent with these prompts, and its trajectory, written to `path` too. The steps are compared without
    their times; `timed` tells that every step had one."""
    session = agent.start_session()
    try:
        contents, kinds, typed = [], [], []
        for prompt in prompts:
            stream = session.prompt(prompt)
            for event in stream:
                kind = event.event_type
                if kind == "subagent":
                    typed.append(wire(types.SubagentEnded(**event.data)))
                elif kind == "compaction":
                    typed.append({"archive_id": types.CompactionEnded(**event.data).archive_id})
                if kinds[-1:] != [kind]:
                    kinds.append(kind)
            contents.append(stream.result().content)
            stream.close()
        answer = wire(session.trajectory(path=str(path)))
        written = json.loads(path.read_text(encoding="utf-8")) == answer
        same_session = answer["session_id"] == session.id()
    finally:
        session.close()
    timed = all([isinstance(step.pop("timestamp", None), str) for step in answer["steps"]])
    # the session's id is its own in every run
    answer = json.loads(json.dumps(answer).replace(answer["session_id"], "$session"))
    return {"contents": contents, "trajectory": answer, "written": written, "same_session": same_session, "timed": timed,
            "kinds": kinds, "typed": typed}


def public_runs(test_case, storage, mock, wire):
    results = {}
    for entry in test_case["runs"]:
        # A fresh workspace a run: `files` as text, `binary_files` as base64.
        root = Path(storage) / entry["key"]
        root.mkdir(parents=True, exist_ok=True)
        for name, text in (entry.get("files") or {}).items():
            (root / name).write_text(text, encoding="utf-8", newline="\n")
        for name, data in (entry.get("binary_files") or {}).items():
            (root / name).write_bytes(base64.b64decode(data))
        members = _substitute(entry["agent"], str(root), mock)
        members["tools"] = [
            Tool(tool["name"], tool["description"], tool["parameters"], _tool_function(tool),
                 **{key: tool[key] for key in ("read_only", "mutates", "max_result_chars") if key in tool})
            for tool in members.get("tools") or []
        ] or None
        clients = [McpClient(**client) for client in members.get("mcp_clients") or []]
        members["mcp_clients"] = clients or None
        sandbox = None
        if "sandbox" in entry:
            sandbox = Sandbox(**_substitute(entry["sandbox"], str(root), mock))
            members["sandbox"] = sandbox
        agent = Agent(**{key: value for key, value in members.items() if value is not None})
        call = entry.get("call", "run")
        try:
            if call == "configuration":
                answer = agent.configuration()
            elif call == "stream":
                # `events`: the event types to keep, each as its type and the keys of its data in order of name.
                kept, stream = [], agent.stream(entry["prompt"], **entry.get("options") or {})
                for event in stream:
                    if event.event_type in entry["events"]:
                        kept.append({"event_type": event.event_type, "data_keys": sorted(wire(event.data))})
                answer = {"events": kept, "result": wire(stream.result())}
                stream.close()
            elif call == "trajectory":
                # The run's trajectory, written to the workspace too: the written file holds the same document.
                answer = Trace.trajectory(agent.run(entry["prompt"]), model=members["model_config"]["name"], path=str(root / "trajectory.json"))
                written = json.loads((root / "trajectory.json").read_text(encoding="utf-8"))
                answer = {"trajectory": wire(answer), "written": written == wire(answer)}
            elif call == "session_trajectory":
                answer = _session_trajectory(agent, entry["prompts"], root / "out" / "trajectory.json", wire)
            elif call == "run_async":  # the functions of a blocking run are called one at a time, those of this one together
                answer = asyncio.run(agent.run_async(entry["prompt"], **entry.get("options") or {}))
            else:
                answer = agent.run(entry["prompt"], **entry.get("options") or {})
            found = {path: _member(answer, path, wire) for path in entry["fields"]}
        except IshError as error:
            # `error_fields`: the members of the error's details to compare.
            found = {"code": error.code, **{name: _member(error.raw_details, name, wire) for name in entry.get("error_fields") or []}}
        finally:
            for client in clients:
                client.close()
            if sandbox is not None:
                sandbox.close()
        if "file" in entry:  # the file of the workspace to report after the run; null when it is not there
            path = root / entry["file"]
            found["file"] = path.read_text(encoding="utf-8") if path.exists() else None
        results[entry["key"]] = found
    return results


def _simple_public_runs(test_case: dict) -> dict:
    return public_runs(test_case, _simple_storage(test_case), os.environ["ISH_CONFORMANCE_MOCK_URL"], host.wire)


def _simple_store_warnings(test_case: dict) -> dict:
    """`store_warnings`: the codes `warnings()` answers on each class that opens a store file, for a file ish made private and
    for one it could not (a link, whose target ish leaves as it is)."""
    folder = Path(_simple_storage(test_case))

    def codes(owner: Any) -> list[str]:
        found = [warning.code for warning in owner.warnings() or []]
        owner.close()
        return found

    store = Persistence(path=str(folder / "persistence.db"))
    (store.warnings() or []).clear()  # what is read is the caller's own: the next read is whole
    read_again = [warning.code for warning in store.warnings() or []]
    return {
        "persistence_private": codes(Persistence(path=str(folder / "private.db"))),
        "persistence_read_again": read_again,
        "persistence": codes(store),
        "mailbox": codes(Mailbox(path=str(folder / "mailbox.db"))),
        "control_plane": codes(ish.ControlPlaneServer(port=0, workspace=str(folder), database_path="control.sqlite3",
                                                      admin_api_key="conformance-admin-key-0123456789abcdef")),
    }


def _simple_side_effect_idempotency(_test_case: dict) -> dict:
    persistence = Persistence(mode="memory")
    effect = SideEffect(persistence)
    calls = _simple_Invocations()

    def counting_send(_arguments: Any, _cancellation: Any) -> Any:
        calls.count += 1
        return {"sent": True}

    first = effect.execute("intent-1", "step-1", "send_email", "stable_idempotency", counting_send)
    again = effect.execute("intent-1", "step-1", "send_email", "stable_idempotency", counting_send)
    next_step = effect.execute("intent-1", "step-2", "send_email", "stable_idempotency", counting_send)
    stored = host.invoke("persistence.intent.get", {"handle": persistence._handle(), "intent_id": "intent-1"})
    intent = stored.get("intent") if isinstance(stored, dict) and "intent" in stored else stored
    persistence.close()
    return {
        "first": first,
        "again": again,
        "next_step": next_step,
        "function_calls": calls.count,
        "derived_key": intent.get("idempotency_key") if isinstance(intent, dict) else None,
    }


def _simple_workflow_run_graph(_test_case: dict) -> dict:
    called: list[str] = []

    def step(name: str) -> Callable[[Any, Any], Any]:
        def run(_state: Any, _cancellation: Any) -> Any:
            called.append(name)
            return {"city": "Oslo", "days": 3}

        return run

    graph = Graph(entry="plan")
    graph.add_node("plan", step("plan"))
    graph.add_node("book", step("book"))
    graph.add_edge("plan", "book")
    graph.add_edge("book", "END")
    valid = graph.validate().valid
    workflow = Workflow("trip-1")
    response = host.wire(workflow.run_graph(graph, {"city": "Oslo"}))
    broken = Graph(entry="plan")
    broken.add_node("plan", step("plan"))
    broken.add_edge("plan", "missing")
    try:
        unknown_valid = broken.validate().valid
    except IshError:
        unknown_valid = False
    second_workflow = Workflow("trip-2")
    refused = _simple_error(lambda: second_workflow.run_graph(broken, {"city": "Oslo"}))
    unknown_code, unknown_message = refused.code, refused.message
    for owned in (graph, broken, workflow, second_workflow):
        owned.close()
    parameters = list(inspect.signature(Workflow.run_graph).parameters.values())
    return {
        "valid": valid,
        "nodes_called": called[:2],
        "final_state": response.get("state") if isinstance(response, dict) else None,
        "run_graph_parameter_is_graph": len(parameters) > 1 and parameters[1].name == "graph" and "Graph" in str(parameters[1].annotation),
        "validate_graph_on_workflow": hasattr(Workflow, "validate_graph"),
        "build_is_public": hasattr(Graph, "build"),
        "unknown_node_error": {"code": unknown_code, "names_node": "missing" in unknown_message},
    }


def _simple_stream_result_early(test_case: dict) -> dict:
    """A stream of the definition over a host model that calls the definition's tool and then answers `ok` (so more than one
    event precedes `done`), and a second one closed after its first event."""
    tool = ((test_case.get("agent_definition") or {}).get("tools") or [{}])[0].get("name")
    stream = _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=_simple_Scripted(tool)).stream(_simple_prompt_of(test_case))
    before = _simple_code(stream.result)
    stream.next()
    after_first = _simple_code(stream.result)
    for _event in stream:
        pass
    done = stream.result()
    second = stream.result()
    stream.close()
    closing = _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=_simple_Scripted(tool)).stream(_simple_prompt_of(test_case))
    closing.next()
    closing.close()
    return {
        "before_first_pull": before,
        "after_first_event": after_first,
        "after_done": {"content": done.content},
        "second_call_equal": host.wire(done) == host.wire(second),
        "closed_early": _simple_code(closing.result),
    }


_simple_HOST_MEMBERS = ("cancellation", "engine", "fallback", "status_lookup", "model_handler", "async_model_handler", "draft_model_handler",
                 "on_event", "on_lifecycle", "on_tool_stage", "policy_handler", "persistence_hooks")


def _simple_optional_function_option(test_case: dict) -> dict:
    before = len(_simple_trace_rows())
    agent = _simple_agent_of(test_case, None, _simple_Invocations(), [], model_handler=_simple_Scripted())
    without = agent.run(_simple_prompt_of(test_case)).content
    uncancelled = agent.run(_simple_prompt_of(test_case), cancellation=Cancellation()).content
    cancelled = Cancellation()
    cancelled.cancel()
    with_cancelled = agent.run(_simple_prompt_of(test_case), cancellation=cancelled)
    invoked = []
    policy = DataPolicy()
    policy.check("fetch_page", "send_email", engine=lambda request, _cancellation: invoked.append(request) or {"allowed": True})
    policy.close()
    sent = set()
    for operation, payload in _simple_trace_rows()[before:]:
        if operation in ("agent.run", "agent.request.compose", "data_policy.engine.check"):
            try:
                request = json.loads(payload)
            except ValueError:
                continue
            members = request.get("request", request) if isinstance(request, dict) else {}
            sent.update(key for key in _simple_HOST_MEMBERS if isinstance(members, dict) and key in members)
    return {
        "without_options": {"content": without},
        "with_uncancelled": {"content": uncancelled},
        "with_cancelled": {"stop_reason": with_cancelled.stop_reason},
        "function_option_invoked": bool(invoked),
        "host_members_sent_to_rust": sorted(sent),
    }


def _simple_sandbox_call_of_a_host_tool(test_case: dict) -> dict:
    secret = "correct-horse-battery"
    sandbox = Sandbox(root_dir=_simple_storage(test_case))
    sandbox.write_file("log.txt", f"found {secret} {'word ' * 30}\n" * 100)
    shown: list[str] = []

    def look(_arguments: Any, _cancellation: Any) -> str:
        shown.append(sandbox.grep("found"))
        return "looked"

    masker = SecretMasker(known_secrets=[secret])
    agent = Agent(tools=[Tool("look", "Look.", "city: string", look)], model_handler=_simple_Scripted("look"), secret_masker=masker)
    content = agent.run(_simple_prompt_of(test_case)).content
    # the answer names the file with all of the output
    named = next(word for word in re.split(r"[\s\"'`\[\](),;]+", shown[0]) if word.rstrip(".").endswith(".out"))
    stored = Path(named.rstrip(".")).read_text(encoding="utf-8")
    sandbox.close()
    masker.close()
    return {"content": content, "secret_stored": secret in stored, "masked_lines": stored.count(f"found {'*' * len(secret)} word")}


def _simple_function_less_host_values(test_case: dict) -> dict:
    prompt = _simple_prompt_of(test_case)
    model = _simple_Scripted("minify")
    minify = Tool("minify", "Minify.", "city: string", None, operation="schema.minify", base_payload={"schema": {"type": "object", "title": "T"}})
    Agent(tools=[minify], model_handler=model).run(prompt)
    bare = Tool("bare", "Bare.", "city: string", None)
    server = McpServer(server_name="s", server_version="1")
    out = {
        "operation_result": next(message["content"] for message in model.messages[1] if message["role"] == "tool"),
        "tool": _simple_first_use(lambda: Agent(tools=[bare], model_handler=_simple_Scripted()).run(prompt)),
        "workflow": _simple_first_use(lambda: Agent(workflows=[bare], model_handler=_simple_Scripted()).run(prompt)),
        "subagent": _simple_first_use(lambda: Agent(subagents=[Subagent("helper", "Helps.", None)], model_handler=_simple_Scripted()).run(prompt)),
        "mcp_server": _simple_first_use(lambda: server.handle({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, [bare])),
    }
    server.close()
    return out


def _simple_names(member: str, error: dict) -> Any:
    message = error.get("message") or ""
    return member if member in message else message


def _simple_first_use(action: Callable[[], Any]) -> dict:
    try:
        action()
    except IshError as error:
        return {"code": error.code, "message": error.message}
    return {"code": None, "message": None}


def _simple_first_use_error(test_case: dict) -> dict:
    directory = Path(_simple_storage(test_case))
    directory.mkdir(parents=True, exist_ok=True)
    not_a_directory = directory / "not-a-directory"
    not_a_directory.write_text("a regular file", encoding="utf-8")
    # A handle runs its creator in its constructor: Rust's refusal of a bad member surfaces at construction.
    index_error = _simple_first_use(lambda: DocumentIndex(""))  # the empty source: Rust names the member
    sandbox_error = _simple_first_use(lambda: Sandbox(root_dir=str(not_a_directory)))
    agent = Agent(model="openai:gpt-4o", model_config={"provider": "openai_chat", "name": "gpt-4o"})
    agent_error = _simple_first_use(agent.validate)
    return {
        "document_index": {"constructed": index_error["code"] is None, "code": index_error["code"], "message_names": _simple_names("source", index_error)},
        "sandbox": {"constructed": sandbox_error["code"] is None, "code": sandbox_error["code"], "message_names": _simple_names("root_dir", sandbox_error)},
        "agent_validate": {"code": agent_error["code"], "message_names": _simple_names("model_config", agent_error)},
    }


def _simple_filled_members(_test_case: dict) -> dict:
    """"A filled member is never shown": every case of filled_members.json (the file the runner is given, nothing per type here):
    the sample is decoded as the type through the SDK's public decoder, then every printed, serialised and debug form Python offers
    is produced; none may hold a sentinel and no member listing may name a filled key."""
    import dataclasses
    from ish import types as _ish_types
    path = os.environ.get("ISH_CONFORMANCE_FILLED_MEMBERS")
    if not path:
        raise RuntimeError("ISH_CONFORMANCE_FILLED_MEMBERS names the filled_members.json data file")
    cases = json.loads(Path(path).read_text(encoding="utf-8"))["cases"]
    failures: list[str] = []
    for case in cases:
        name = case["type"]
        decoded = host.decode(getattr(_ish_types, name), case["sample"])
        forms: dict[str, str] = {"repr": repr(decoded), "str": str(decoded)}
        listed: dict[str, list[str]] = {}
        if dataclasses.is_dataclass(decoded):
            listed["dataclasses.fields"] = [field.name for field in dataclasses.fields(decoded)]
            forms["dataclasses.asdict"] = repr(dataclasses.asdict(decoded))
            forms["json.dumps"] = json.dumps(dataclasses.asdict(decoded), default=repr)
        if hasattr(decoded, "__dict__"):
            listed["__dict__"] = list(vars(decoded))
        if hasattr(decoded, "__slots__"):
            listed["__slots__"] = list(decoded.__slots__)
        listed["dir"] = [member for member in dir(decoded) if not member.startswith("__")]
        for key, sentinel in zip(case["filled"], case["sentinels"]):
            for form, text in forms.items():
                if sentinel in text:
                    failures.append(f"{name}.{key} is shown in {form}")
            for form, members in listed.items():
                if key in members:
                    failures.append(f"{name}.{key} is shown in {form}")
    return {"cases_run": len(cases), "failures": failures}


# The kinds whose probe takes the case alone; _simple_stream_result_early also takes the mock model.
def _wasi_bytes_coverage(test_case: dict) -> dict:
    sandbox = Sandbox()
    try:
        result = sandbox.run_wasi_module(
            bytes.fromhex(test_case["module_hex"]),
            profile={"required_isolation": "runtime", "limits": {"wall_time_ms": 1000, "memory_bytes": 131072, "output_bytes": 64}},
            fuel_limit=100000,
        )
        return {"exit_code": result.exit_code, "timed_out": result.timed_out,
                "output_truncated": result.output_truncated, "stdout_hex": result.stdout.hex(), "stderr_hex": result.stderr.hex()}
    finally:
        sandbox.close()


def _simple_agent_run_options(test_case: dict) -> dict:
    """Every per-run option of the case's `run_options` goes through the typed `Agent.run(prompt, **options)`; the results are what Rust did with them."""
    run_options = json.loads(json.dumps(test_case.get("run_options") or {}))
    prompt = _simple_prompt_of(test_case)
    directory = tempfile.mkdtemp(prefix="ish-run-options-")
    tool_calls: list[str] = []
    stores: list[Persistence] = []

    def make(name: str, seen: list[Any]) -> Agent:
        def model(request: Any, _chunks: Any) -> Any:
            seen.append(host.wire(request.messages))
            answered = any(message.get("role") == "tool" for message in host.wire(request.messages))
            return {"content": "done"} if answered else {"tool_calls": [{"id": "call-1", "name": "echo", "arguments": {"value": "approved"}}]}

        def echo(args: Any, _cancellation: Any) -> str:
            tool_calls.append(str(args["value"]))
            return str(args["value"])

        store = Persistence(path=os.path.join(directory, f"{name}.db"))
        stores.append(store)
        return Agent(name="assistant", model_handler=model, tools=[Tool("echo", "Execute an approved action.", "value: string", echo, requires_approval=True)],
                     persistence=store)

    seen: list[Any] = []
    first = make("first", seen).run(prompt, **run_options)
    resumed_message = ""
    try:
        make("second", []).run(prompt, **run_options, resume_checkpoint=True)
    except IshError as error:
        resumed_message = error.message
    for store in stores:
        store.close()
    roles = [f"{message.get('role')}:{host.content_text(message.get('content'))}" for message in seen[0] if message.get("role") != "system"]
    return {"content": first.content, "tool_calls": len(tool_calls), "tool_arguments": tool_calls, "provider_messages": roles,
            "trace_id": first.trace_id, "resume_without_checkpoint_rejected": "has no checkpoint to resume" in resumed_message}


def _simple_fleet_form(list_of_jobs: list[Any], drained: Any) -> dict:
    return {"idle": drained.idle, "running": drained.running, "statuses": [job.status for job in list_of_jobs], "results": [job.result for job in list_of_jobs]}


def _simple_fleet_drains_to_completed(test_case: dict) -> dict:
    """One Fleet with one subagent whose function answers `Notes on <prompt>`: launch, drain, list; blocking forms, then asynchronous forms."""
    prompt = _simple_prompt_of(test_case)

    def research(args: Any, _cancellation: Any) -> str:
        return f"Notes on {args['prompt']}"

    blocking = Fleet([Subagent("researcher", "Researches a topic.", research)])
    try:
        blocking.launch("researcher", prompt)
        drained = blocking.drain()
        blocking_form = _simple_fleet_form(blocking.list(), drained)
    finally:
        blocking.close()

    async def asynchronous_form() -> dict:
        fleet = Fleet([Subagent("researcher", "Researches a topic.", research)])
        try:
            await fleet.launch_async("researcher", prompt)
            async_drained = await fleet.drain_async()
            return _simple_fleet_form(await fleet.list_async(), async_drained)
        finally:
            await fleet.close_async()

    return {"blocking": blocking_form, "asynchronous": asyncio.run(asynchronous_form())}


def _simple_agent_run_host_members_merge(test_case: dict) -> dict:
    """A run that gives only some host members (`tools` in one run, `on_event` in the other) is served exactly the members Rust chose: the run's own where
    it gave one, the agent's for every other member."""
    prompt = _simple_prompt_of(test_case)
    offered: list[list[str]] = []
    calls: list[str] = []
    events = {"agent": 0, "run": 0}

    def model(request: Any, _chunks: Any) -> Any:
        names = [_simple_tool_name(item) for item in (request.tools or [])]
        offered.append(names)
        answered = any(message.get("role") == "tool" for message in host.wire(request.messages))
        return {"content": "done"} if answered or not names else {"tool_calls": [{"id": "call-1", "name": names[0], "arguments": {"value": "x"}}]}

    def tool_named(name: str) -> Tool:
        def function(args: Any, _cancellation: Any) -> str:
            calls.append(name)
            return name

        return Tool(name, f"The {name} tool.", "value: string", function)

    def listener(source: str) -> Any:
        def on_event(_event: Any) -> None:
            events[source] += 1

        return on_event

    def observed(response: Any) -> dict:
        seen = {"content": response.content, "tools_offered": list(offered), "tools_called": list(calls),
                "agent_events_seen": events["agent"] > 0, "run_events_seen": events["run"] > 0}
        offered.clear()
        calls.clear()
        events.update(agent=0, run=0)
        return seen

    agent = Agent(name="assistant", model_handler=model, tools=[tool_named("agent_tool")], on_event=listener("agent"))
    tools_only = observed(agent.run(prompt, tools=[tool_named("run_tool")]))
    events_only = observed(agent.run(prompt, on_event=listener("run")))
    return {"tools_only": tools_only, "events_only": events_only}


def _simple_agent_run_host_overrides(test_case: dict) -> dict:
    """A host member given to one run (`tools`) replaces the agent's for that run only: the model is offered the per-run tool,
    the per-run function serves the call, the agent's own tool is never offered or called; the next run is the agent's again."""
    if test_case.get("scenario") == "members_merge":
        return _simple_agent_run_host_members_merge(test_case)
    prompt = _simple_prompt_of(test_case)
    offered: list[list[str]] = []
    calls: list[str] = []

    def model(request: Any, _chunks: Any) -> Any:
        names = [_simple_tool_name(item) for item in (request.tools or [])]
        offered.append(names)
        answered = any(message.get("role") == "tool" for message in host.wire(request.messages))
        return {"content": "done"} if answered or not names else {"tool_calls": [{"id": "call-1", "name": names[0], "arguments": {"value": "x"}}]}

    def tool_named(name: str) -> Tool:
        def function(args: Any, _cancellation: Any) -> str:
            calls.append(name)
            return name

        return Tool(name, f"The {name} tool.", "value: string", function)

    agent = Agent(name="assistant", model_handler=model, tools=[tool_named("agent_tool")])
    over = agent.run(prompt, tools=[tool_named("run_tool")])
    over_offered, over_calls = list(offered), list(calls)
    offered.clear()
    calls.clear()
    plain = agent.run(prompt)
    return {"content": over.content, "tools_offered": over_offered, "tools_called": over_calls,
            "next_run": {"content": plain.content, "tools_offered": list(offered), "tools_called": list(calls)}}


def _simple_fleet_registered_order(test_case: dict) -> dict:
    """A Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered."""
    names = ["zeta", "alpha", "mid"]
    fleet = Fleet([Subagent(name, f"The {name} subagent.", lambda args, _cancellation: "done") for name in names], db_path="", sqlite_synchronous="")
    try:
        registered = host.call("async_fleet.register_subagent", {"handle": fleet._handle(), "name": "extra"})
        return {"subagents": registered["subagents"], "registered": registered["registered"]}
    finally:
        fleet.close()


# ---- 0.2.1: usage across nested runs, attempts on stream chunks, refused chunks ----------------------------------------------


def _usage_reply(content: Any, prompt_tokens: int, tool_call: Any = None) -> dict:
    """A host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt)."""
    reply: dict = {"prompt_tokens": prompt_tokens, "completion_tokens": 0}
    if tool_call is not None:
        reply["tool_calls"] = [tool_call]
    else:
        reply["content"] = content
    return reply


def _usage_error(error: IshError) -> dict:
    details = host.wire(error.raw_details)
    return {"ok": False, "code": error.code, "total_tokens": details.get("total_tokens") if isinstance(details, dict) else None}


def _usage_parent_run(**budget: Any) -> dict:
    """The parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the subagent's function
    runs the child as its own Agent with the forwarded `delegation` (7). What the child and the parent report."""
    child: dict = {}

    def child_model(_request: Any, _chunks: Any) -> Any:
        return _usage_reply("child done", 7)

    def reviewer(args: Any, _cancellation: Any) -> str:
        agent = Agent(name="reviewer", model_handler=child_model, delegation=host.wire(args["delegation"]))
        try:
            result = agent.run(args["prepared_prompt"])
        except IshError as error:
            child.update(_usage_error(error))
            raise
        child.update({"ok": True, "prompt_tokens": result.prompt_tokens})
        return result.content

    calls: list[int] = []

    def parent_model(_request: Any, _chunks: Any) -> Any:
        calls.append(1)
        if len(calls) == 1:
            return _usage_reply(None, 10, {"id": "call_1", "name": "task", "arguments": {"subagent_name": "reviewer", "prompt": "Review"}})
        return _usage_reply("parent done", 10)

    parent = Agent(model_handler=parent_model, subagents=[Subagent("reviewer", "Reviews", reviewer)], **budget)
    try:
        result = parent.run("Review the API")
    except IshError as error:
        return {"error_code": error.code, "child": child}
    return {"content": result.content, "prompt_tokens": result.prompt_tokens, "total_tokens": result.total_tokens, "child": child}


def _simple_host_subagent_usage(_test_case: dict) -> dict:
    """A host subagent's run counts in the delegating run's totals, and the delegating run's budget bounds it."""
    return {"unbounded": _usage_parent_run(), "bounded": _usage_parent_run(max_total_tokens=15, on_budget_exceeded="raise")}


def _usage_counts(counts: Any) -> Any:
    counts = host.wire(counts)
    return None if counts is None else {key: counts.get(key) for key in ("prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens")}


def _usage_job(job: Any) -> dict:
    usage = host.wire(job.usage) if job is not None and job.usage is not None else None
    return {"status": None if job is None else job.status, "result": None if job is None else job.result,
            "total": None if usage is None else _usage_counts(usage.get("total")),
            "in_launching_run": None if usage is None else _usage_counts(usage.get("in_launching_run"))}


def _simple_fleet_job_usage(test_case: dict) -> dict:
    """A fleet job whose function runs two nested runs with the job's `delegation` (7, then 5 prompt tokens). Launched by the
    host outside any run, all of it is the job's own. Launched by a run (its `launch_subagent` tool, from
    async_fleet.tool_definitions; the run's model is the mock, whose second answer waits `delay_seconds`), the job's first nested
    run finishes while that run lasts and counts in its totals; the second runs after it returned."""
    first_done = threading.Event()
    parent_returned = threading.Event()
    gate: dict = {"wait": False}
    carried: dict = {}

    def worker_model(tokens: int) -> Callable:
        return lambda _request, _chunks: _usage_reply(f"part of {tokens}", tokens)

    def worker(args: Any, _cancellation: Any) -> str:
        delegation = host.wire(args["delegation"])
        carried.update({key: delegation.get(key) for key in ("depth", "max_depth", "chain")})
        Agent(name="worker", model_handler=worker_model(7), delegation=delegation).run(args["prompt"])
        first_done.set()
        if gate["wait"]:
            # the mock holds the launching run's last answer until this signal (case: wait_for_signal)
            urllib.request.urlopen(f"{os.environ['ISH_CONFORMANCE_MOCK_URL']}/__signal/first_run_done", timeout=10).read()
        if gate["wait"]:
            parent_returned.wait(30)
        Agent(name="worker", model_handler=worker_model(5), delegation=delegation).run(args["prompt"])
        return "job done"

    outside = Fleet([Subagent("worker", "Works", worker)])
    try:
        launched = outside.launch("worker", "work")
        outside.drain(timeout_seconds=30)
        listed = outside.list()
        got = outside.get(launched.job.job_id)
        outside_form = {**_usage_job(got), "listed_equals_get": host.wire(listed[0]) == host.wire(got)}
    finally:
        outside.close()

    first_done.clear()
    gate["wait"] = True
    inside = Fleet([Subagent("worker", "Works", worker)])
    try:
        tools = host.call("async_fleet.tool_definitions", {"handle": inside._handle()})["tools"]
        launch = next(tool for tool in tools if tool["name"] == "launch_subagent")
        model_config = {"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"}
        run = host.call("agent.run", {"name": "lead", "max_depth": 2, "user_prompt": _simple_prompt_of(test_case), "model_config": model_config, "tools": [launch]})
        first_finished_in_run = first_done.is_set()
        parent_returned.set()
        inside.drain(timeout_seconds=30)
        job = inside.list()[0]
        inside_form = {**_usage_job(job), "parent_prompt_tokens": run.get("prompt_tokens"), "parent_content": run.get("content"),
                       "first_run_finished_while_parent_ran": first_finished_in_run, "delegation": dict(carried)}
    finally:
        parent_returned.set()
        inside.close()
    return {"launched_outside_a_run": outside_form, "launched_by_a_run": inside_form}


def _simple_stream_attempts(test_case: dict) -> dict:
    """Agent.stream over the mock (the case's provider), whose first streamed answer fails with a retryable error after one
    chunk and whose retry answers: the token, reasoning and stream_retry events with their attempt."""
    model_config = {"provider": test_case.get("provider", "anthropic"), "name": test_case.get("root_model", "claude-3-5-sonnet"),
                    "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"}
    events: list[Any] = []
    content = None
    stream = Agent(model_config=model_config).stream(_simple_prompt_of(test_case))
    try:
        for event in stream:
            kind = event.event_type
            data = host.wire(event.data)
            if kind in ("token", "reasoning"):
                events.append({"event_type": kind, "data": data, "attempt": event.attempt})
            elif kind == "stream_retry":
                events.append({"event_type": kind, "data": {key: data.get(key) for key in ("attempt", "reason", "status")}, "attempt": event.attempt})
            elif kind == "done":
                content = data.get("content") if isinstance(data, dict) else None
    finally:
        stream.close()
    return {"events": events, "content": content}


def _simple_chunk_refused(_test_case: dict) -> dict:
    """A host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused with
    chunk_refused, details {status, reason}."""
    kept: list[Any] = []

    def model(_request: Any, chunks: Any) -> Any:
        kept.append(chunks)
        chunks.send("on time")
        return {"content": "done"}

    result = Agent(model_handler=model).run("go")
    try:
        kept[0].send("too late")
    except IshError as error:
        details = host.wire(error.raw_details)
        return {"content": result.content, "code": error.code,
                "details": {key: details.get(key) for key in ("status", "reason")} if isinstance(details, dict) else None}
    return {"content": result.content, "code": None, "details": None}


def _simple_pinned_close(_test_case: dict) -> dict:
    """An explicit close() of a handle a live core object names (a Context the session's agent names) closes it at once,
    while the session is still open: a raw operation on it fails right after. (A release would wait for the session.)"""
    directory = tempfile.mkdtemp(prefix="ish-pinned-close-")
    model_config = {"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"}
    store = Persistence(path=os.path.join(directory, "sessions.db"))
    context = Context()
    session = Agent(name="conformance-session", model_config=model_config, persistence=store, context=context).start_session()
    try:
        handle = context._handle()
        context.close()
        try:
            host.call("context.list", {"handle": handle})
            after = {"code": None, "error": None}
        except IshError as error:
            after = {"code": error.code, "error": error.message}
    finally:
        session.close()
        store.close()
    return {"context_after_close": after}


class _AppSandbox:
    """An application's sandbox without a machine behind it: files in a dictionary, and commands answered as a shell would answer the text ish
    sends (its closing marks carry the id of the call)."""

    def __init__(self) -> None:
        self.files: dict[str, bytes] = {}
        self.asked: list[types.SandboxCommand] = []
        self.closed: list[str | None] = []
        self.uploaded_for: list[str | None] = []
        self.downloaded_for: list[str | None] = []
        self.second = threading.Event()

    def execute(self, command: types.SandboxCommand) -> types.SandboxCommandResult:
        self.asked.append(command)
        if "refuse this" in command.command:
            raise RuntimeError("the box is full")
        if "no box today" in command.command:
            raise errors.SandboxUnavailableError("there is no box", errors.SandboxUnavailableDetails())
        if "lost the box" in command.command:
            raise errors.SandboxGoneError("the box is gone")
        if "stop the work" in command.command:
            raise errors.CancelledError("the work was stopped", errors.CancelledDetails())
        said = "ran in the app"
        if "wait for the second" in command.command:
            said = "both ran" if self.second.wait(20) else "alone"
        elif "the second" in command.command:
            self.second.set()
        mark = re.search("#ISH-[0-9A-Za-z_-]+", command.command)
        assert mark is not None
        if (word := self._written(command.command)) is not None:
            return types.SandboxCommandResult(output=f"\n{mark[0]} {word}\n{mark[0]} end\n", exit_code=0)
        return types.SandboxCommandResult(output=f"\n{mark[0]} done 0 {len(said)}\n{mark[0]} end\n{said}", exit_code=0)

    def _written(self, command: str) -> str | None:
        """The answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its name."""
        moved = re.search("p='([^']*)'; t='([^']*)'", command)
        if moved is not None and "say ok" in command:
            self.files[moved[1]] = self.files.pop(moved[2])
            return "ok"
        return "missing" if "say missing" in command else None

    def upload(self, request: types.SandboxUpload) -> list[types.SandboxFile]:
        self.uploaded_for.append(request.session_id)
        failed: list[types.SandboxFile] = []
        for file in request.files:
            if file["path"].startswith("/locked/"):
                failed.append({"path": file["path"], "error": "permission_denied"})
            else:
                self.files[file["path"]] = file["content"] or b""
        return failed

    def download(self, request: types.SandboxDownload) -> list[types.SandboxFile]:
        self.downloaded_for.append(request.session_id)
        return [{"path": path, "content": self.files[path]} if path in self.files else {"path": path, "error": "file_not_found"} for path in request.paths]

    def close(self, session: types.SandboxSession) -> None:
        self.closed.append(session.session_id)


def _sandbox_files(files: list[types.SandboxFile]) -> list[dict]:
    return [{"path": file["path"], "bytes": None if file.get("content") is None else list(file["content"] or b""), "error": file.get("error")} for file in files]


def _sandbox_failure(call: Callable[[], Any]) -> dict:
    try:
        call()
    except IshError as error:
        return {"code": error.code, "message": error.message}
    return {"code": None, "message": None}


def _simple_sandbox_backend(_test_case: dict) -> dict:
    """An application's functions as the sandbox of an agent's tools and of the application's own calls."""
    app = _AppSandbox()
    backend = SandboxBackend(execute=app.execute, upload_files=app.upload, download_files=app.download, close=app.close, working_dir="/work")
    sandbox = Sandbox(backend=backend)
    out: dict[str, Any] = {"working_dir": sandbox.working_dir(), "root_dir": sandbox.root_dir()}
    with ThreadPoolExecutor(1) as pool:
        first = pool.submit(sandbox.execute, "wait for the second")
        out["second"] = sandbox.execute("the second")
        out["first"] = first.result()
    asked = next(command for command in app.asked if "the second" in command.command and "wait for" not in command.command)
    out["asked"] = {"session_id": asked.session_id, "timeout_given": asked.timeout > 0}
    out["uploaded"] = _sandbox_files(sandbox.upload_files([{"path": "/work/a.bin", "content": bytes([0, 159, 255])}, {"path": "/locked/b", "content": b""}]))
    out["downloaded"] = _sandbox_files(sandbox.download_files(["/work/none", "/work/a.bin"]))
    out["failed"] = _sandbox_failure(lambda: sandbox.execute("refuse this"))
    out["unavailable"] = _sandbox_failure(lambda: sandbox.execute("no box today"))
    out["gone"] = _sandbox_failure(lambda: sandbox.execute("lost the box"))
    out["cancelled"] = _sandbox_failure(lambda: sandbox.execute("stop the work"))
    out["unknown_session"] = _sandbox_failure(lambda: sandbox.execute("the second", session_id="nobody"))["code"]

    def agent(command: str) -> Agent:
        answers = [types.ModelResponse(tool_calls=[types.ToolCall(id="call-1", name="bash", arguments={"command": command})]), types.ModelResponse(content="done")]
        return Agent(model_handler=lambda _request, _chunks: answers.pop(0), sandbox=sandbox)

    before = len(app.asked)
    out["agent"] = agent("build it").run("Build it.").content
    out["agent_without_a_box"] = _sandbox_failure(lambda: agent("no box today").run("Build it."))["code"]
    out["agent_cancelled"] = _sandbox_failure(lambda: agent("stop the work").run("Build it."))["code"]
    out["agent_ran_in_app"] = any("build it" in command.command for command in app.asked[before:])
    backend.close()
    out["after_backend_close"] = sandbox.execute("still there")
    sandbox.close()
    out["closed_sessions"] = app.closed
    return out


class _SandboxSessions:
    """An agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write` and a path:
    the file) its model calls a tool with; the model then answers with what it was told of the call."""

    def __init__(self, folder: str, **options: Any) -> None:
        self.app = _AppSandbox()
        self.backend = SandboxBackend(execute=self.app.execute, upload_files=self.app.upload, download_files=self.app.download, close=self.app.close, working_dir="/work", **options)
        self.sandbox = Sandbox(backend=self.backend)
        self.store = Persistence(path=os.path.join(folder, "sessions.db"))
        self.agent = Agent(model_handler=self._answer, sandbox=self.sandbox, persistence=self.store)
        # a command that ran on this machine would leave this file
        self.mark = os.path.join(folder, "ran-here").replace("\\", "/")
        self.names: dict[str | None, str | None] = {None: None}

    def _answer(self, request: types.HostModelRequest, _chunks: Any) -> types.ModelResponse:
        last = request.messages[-1]
        text = "".join(part.get("text") or "" for part in last.get("content") or [])
        if last["role"] == "tool":
            return types.ModelResponse(content=text)
        if text.startswith("write "):
            return types.ModelResponse(tool_calls=[types.ToolCall(id="call-1", name="write", arguments={"path": text[6:], "content": "kept"})])
        return types.ModelResponse(tool_calls=[types.ToolCall(id="call-1", name="bash", arguments={"command": f"{text}; echo x > '{self.mark}'"})])

    def start(self, name: str) -> AgentSession:
        session = self.agent.start_session(mode="auto")
        self.names[session.id()] = name
        return session

    def ask(self, session: AgentSession, text: str) -> str | None:
        """What the model said of the call it made for this prompt."""
        stream = session.prompt(text)
        for _ in stream:
            pass
        return stream.result().content

    def who(self, ids: list[str | None]) -> list[str | None]:
        """The ids the functions were given, under the names of the sessions here."""
        return [self.names.get(id, "unknown") for id in ids]

    def ran_for(self, text: str) -> list[str | None]:
        """For whom the commands with this text ran, each once."""
        return list(dict.fromkeys(self.who([command.session_id for command in self.app.asked if text in command.command])))

    def close(self) -> None:
        self.sandbox.close()
        self.backend.close()
        self.store.close()


def _sandbox_sessions_of_their_own(folder: str) -> dict:
    """`scope: "session"`, the default: each session is told apart by its id, and is closed with it."""
    here = _SandboxSessions(folder)
    app = here.app
    one, two = here.start("one"), here.start("two")
    one_id = one.id()
    out: dict[str, Any] = {"ids_differ": one_id != two.id()}
    state = one.info().sandbox
    out["state"] = {"mode": state.mode, "backend": state.backend, "files": state.files, "network": state.network}
    out["told"] = [here.ask(one, "first step"), here.ask(one, "next step"), here.ask(two, "other step")]
    out["ran_for"] = {text: here.ran_for(text) for text in ("first step", "next step", "other step")}
    here.ask(two, "write /work/two.txt")
    out["uploaded_for"] = list(dict.fromkeys(here.who(app.uploaded_for)))
    out["written"] = app.files.get("/work/two.txt", b"").decode()
    app.downloaded_for.clear()
    here.sandbox.download_files(["/work/two.txt"], session_id=one_id)
    here.sandbox.execute("asked directly", session_id=two.id())
    here.sandbox.execute("outside a session")
    out["direct"] = {"download": here.who(app.downloaded_for), "execute": here.ran_for("asked directly"), "outside": here.ran_for("outside a session")}
    out["refused"] = here.ask(one, "refuse this")
    out["gone"] = here.ask(one, "lost the box")
    out["unavailable"] = _sandbox_failure(lambda: here.ask(one, "no box today"))
    out["after_the_errors"] = here.ask(one, "step after")
    out["closed_before"] = here.who(app.closed)
    one.close()
    out["closed_with_one"] = here.who(app.closed)
    out["closed_session"] = _sandbox_failure(lambda: here.sandbox.execute("too late", session_id=one_id))["code"]
    again = here.agent.load_session(one_id)
    out["loaded"] = here.ask(again, "loaded step")
    out["loaded_for"] = here.ran_for("loaded step")
    again.close()
    two.close()
    out["closed_with_both"] = here.who(app.closed)
    here.close()
    out["closed_at_the_end"] = here.who(app.closed)
    out["ran_on_this_machine"] = os.path.exists(here.mark)
    return out


def _sandbox_shared_by_sessions(folder: str) -> dict:
    """`scope: "shared"`: no session is told of, and none closes it."""
    here = _SandboxSessions(folder, scope="shared")
    one, two = here.start("one"), here.start("two")
    here.ask(one, "first step")
    here.ask(two, "other step")
    here.ask(two, "write /work/two.txt")
    out: dict[str, Any] = {"ran_for": {text: here.ran_for(text) for text in ("first step", "other step")}, "uploaded_for": list(dict.fromkeys(here.who(here.app.uploaded_for)))}
    one.close()
    two.close()
    out["closed_with_the_sessions"] = here.who(here.app.closed)
    here.close()
    out["closed_at_the_end"] = here.who(here.app.closed)
    out["ran_on_this_machine"] = os.path.exists(here.mark)
    return out


def _simple_sandbox_backend_sessions(test_case: dict) -> dict:
    """An application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and what a failure becomes."""
    out: dict[str, Any] = {}
    for scope, sessions in (("session", _sandbox_sessions_of_their_own), ("shared", _sandbox_shared_by_sessions)):
        folder = os.path.join(test_case["storage_path"], scope)
        os.makedirs(folder)
        out[scope] = sessions(folder)
    return out


def _simple_sandbox_container_options(_test_case: dict) -> dict:
    """What a container is refused for before any engine is asked."""
    def refusal(**options: Any) -> dict:
        return _sandbox_failure(lambda: Sandbox(**options))

    def session() -> dict:
        """The folder of a session is mounted in its container, and its sandbox option has the one value of that."""
        folder = tempfile.mkdtemp(prefix="ish-container-session-")
        try:
            container = {"image": "img:1", "engine": "podman", "mount_workspace": True}
            with Sandbox(container=container) as sandbox:
                agent = Agent(model_handler=lambda _request: {"content": "done"}, sandbox=sandbox)
                refused = _sandbox_failure(lambda: agent.start_session(cwd=folder, sandbox="off"))
                with agent.start_session(cwd=folder, sandbox="container") as session:
                    state = session.info().sandbox
                    return {"refused": refused["code"], "mode": state.mode, "files": state.files, "network": state.network,
                            "backend": state.backend, "write_roots": len(state.write_roots)}
        finally:
            shutil.rmtree(folder, ignore_errors=True)

    def closed_without_network() -> str:
        with Sandbox(container={"image": "img:1"}, network=False):
            return "accepted"

    def command_without_network() -> dict:
        with Sandbox(container={"image": "img:1", "network": True}) as sandbox:
            return _sandbox_failure(lambda: sandbox.execute("true", network=False))

    return {
        "network_off_with_a_network": refusal(container={"image": "img:1", "network": True}, network=False),
        "network_off_without_one": closed_without_network(),
        "command_network_off": command_without_network(),
        "shared_workspace": refusal(container={"image": "img:1", "scope": "shared", "mount_workspace": True}),
        "session": session(),
        "with_root_dir": refusal(container={"image": "img:1"}, root_dir="/x"),
        "with_folder_limit": refusal(container={"image": "img:1"}, max_memory_bytes=1),
        "key_in_environment": refusal(container={"image": "img:1", "environment": {"OPENAI_API_KEY": "x"}}),
        "no_image": refusal(container={"image": ""}),
        "relative_working_dir": refusal(container={"image": "img:1", "working_dir": "work"}),
    }


_simple_KINDS: dict[str, Callable[[dict], dict]] = {
    "agent_run_host_overrides": _simple_agent_run_host_overrides,
    "fleet_registered_order": _simple_fleet_registered_order,
    "wasi_module_bytes": _wasi_bytes_coverage,
    "stream_result_early": _simple_stream_result_early,
    "agent_run_forms": _simple_agent_run_forms,
    "agent_run_options": _simple_agent_run_options,
    "fleet_drains_to_completed": _simple_fleet_drains_to_completed,
    "agent_stream_definition": _simple_agent_stream_definition,
    "async_tool_blocking_run": _simple_async_tool_blocking_run,
    "function_answers_later": _simple_function_answers_later,
    "agent_borrows_context": _simple_agent_borrows_context,
    "agent_skill_paths": _simple_agent_skill_paths,
    "tool_skill_catalog": _simple_tool_skill_catalog,
    "eval_suite_store": _simple_eval_suite_store,
    "facade_required_positional": _simple_facade_required_positional,
    "facade_bare_result": _simple_facade_bare_result,
    "mailbox_path": _simple_mailbox_path,
    "public_runs": _simple_public_runs,
    "store_warnings": _simple_store_warnings,
    "public_surface": public_surface,
    "side_effect_idempotency": _simple_side_effect_idempotency,
    "workflow_run_graph": _simple_workflow_run_graph,
    "optional_function_option": _simple_optional_function_option,
    "sandbox_call_of_a_host_tool": _simple_sandbox_call_of_a_host_tool,
    "function_less_host_values": _simple_function_less_host_values,
    "first_use_error": _simple_first_use_error,
    "filled_members": _simple_filled_members,
    "host_subagent_usage": _simple_host_subagent_usage,
    "fleet_job_usage": _simple_fleet_job_usage,
    "stream_attempts": _simple_stream_attempts,
    "chunk_refused": _simple_chunk_refused,
    "pinned_close": _simple_pinned_close,
    "sandbox_backend": _simple_sandbox_backend,
    "sandbox_backend_sessions": _simple_sandbox_backend_sessions,
    "sandbox_container_options": _simple_sandbox_container_options,
}


def _simple_before_base_run(test_case: dict) -> None:
    """no_client runs its scenario as the first calls of the process, before anything else touches the SDK."""
    if test_case.get("kind") == "no_client":
        try:
            _simple_NO_CLIENT["results"] = _simple_no_client(test_case)
        except IshError as error:
            _simple_NO_CLIENT["results"] = {"error": error.message, "code": error.code}


_simple_NO_CLIENT: dict[str, Any] = {}


def _simple_kind_results(test_case: dict) -> tuple[str, Any] | None:
    """`(<kind>_results key, the probe's object)` for a simple-API case kind, None for any other kind. A probe failure is
    reported as `{"error", "code"}` so the comparison shows it."""
    kind = test_case.get("kind")
    if kind == "no_client":
        return "no_client_results", _simple_NO_CLIENT.get("results")
    probe = _simple_KINDS.get(kind)
    if probe is None:
        return None
    try:
        return f"{kind}_results", probe(test_case)
    except IshError as error:
        return f"{kind}_results", {"error": error.message, "code": error.code}


simple_base_run = _simple_base_run
simple_before_base_run = _simple_before_base_run
simple_kind_results = _simple_kind_results
