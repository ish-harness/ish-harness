"""The facade and surface probes of the Python conformance runner (the port of sdks/conformance/rust/src/main.rs from the
top through restored_surface_results): workflow graph/callback probes, the facade-method, facade-surface,
observability/MCP facade and restored-surface cases.
"""

from __future__ import annotations

import json
import shlex
import os
import pathlib
import tempfile
import threading
import urllib.request
import uuid
from typing import Any, Callable

from ish import DataPolicy, Persistence
from ish import types as T
from ish.errors import IshError

import python_host
from python_host import InvokeError, ToolHandler, invoke, to_json, tool_handler, typed
from python_agent_host import (  # noqa: F401  (re-exported utilities shared with the other pieces)
    TempDirGuard,
    canonical_json,
    env_str,
    invoke_failed,
    now_ns,
    now_secs,
    unique_temp_dir,
)


# ---- JSON helpers (Rust's `value["a"]["b"]`, Null when absent) -------------------------------------------------------


def _at(value: Any, *path: Any) -> Any:
    """`value[path...]` as serde_json indexes it: None when a member or an index is absent."""
    for key in path:
        if isinstance(key, int) and isinstance(value, list):
            value = value[key] if 0 <= key < len(value) else None
        elif isinstance(value, dict):
            value = value.get(key)
        else:
            return None
    return value


def _str(value: Any) -> str:
    """`value.as_str().unwrap_or_default()`."""
    return value if isinstance(value, str) else ""


def _list(value: Any) -> list:
    """`value.as_array().cloned().unwrap_or_default()`."""
    return value if isinstance(value, list) else []


def _err(action: Callable[[], Any]) -> InvokeError | None:
    """`action().err()`."""
    try:
        action()
    except InvokeError as error:
        return error
    return None


def _is_err(action: Callable[[], Any]) -> bool:
    return _err(action) is not None


def _code(action: Callable[[], Any]) -> str | None:
    """`action().err().and_then(|error| error.code)`."""
    error = _err(action)
    return None if error is None else error.code


# ---- workflow probes -------------------------------------------------------------------------------------------------


class WorkflowGraphProbeState:
    def __init__(self) -> None:
        self.calls: dict[str, int] = {}
        self.lock = threading.Lock()


class WorkflowCallbackStepProbeState:
    def __init__(self) -> None:
        self.calls = 0
        self.lock = threading.Lock()


def workflow_callback_step_probe(state: WorkflowCallbackStepProbeState) -> ToolHandler:
    """Host step of the workflow_callback_step_lifecycle case: the first call fails, the second answers."""

    def handler(name: str, _input: Any) -> Any:
        if name != "callback_lifecycle":
            raise IshError("unexpected workflow callback name", "host_callback_failed", {})
        with state.lock:
            state.calls += 1
            if state.calls == 1:
                raise IshError("retry once", "host_callback_failed", {})
        return {"answer": 42}

    return tool_handler(handler)


def workflow_graph_probe_step(state: WorkflowGraphProbeState) -> ToolHandler:
    """Host steps of the graph workflow cases; every call is counted by step name."""

    def handler(name: str, input: Any) -> Any:
        with state.lock:
            state.calls[name] = state.calls.get(name, 0) + 1
        if name == "map_item":
            return _at(input, "item")
        if name == "branch_a":
            return {"ordered": ["a"], "sum": 1}
        if name == "branch_b":
            return {"ordered": ["b"], "sum": 2}
        if name == "draft":
            score = _at(input, "score")
            score = float(score) if isinstance(score, (int, float)) and not isinstance(score, bool) else 0.0
            return {"score": score + 0.4}
        return {}

    return tool_handler(handler)


def typed_graph_run(request: Any) -> Any:
    """The request as the SDK type: its `graph` member is a Graph object in the type, and the case sends a literal there (Rust refuses it)."""
    return {**typed(T.WorkflowGraphRunRequest, {key: value for key, value in request.items() if key != "graph"}), **{key: value for key, value in request.items() if key == "graph"}}


def graph_run(request: Any, probe: WorkflowGraphProbeState) -> Any:
    """One DurableWorkflow.run_graph of `request` (its handle member names the store) with the probe's host steps."""
    workflow = python_host.workflow_over(handle_text(request))
    try:
        typed_request = typed_graph_run(request)
    except IshError as error:
        raise InvokeError.from_error(error) from error
    try:
        return to_json(workflow.run_graph(typed_request, workflow_graph_probe_step(probe), None, None))
    except IshError as error:
        raise InvokeError(error.message) from error


class FacadeStepProbe:
    """Host step of the facade-method cases: counts its calls and answers `output`, or fails with "boom" when unset."""

    def __init__(self, output: Any = None) -> None:
        self.calls = 0
        self.output = output
        self.lock = threading.Lock()


def facade_step_probe(probe: FacadeStepProbe) -> ToolHandler:
    def handler(_name: str, _input: Any) -> Any:
        with probe.lock:
            probe.calls += 1
        if probe.output is None:
            raise IshError("boom", "host_callback_failed", {})
        return probe.output

    return tool_handler(handler)


def handle_text(request: Any) -> str:
    return _str(_at(request, "handle"))


def facade_entry(graph: bool, request: Any, probe: FacadeStepProbe) -> Any:
    """Run a host-callback entry point (graph or callback step) through DurableWorkflow with `facade_step_probe`; the
    response data or the error."""
    workflow = python_host.workflow_over(handle_text(request))
    handler = facade_step_probe(probe)
    try:
        typed_request = typed_graph_run(request) if graph else typed(T.WorkflowCallbackStepRunRequest, request)
    except IshError as error:
        raise InvokeError.from_error(error) from error
    try:
        if graph:
            return to_json(workflow.run_graph(typed_request, handler, None, None))
        return to_json(workflow.run_host_step(typed_request, handler, None))
    except IshError as error:
        raise InvokeError(error.message) from error


def facade_method_results(kind: str) -> Any:
    """The facade-method conformance cases: PersistenceStore diagnostics, ApprovalResumeSession and DurableWorkflow."""
    store = _str(invoke("persistence.create", {})["handle"])

    def telemetry(extra: dict) -> Any:
        request = {"handle": store}
        request.update(extra)
        return invoke("persistence.telemetry", request)

    if kind == "persistence_diagnostics":
        telemetry({"action": "configure", "diagnostic_capacity": 2})
        for index, operation in enumerate(["write", "flush", "close"]):
            telemetry({"action": "record_diagnostic", "operation": operation, "error_type": "IOError",
                       "message": f"{operation} failed", "timestamp": float(index + 1)})
        diagnostics = _at(telemetry({"action": "diagnostics"}), "diagnostics")
        rows = _list(diagnostics)
        telemetry({"action": "clear_diagnostics"})
        after = len(_list(_at(telemetry({"action": "diagnostics"}), "diagnostics")))
        for elapsed in [10.0, 20.0, 30.0, 40.0]:
            telemetry({"action": "record_latency", "elapsed_ms": elapsed})
        percentiles = telemetry({"action": "latency_percentiles"})
        samples = invoke("persistence.latency_samples", {"handle": store})
        wal_mode = invoke("persistence.info", {"handle": store})
        result = {
            "diagnostic_operations": [_at(r, "operation") for r in rows],
            "diagnostic_messages": [_at(r, "message") for r in rows],
            "diagnostic_timestamps": [_at(r, "timestamp") for r in rows],
            "diagnostics_after_clear": after,
            "latency_percentiles": percentiles,
            "latency_samples": _at(samples, "samples"),
            "wal_mode": _at(wal_mode, "wal_mode"),
        }
    elif kind == "approval_resume_session":
        invoke("persistence.snapshot.save", {"handle": store, "snapshot_id": "snap_session", "payload": {
            "snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
            "history_json": "[]", "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]'}})
        begin = {"persistence_handle": store, "snapshot_id": "snap_session", "approved": True}
        session = _str(_at(invoke("approval.resume.session.begin", dict(begin)), "handle"))
        first = invoke("approval.resume.session.state", {"handle": session})
        second_claim_refused = _is_err(lambda: invoke("approval.resume.session.begin", begin))
        history = _at(first, "plan", "history")
        saved = []
        for _ in range(2):
            saved.append(_at(invoke("approval.resume.session.save_progress", {"handle": session, "history": history}), "revision"))
        now = invoke("approval.resume.session.state", {"handle": session})
        finished = _at(invoke("approval.resume.session.finish", {"handle": session, "status": "completed"}), "finished")
        error = _err(lambda: invoke("approval.resume.session.finish", {"handle": session}))
        second_finish_refused = error is not None and "already finished" in error.message
        claim = invoke("persistence.snapshot.get_resume_claim", {"handle": store, "snapshot_id": "snap_session"})
        invoke("handle.close", {"handle": session})
        error = _err(lambda: invoke("approval.resume.session.state", {"handle": session}))
        closed_session_refused = error is not None and "Invalid approval session handle" in error.message
        token = _at(first, "claim_token")
        result = {
            "first_revision": _at(first, "revision"),
            "claim_token_present": isinstance(token, str) and token != "",
            "finished_initially": _at(first, "finished"),
            "plan_status": _at(first, "plan", "status"),
            "plan_action_ids": [_at(a, "id") for a in _list(_at(first, "plan", "actions"))],
            "second_claim_refused": second_claim_refused,
            "saved_revisions": saved,
            "state_revision": _at(now, "revision"),
            "claim_token_stable": _at(now, "claim_token") == _at(first, "claim_token"),
            "finished": finished,
            "second_finish_refused": second_finish_refused,
            "claim_status": _at(claim, "claim", "status"),
            "closed_session_refused": closed_session_refused,
        }
    else:
        wf = "wf-methods"
        step_key = invoke("workflow.step_key", {"step_name": "charge", "position": 0, "input": {"amount": 7}})
        retry = invoke("workflow.retry_policy", {"retries": 2, "backoff_seconds": 0.5, "backoff_factor": 2.0, "failed_attempt": 1})
        decision = invoke("workflow.step_decision",
                          {"status": "completed", "input": {"a": 1}, "stored_input": {"a": 1}, "stored_output": {"ok": True}})
        run_step = invoke("workflow.run_step", {"handle": store, "workflow_id": wf, "operation": "crypto.sha256",
                                                "step_name": "hash", "input": {"text": "hello"}})
        charge = {"handle": store, "workflow_id": wf, "step_name": "charge", "step_key": "charge-1", "input": {"amount": 7}}
        host_step_failed = _is_err(lambda: facade_entry(False, charge, FacadeStepProbe()))
        reconcile = invoke("workflow.reconcile_claim", {
            "handle": store, "workflow_id": wf, "step_name": "charge", "step_key": "charge-1",
            "resolution": "completed", "output": {"receipt": "r-1"}, "process_stopped": True, "safe_to_retry": False})
        listed = invoke("persistence.workflow.steps", {"handle": store, "workflow_id": wf})
        claim_status = next((_at(c, "status") for c in _list(_at(listed, "execution_claims"))
                             if _at(c, "step_key") == "charge-1"), None)
        replay_probe = FacadeStepProbe(output={"x": 1})
        replay = facade_entry(False, charge, replay_probe)
        replay_calls = replay_probe.calls
        steps = invoke("persistence.workflow.steps", {"handle": store, "workflow_id": wf})
        step_statuses = sorted(f"{_str(_at(s, 'step_name'))}:{_str(_at(s, 'status'))}" for s in _list(_at(steps, "steps")))

        def graph(node: str, workflow_id: str) -> dict:
            return {"handle": store, "workflow_id": workflow_id, "initial_state": {}, "graph": {
                "entry": node, "nodes": [{"id": node, "kind": "step", "handler": node, "requires_approval": True}],
                "edges": {node: ["END"]}, "parallel_edges": {}, "conditional_edges": {}, "reducers": {}}}

        deploy = FacadeStepProbe(output={"deployed": True})
        paused = facade_entry(True, graph("deploy", "wf-approve"), deploy)
        invoke("workflow.approve", {"handle": store, "snapshot_id": _at(paused, "snapshot_id")})
        approved = facade_entry(True, graph("deploy", "wf-approve"), deploy)
        publish = FacadeStepProbe(output={"published": True})
        pending = facade_entry(True, graph("publish", "wf-reject"), publish)
        invoke("workflow.reject", {"handle": store, "snapshot_id": _at(pending, "snapshot_id"), "feedback": "not now"})
        rejected = facade_entry(True, graph("publish", "wf-reject"), publish)
        gate = facade_entry(True, graph("gate", "wf-raise"), FacadeStepProbe(output={}))
        result = {
            "workflow_id": wf,
            "step_key": _at(step_key, "step_key"),
            "retry_policy": retry,
            "decision": _at(decision, "decision"),
            "decision_output": _at(decision, "output"),
            "run_step_status": _at(run_step, "status"),
            "run_step_output": _at(run_step, "output"),
            "host_step_failed": host_step_failed,
            "reconcile_resolved": _at(reconcile, "resolved"),
            "reconcile_resolution": _at(reconcile, "resolution"),
            "claim_status": claim_status,
            "replay_output": _at(replay, "output"),
            "replay_callback_calls": replay_calls,
            "step_statuses": step_statuses,
            "pending_status": _at(paused, "status"),
            "pending_node": _at(paused, "node_id"),
            "approved_status": _at(approved, "status"),
            "approved_state": _at(approved, "state"),
            "approved_callback_calls": deploy.calls,
            "rejected_rerun_status": _at(rejected, "status"),
            "raised_approval_required": _at(gate, "status") == "pending_approval" and isinstance(_at(gate, "approval"), dict),
        }
    invoke("handle.close", {"handle": store})
    return result


class EngineProbe:
    """Host policy engine of the data_policy_engine case: records each request and answers with `answer`."""

    def __init__(self, answer: Callable[[Any], Any]) -> None:
        self.seen: list[Any] = []
        self.lock = threading.Lock()
        self.answer = answer


def invoke_with_engine(policy: Any, op: str, payload: Any, engine: EngineProbe | None) -> Any:
    """Run a host-handler operation of the policy (check, sanitize, unmask) through DataPlanePolicy; `engine` (when
    given) serves "policy_engine"."""
    handler = None
    if engine is not None:
        def serve(_name: str, args: Any) -> Any:
            out = engine.answer(args)
            with engine.lock:
                engine.seen.append(args)
            return out

        handler = tool_handler(serve)
    try:
        if op == "data_policy.engine.check":
            return to_json(python_host.policy_engine_call(policy, op, typed(T.DataPolicyEngineCheckRequest, payload), handler, None))
        if op == "data_policy.engine.sanitize":
            return to_json(python_host.policy_engine_call(policy, op, typed(T.DataPolicyEngineSanitizeRequest, payload), handler, None))
        if op == "data_policy.engine.unmask":
            return to_json(python_host.policy_engine_call(policy, op, typed(T.DataPolicyEngineUnmaskRequest, payload), handler, None))
        raise IshError(f"not a policy engine operation: {op}", "host_callback_failed", {})
    except IshError as error:
        raise InvokeError.from_error(error) from error


class SideEffectProbe:
    """Host callback of the facade_surface_side_effect case: records each (name, input) and answers the tool with
    `{"charged":"fresh"}` and the reserved status lookup with `lookup` (JSON null: a confirmed miss)."""

    def __init__(self, lookup: Any = None) -> None:
        self.calls: list[tuple[str, Any]] = []
        self.lock = threading.Lock()
        self.lookup = lookup


def side_effect_entry(request: Any, probe: SideEffectProbe, store: Any) -> Any:
    """TransactionalSideEffect.execute with the probe; the response data or the coded error."""
    request = dict(request)
    registered = request.pop("registered_handlers", None)
    has_lookup = isinstance(registered, list) and "__ish_status_lookup" in registered
    effect = store

    def tool(name: str, input: Any) -> Any:
        with probe.lock:
            probe.calls.append((name, input))
        return {"charged": "fresh"}

    def lookup(name: str, input: Any) -> Any:
        with probe.lock:
            probe.calls.append((name, input))
        return probe.lookup

    status_lookup = tool_handler(lookup) if has_lookup else None
    try:
        return python_host.side_effect_execute(effect, typed(T.TransactionalSideEffectRunRequest, request), tool_handler(tool), status_lookup, None)
    except IshError as error:
        raise InvokeError.from_error(error) from error


def facade_surface_results(kind: str) -> Any:
    """The facade_surface_* cases: each generated facade method is one Rust operation (sdks/c/abi/facades.json)."""

    def handle_of(value: Any) -> str:
        return _str(_at(value, "handle"))

    def close(handle: str) -> Any:
        return invoke("handle.close", {"handle": handle})

    def tool_names(tools: Any) -> list[str]:
        names = []
        for tool in _list(tools):
            name = _at(tool, "name")
            if not isinstance(name, str):
                name = _at(tool, "function", "name")
            if isinstance(name, str):
                names.append(name)
        return sorted(names)

    tmp = pathlib.Path(unique_temp_dir("ish-facade-surface"))
    with TempDirGuard(tmp):
        return _facade_surface_case(kind, tmp, handle_of, close, tool_names)


def _facade_surface_case(kind: str, tmp: pathlib.Path, handle_of: Callable, close: Callable, tool_names: Callable) -> Any:
    if kind == "facade_surface_guardrail_cycle":
        guard = handle_of(invoke("guardrail.create", {"denied_commands": ["rm -rf"], "blocked_keywords": ["forbidden"]}))
        detector = handle_of(invoke("cycle_detector.create", {"max_repeated_calls": 2, "window_size": 4}))
        recorded = []
        for _ in range(3):
            recorded.append(_at(invoke("cycle_detector.record",
                                       {"handle": detector, "tool_name": "search", "payload": {"a": 1}}), "cycle"))
        history = _at(invoke("cycle_detector.history", {"handle": detector}), "cycles")
        rows = _list(history)
        first = _at(invoke("guardrail.check", {"handle": guard, "payload": "please run rm -rf /"}), "violation")
        both = _at(invoke("guardrail.check_all", {"handles": [guard], "stage": "tool_input", "command": "a forbidden word"}),
                   "violation")
        clean = _at(invoke("guardrail.check", {"handle": guard, "payload": "hello"}), "violation")
        close(guard)
        close(detector)
        return {
            "clean_violation": clean,
            "record_cycles": recorded,
            "denied_violation_type": _at(first, "type"),
            "check_all_stage": _at(both, "stage"),
            "check_all_violation_type": _at(both, "violation_type"),
            "cycle_tools": [_at(r, "tool_name") for r in rows],
            "cycle_counts": [_at(r, "count") for r in rows],
        }
    if kind == "facade_surface_tables":
        objects = handle_of(invoke("data.object.create", {}))
        blobs = handle_of(invoke("data.blob.create", {"directory": str(tmp / "blobs")}))
        reference = _at(invoke("data.object.store", {"handle": objects, "text": "object payload"}), "reference")
        blob = invoke("data.blob.store", {"handle": blobs, "text": "blob payload", "mime_type": "text/plain", "filename": "b.txt"})
        blob_ref = _at(blob, "reference")
        object_text = _at(invoke("data.object.get_str", {"handle": objects, "reference": reference}), "text")
        object_len = _at(invoke("data.object.len", {"handle": objects}), "count")
        object_contains = _at(invoke("data.object.contains", {"handle": objects, "reference": reference}), "contains")
        object_deleted = _at(invoke("data.object.delete", {"handle": objects, "reference": reference}), "deleted")
        object_len_after = _at(invoke("data.object.len", {"handle": objects}), "count")
        metadata = _at(invoke("data.blob.metadata", {"handle": blobs, "reference": blob_ref}), "metadata")
        blob_len = invoke("data.blob.len", {"handle": blobs})
        blob_contains = _at(invoke("data.blob.contains", {"handle": blobs, "reference": blob_ref}), "contains")
        path = _str(_at(invoke("data.blob.path", {"handle": blobs, "reference": blob_ref}), "path"))
        path_exists = os.path.exists(path) if path else False
        invoke("data.blob.clear", {"handle": blobs})
        after_clear = _at(invoke("data.blob.len", {"handle": blobs}), "len")
        close(objects)
        close(blobs)
        return {
            "object_text": object_text,
            "object_len": object_len,
            "object_contains": object_contains,
            "object_deleted": object_deleted,
            "object_len_after_delete": object_len_after,
            "blob_mime_type": _at(metadata, "mime_type"),
            "blob_len": _at(blob_len, "len"),
            "blob_contains": blob_contains,
            "blob_path_exists": path_exists,
            "blob_len_after_clear": after_clear,
        }
    if kind == "facade_surface_scratchpad":
        pad = handle_of(invoke("scratchpad.create", {"node_id": "node-a"}))
        invoke("scratchpad.set", {"handle": pad, "key": "k", "value": "local", "timestamp": 1.0})
        merged = invoke("scratchpad.merge", {"handle": pad, "entries": {
            "k": {"value": "remote", "timestamp": 2.0}, "j": {"value": "new", "timestamp": 1.0}}})
        exported = invoke("scratchpad.export", {"handle": pad})
        k = _at(invoke("scratchpad.get", {"handle": pad, "key": "k"}), "value")
        j = _at(invoke("scratchpad.get", {"handle": pad, "key": "j"}), "value")
        close(pad)
        return {"merged": _at(merged, "merged"), "k": k, "j": j, "j_node_id": _at(exported, "j", "node_id")}
    if kind == "facade_surface_security":
        masker = handle_of(invoke("security.masker.create", {
            "known_secrets": ["sk-live-12345"], "session_id": "s1", "tenant_id": "t1", "default_ttl_secs": 60.0}))
        masked = _str(_at(invoke("security.masker.mask", {"handle": masker, "text": "key sk-live-12345"}), "text"))
        resolve_code = _code(lambda: invoke("security.masker.resolve", {
            "handle": masker, "token": "[SECRET:forged]", "principal": "p", "target_tool": "t", "argument_path": "$.k"}))
        info = invoke("security.masker.info", {"handle": masker})
        sanitized = _at(invoke("security.sanitize", {"payload": "email bob@example.com key AKIAIOSFODNN7EXAMPLE"}), "sanitized")

        def domain(url: str) -> Any:
            return _at(invoke("security.check_domain", {"url": url, "allowed_domains": ["api.example.com"]}), "allowed")

        allowed = domain("https://api.example.com/x")
        refused = domain("https://evil.test/x")
        close(masker)
        return {
            "masked_hides_secret": masked.startswith("key [SECRET:") and "sk-live-12345" not in masked,
            "session_id": _at(info, "session_id"),
            "tenant_id": _at(info, "tenant_id"),
            "resolve_refusal_code": resolve_code,
            "sanitized": sanitized,
            "domain_allowed": allowed,
            "domain_refused": refused,
        }
    if kind == "facade_surface_event_bus":
        created = invoke("events.create", {"grammar": "mqtt", "diagnostic_capacity": 2})
        bus = handle_of(created)
        sub = _at(invoke("events.subscribe", {"handle": bus, "pattern": "tasks.+"}), "subscription")
        empty = invoke("events.poll", {"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 20})
        invoke("events.publish", {"handle": bus, "topic": "tasks.ready", "payload": {"n": 1}, "source": "conformance"})
        invoke("events.publish", {"handle": bus, "topic": "other.ready", "payload": {"n": 2}, "source": "conformance"})
        polled = invoke("events.poll", {"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 1000})
        matches = _at(invoke("events.matches_topic", {"handle": bus, "topic": "tasks.ready.now", "pattern": "tasks.#"}), "matches")
        history = _at(invoke("events.history", {"handle": bus}), "events")
        tools = _at(invoke("events.agent_tools", {"handle": bus, "agent_name": "a1"}), "tools")
        close(bus)
        return {
            "topic_grammar": _at(created, "grammar"),
            "empty_poll_count": len(_list(_at(empty, "messages"))),
            "polled_messages": _at(polled, "messages"),
            "polled_lagged": _at(polled, "lagged"),
            "matches_mqtt_wildcard": matches,
            "history_topics": [_at(e, "topic") for e in _list(history)],
            "agent_tool_names": tool_names(tools),
        }
    if kind == "facade_surface_durable_mailbox":
        mailbox = handle_of(invoke("events.mailbox.create",
                                   {"path": str(tmp / "mailbox.sqlite"), "max_queue_messages": 5}))

        def stats(h: str) -> Any:
            return invoke("events.mailbox.stats", {"handle": h})

        empty = _at(stats(mailbox), "is_empty")
        invoke("events.mailbox.send", {"handle": mailbox, "topic": "jobs", "payload": {"n": 1}})
        after = stats(mailbox)
        close(mailbox)
        return {
            "empty_before_send": empty,
            "len": _at(after, "len"),
            "stats_is_empty": _at(after, "is_empty"),
            "stats_len": _at(after, "len"),
            "quota_max_queue_messages": _at(after, "quota", "max_queue_messages"),
        }
    if kind == "facade_surface_agui":
        event = {"event_type": "token", "data": {"delta": "hi"}, "timestamp": 1.5}
        validated = invoke("agui.event.validate", dict(event))
        sse = _at(invoke("agui.event.sse", event), "sse")
        stream = handle_of(invoke("agui.stream.create", {}))
        invoke("agui.stream.emit", {"handle": stream, "event_type": "status", "data": {"run_id": "r1"}, "timestamp": 2.0})
        received = invoke("agui.stream.receive", {"handle": stream, "timeout_ms": 1000})
        invoke("agui.stream.close", {"handle": stream})
        after = invoke("agui.stream.receive", {"handle": stream, "timeout_ms": 50})
        close(stream)
        return {
            "validated": validated,
            "sse": sse,
            "received_status": _at(received, "status"),
            "received_event": _at(received, "event"),
            "after_close_status": _at(after, "status"),
        }
    if kind == "facade_surface_search_plan":
        index = handle_of(invoke("bm25.create", {"k1": 1.2, "b": 0.75}))
        plan = handle_of(invoke("plan.create", {}))
        invoke("bm25.add", {"handle": index, "text": "rust ownership and borrowing"})
        invoke("bm25.add", {"handle": index, "text": "python asyncio event loop"})
        hits = _at(invoke("bm25.search", {"handle": index, "query": "rust borrowing", "top_k": 1}), "results")
        invoke("plan.update", {"handle": plan, "steps": [{"id": "1", "title": "Inspect", "status": "completed"}]})
        result = {
            "num_docs": _at(invoke("bm25.num_docs", {"handle": index}), "num_docs"),
            "top_hit_doc_id": _at(hits, 0, "doc_id"),
            "tokens": _at(invoke("bm25.tokenize", {"handle": index, "text": "Rust Ownership"}), "tokens"),
            "plan_markdown": _at(invoke("plan.markdown", {"handle": plan}), "markdown"),
            "plan_tool_names": tool_names(_at(invoke("plan.agent_tools", {"handle": plan}), "tools")),
        }
        close(index)
        close(plan)
        return result
    if kind == "facade_surface_prompt_context_subagent":
        messages = [{"role": "user", "content": [{"type": "text", "text": f"m{i}"}]} for i in range(6)]
        compacted = invoke("context.compact_messages",
                           {"messages": messages, "max_messages": 3, "keep_first": 1, "keep_last": 2})
        if isinstance(compacted, dict) and "messages" in compacted:
            compacted = compacted["messages"]
        return {
            "compacted_contents": [_at(m, "content") for m in _list(compacted)],
            "prompt": _at(invoke("prompt.assemble", {"base_instructions": "Be brief."}), "prompt"),
            "depth_check": invoke("subagent.guard.check",
                                  {"target_agent": "child", "depth": 3, "chain": ["root", "a", "b"], "max_depth": 2}),
            "cycle_check": invoke("subagent.guard.check",
                                  {"target_agent": "a", "depth": 1, "chain": ["root", "a"], "max_depth": 5}),
            "normalized_task": invoke("subagent.task.normalize", {"arguments": {"task": "do x"}, "standalone": True}),
        }
    if kind == "facade_surface_async_jobs":
        path = str(tmp / "jobs.sqlite")
        store = handle_of(invoke("async_jobs.create", {"db_path": path}))
        job = _at(invoke("async_jobs.launch", {"handle": store, "subagent_name": "worker", "prompt": "p"}), "job")
        job_id = _at(job, "job_id")
        claimed = _at(invoke("async_jobs.claim", {"handle": store, "worker_id": "w1", "lease_seconds": 30.0}), "job")
        released = _at(invoke("async_jobs.release", {"handle": store, "job_id": job_id, "worker_id": "w1",
                                                      "claim_token": _at(claimed, "claim", "token")}), "released")
        close(store)
        store = handle_of(invoke("async_jobs.create", {"db_path": path}))
        interrupted = _at(invoke("async_jobs.get", {"handle": store, "job_id": job_id}), "job")
        reconciled = _at(invoke("async_jobs.reconcile", {"handle": store, "job_id": job_id, "outcome": "completed",
                                                         "detail": "settled out of band"}), "job")
        close(store)
        return {
            "launched_status": _at(job, "status"),
            "claimed_job_matches": _at(claimed, "job_id") == job_id,
            "released": released,
            "reopened_status": _at(interrupted, "status"),
            "reconciled_status": _at(reconciled, "status"),
            "reconciled_is_job": _at(reconciled, "job_id") == job_id,
        }
    if kind == "facade_surface_web_code_tools":
        return {
            "web_tool_names": tool_names(_at(invoke("web.tools", {}), "tools")),
            "code_tool_names": tool_names(_at(invoke("sandbox.tools", {"tool": "eval_code"}), "tools")),
            "eval_output": _at(invoke("sandbox.eval_expression", {"code": "1 + 2 * 3"}), "output"),
        }
    if kind == "facade_surface_side_effect":
        store = handle_of(invoke("persistence.create", {}))
        store_object = python_host.attached(Persistence, store, True)
        executed: list[Any] = []
        looked_up: list[Any] = []

        def run(intent_id: str, key: str, tier: str, lookup: tuple[Any] | None) -> Any:
            # `lookup` is Rust's Option<Value>: None = no status lookup, (value,) = a lookup answering value.
            registered = ["charge"]
            if lookup is not None:
                registered.append("__ish_status_lookup")
            probe = SideEffectProbe(lookup=None if lookup is None else lookup[0])
            request = {"handle": store, "intent_id": intent_id, "step_id": "s1", "idempotency_key": key,
                       "tool_name": "charge", "capability_tier": tier, "arguments": {"amount": 5},
                       "registered_handlers": registered}
            try:
                result = side_effect_entry(request, probe, store_object)
            except InvokeError as error:
                result = {"error_code": error.code}
            with probe.lock:
                calls, probe.calls = probe.calls, []
            for name, input in calls:
                if name == "__ish_status_lookup":
                    looked_up.append(input)
                else:
                    executed.append(input)
            return result

        def pending(intent_id: str, key: str) -> Any:
            return invoke("persistence.intent.save", {"handle": store, "intent": {
                "intent_id": intent_id, "step_id": "s1", "idempotency_key": key,
                "tool_name": "charge", "arguments": {"amount": 5}, "capability_tier": "status_lookup",
                "status": "pending_intent", "created_at": 1, "updated_at": 1}})

        first = run("i1", "k1", "stable_idempotency", None)
        replay = run("i1", "k1", "stable_idempotency", None)
        pending("i2", "k2")
        found = run("i2-retry", "k2", "status_lookup", ({"charged": "found"},))
        pending("i3", "k3")
        missed = run("i3-retry", "k3", "status_lookup", (None,))
        pending("i4", "k4")
        unregistered = run("i4-retry", "k4", "status_lookup", None)
        close(store)
        store_object.close()
        return {"first": first, "replay": replay, "lookup_found": found, "lookup_missed": missed,
                "lookup_unregistered": unregistered, "execute_inputs": executed, "lookup_inputs": looked_up}
    if kind == "facade_surface_graph_builder":
        graph = {
            "entry": "fetch", "max_steps": 5,
            "nodes": [
                {"id": "fetch", "handler": "fetch", "kind": "step", "output_key": "page"},
                {"id": "summarize", "handler": "summarize", "kind": "step", "requires_approval": True},
            ],
            "edges": {"fetch": ["summarize"], "summarize": ["END"]},
        }
        graph_handle = python_host.build_graph(graph)
        validated = invoke("workflow.graph.validate", {"handle": graph_handle, "registered_handlers": ["fetch", "summarize"]})
        invoke("handle.close", {"handle": graph_handle})
        return {"graph": graph, "valid": _at(validated, "valid"), "node_count": _at(validated, "node_count")}
    raise InvokeError(f"not a facade-surface case kind: {kind}")


def observability_mcp_facade_results(test_case: Any) -> Any:
    """The restored-surface cases (u-surface B1): every behaviour is one Rust operation (or a field of one).
    The observability and MCP facade cases (MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet) through
    the Rust operations the generated facades call."""
    kind = _str(_at(test_case, "kind"))

    def handle_of(value: Any) -> str:
        return _str(_at(value, "handle"))

    def names(items: Any, field: str) -> list[Any]:
        return [_at(item, field) for item in _list(items)]

    requests = _list(_at(test_case, "lifecycle_requests"))

    def mcp_command() -> Any:
        """mcp.transport.start takes the server command line as one string (split into words as a shell would)."""
        try:
            return shlex.join(json.loads(os.environ.get("ISH_CONFORMANCE_MCP_SERVER_COMMAND", "")))
        except ValueError as error:
            raise InvokeError(str(error)) from error

    if kind == "metrics_interceptor_facade":
        metrics = handle_of(invoke("metrics.create", {}))
        for request in requests:
            invoke("metrics.on_lifecycle", {"handle": metrics, "request": request})
        invoke("metrics.record_call", {"handle": metrics, "entity_type": "model", "duration_ms": 2.5})
        invoke("metrics.record_error", {"handle": metrics})
        snapshot = invoke("metrics.snapshot", {"handle": metrics})
        observer = _at(invoke("metrics.observer", {"handle": metrics, "events": ["after_model"], "entity_types": ["model"]}),
                       "observer")
        unfiltered = _at(invoke("metrics.observer", {"handle": metrics}), "observer")
        keys = sorted(unfiltered.keys()) if isinstance(unfiltered, dict) else []
        invoke("handle.close", {"handle": metrics})
        return {
            "snapshot": snapshot, "metrics": snapshot, "call_counts": _at(snapshot, "calls"),
            "errors_count": _at(snapshot, "errors"), "total_duration_ms": _at(snapshot, "total_duration_ms"),
            "observer_kind": _at(observer, "kind"), "observer_events": _at(observer, "events"),
            "observer_entity_types": _at(observer, "entity_types"), "observer_handle_matches": _at(observer, "handle") == metrics,
            "unfiltered_observer_keys": keys,
            "closed_rejected": _is_err(lambda: invoke("metrics.snapshot", {"handle": metrics})),
        }
    if kind == "otel_interceptor_facade":
        created = invoke("otel.exporter.create", {
            "service_name": "conformance-otel-facade", "headers": {"x-facade": "kept"},
            "trace_export_data": "full", "export_to_memory": True, "genai": True})
        preset = invoke("otel.exporter.create", {"preset": "langtrace", "api_key": "trace-token", "export_to_memory": True})
        exporter = handle_of(created)
        for request in requests:
            invoke("otel.exporter.on_lifecycle", {"handle": exporter, "request": request})
        described = invoke("otel.exporter.describe", {"handle": exporter})
        spans = _at(invoke("otel.exporter.spans", {"handle": exporter}), "spans")
        observer = _at(invoke("otel.exporter.observer", {"handle": exporter, "entity_types": ["model"]}), "observer")
        preset_headers = _at(invoke("otel.exporter.describe", {"handle": _at(preset, "handle")}), "headers")
        for opened in (created, preset):
            invoke("handle.close", {"handle": _at(opened, "handle")})
        return {
            "endpoint": _at(created, "endpoint"), "service_name": _at(created, "service_name"),
            "trace_export_data": _at(created, "trace_export_data"), "export_to_memory": _at(created, "export_to_memory"),
            "disabled": _at(created, "disabled"), "genai": _at(created, "genai"), "preset": _at(created, "preset"),
            "headers": _at(described, "headers"),
            "describe_service_name": _at(described, "service_name"), "describe_genai": _at(described, "genai"),
            "describe_headers": _at(described, "headers"),
            "exported_span_count": len(_list(spans)),
            "observer_kind": _at(observer, "kind"), "observer_entity_types": _at(observer, "entity_types"),
            "observer_handle_matches": _at(observer, "handle") == exporter,
            "preset_name": _at(preset, "preset"), "preset_endpoint": _at(preset, "endpoint"), "preset_headers": preset_headers,
        }
    if kind == "otel_exporter_memory_limit":
        # More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
        opened = invoke("otel.exporter.create", {"service_name": "conformance-otel-limit", "export_to_memory": True})
        for number in range(test_case["span_count"]):
            context = {"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef",
                       "entity_type": "tool", "entity_name": f"tool-{number}", "duration_ms": 1}
            invoke("otel.exporter.on_lifecycle", {"handle": handle_of(opened), "request": {"event": "after_tool", "context": context}})
        answer = invoke("otel.exporter.spans", {"handle": handle_of(opened)})
        invoke("handle.close", {"handle": handle_of(opened)})
        spans = _list(_at(answer, "spans"))
        return {"kept": len(spans), "dropped": _at(answer, "dropped"),
                "first_name": _at(spans[0], "name"), "last_name": _at(spans[-1], "name")}
    if kind == "otel_exporter_telemetry":
        # Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
        # exported over HTTP to the mock collector (its requests are read through the mock's barrier).
        def memory_spans(genai: bool) -> Any:
            opened = invoke("otel.exporter.create", {
                "service_name": "conformance-otel", "trace_export_data": "full", "export_to_memory": True, **({"genai": True} if genai else {})})
            for request in requests:
                invoke("otel.exporter.on_lifecycle", {"handle": handle_of(opened), "request": request})
            spans = _at(invoke("otel.exporter.spans", {"handle": handle_of(opened)}), "spans")
            invoke("handle.close", {"handle": handle_of(opened)})
            return spans

        standard_spans = memory_spans(False)
        genai_spans = memory_spans(True)
        mock_url = os.environ.get("ISH_CONFORMANCE_MOCK_URL", "")
        network = invoke("otel.exporter.create", {
            "endpoint": f"{mock_url}/traces", "headers": {"x-conformance-export": "kept"},
            "service_name": "conformance-otel-network", "trace_export_data": "digest"})
        invoke("otel.exporter.on_lifecycle", {"handle": handle_of(network), "request": requests[0]})
        try:
            with urllib.request.urlopen(f"{mock_url}/__wait_for_otel", timeout=15) as barrier:
                collector_requests = json.loads(barrier.read())["requests"]
        except Exception as error:
            raise InvokeError(f"otel barrier failed: {error}") from error
        invoke("handle.close", {"handle": handle_of(network)})
        return {"standard_spans": standard_spans, "genai_spans": genai_spans, "collector_requests": collector_requests}
    if kind == "mcp_client_facade":
        command = mcp_command()
        url = f"{os.environ.get('ISH_CONFORMANCE_MOCK_URL', '')}/mcp"

        def refusal(request: Any) -> Any:
            try:
                started = invoke("mcp.transport.start", request)
            except InvokeError as error:
                return error.code
            try:
                invoke("handle.close", {"handle": _at(started, "handle")})
            except InvokeError:
                pass
            return None

        missing = refusal({})
        both = refusal({"command": command, "url": url})
        started = invoke("mcp.transport.start", {"command": command, "timeout": 5})
        mcp_client = handle_of(started)

        def call(op: str, extra: dict) -> Any:
            payload = dict(extra)
            payload["handle"] = mcp_client
            return invoke(op, payload)

        prompt = call("mcp.transport.get_prompt", {"name": "greet", "arguments": {"who": "ada"}})
        results = {
            "transport": _at(started, "transport"),
            "tool_names": names(_at(call("mcp.transport.list_tools", {}), "tools"), "name"),
            "tool_result": _at(call("mcp.transport.call_tool", {"name": "echo", "arguments": {"value": 3}}), "text"),
            "resource_uris": names(_at(call("mcp.transport.list_resources", {}), "resources"), "uri"),
            "resource_text": _at(call("mcp.transport.read_resource", {"uri": "memo://greeting"}),
                                 "resource", "contents", 0, "text"),
            "prompt_names": names(_at(call("mcp.transport.list_prompts", {}), "prompts"), "name"),
            "prompt_text": _at(prompt, "prompt", "messages", 0, "content", "text"),
            "request_pong": _at(call("mcp.transport.request", {"method": "ping"}), "result", "pong") is True,
            "agent_tool_names": names(_at(call("mcp.transport.agent_tools", {}), "tools"), "name"),
            "missing_transport_code": missing, "both_transports_code": both,
        }
        call("mcp.transport.notify", {"method": "notifications/progress", "params": {"token": "facade"}})
        invoke("handle.close", {"handle": mcp_client})
        results["closed_rejected"] = _is_err(lambda: call("mcp.transport.list_tools", {}))
        return results
    if kind == "model_providers_facade":
        def config(request: Any) -> Any:
            return _at(invoke("model.config", request), "config")

        def code(request: Any) -> Any:
            return _code(lambda: invoke("model.config", request))

        return {
            "anthropic": config({"provider": "anthropic", "model": "claude-sonnet-4-5", "max_output_tokens": 256}),
            "gemini": config({"provider": "gemini", "model": "gemini-2.5-flash", "temperature": 0.5}),
            "openai_chat": config({"provider": "openai_chat", "model": "gpt-4.1-mini", "retry_attempts": 2}),
            "openai_responses": config({"provider": "openai_responses", "model": "gpt-4.1", "store": False}),
            "openai_compatible": config({"provider": "openai_compatible", "model": "llama3", "base_url": "http://localhost:11434/v1"}),
            "resolved_anthropic": config({"model": "claude-3-5-haiku"}),
            "resolved_gemini": config({"model": "gemini-2.0-flash"}),
            "missing_base_url_code": code({"provider": "openai_compatible", "model": "llama3"}),
            "missing_model_code": code({}),
        }
    if kind == "mcp_tool_set_facade":
        command = mcp_command()
        owned = handle_of(invoke("mcp.transport.start", {"command": command, "timeout": 5}))
        owned_tools = _at(invoke("mcp.transport.agent_tools", {"handle": owned}), "tools")
        invoke("handle.close", {"handle": owned})
        mcp_client = handle_of(invoke("mcp.transport.start", {"command": command, "timeout": 5}))
        borrowed_tools = _at(invoke("mcp.transport.agent_tools", {"handle": mcp_client}), "tools")
        pong = _at(invoke("mcp.transport.request", {"handle": mcp_client, "method": "ping"}), "result", "pong") is True
        invoke("handle.close", {"handle": mcp_client})
        return {
            "owned_tool_names": names(owned_tools, "name"),
            "owned_required": _at(owned_tools, 0, "schema", "required"),
            "borrowed_tool_names": names(borrowed_tools, "name"),
            "owner_usable_after_borrowed_close": pong,
        }
    return None


def restored_surface_results(kind: str) -> Any:
    def handle_of(value: Any) -> str:
        return _str(_at(value, "handle"))

    code_of = _code

    if kind == "persistence_write_diagnostics":
        store = handle_of(invoke("persistence.create", {}))
        failed = code_of(lambda: invoke("persistence.span.log", {
            "handle": store, "span_id": "s1", "trace_id": "t1", "name": "n", "output": {"a": 1}, "output_text": "x"}))
        telemetry = {"handle": store, "action": "diagnostics"}
        rows = _list(_at(invoke("persistence.telemetry", dict(telemetry)), "diagnostics"))
        invoke("persistence.trace.start", {"handle": store, "trace_id": "t1"})
        after = len(_list(_at(invoke("persistence.telemetry", telemetry), "diagnostics")))
        invoke("handle.close", {"handle": store})
        return {
            "failed_write_code": failed,
            "diagnostic_operations": [_at(r, "operation") for r in rows],
            "diagnostic_error_types": [_at(r, "error_type") for r in rows],
            "diagnostic_messages": [_at(r, "message") for r in rows],
            "diagnostics_after_successful_write": after,
        }
    if kind == "snapshot_payload_validation":
        store = handle_of(invoke("persistence.create", {}))

        def save(payload: Any) -> Any:
            return invoke("persistence.snapshot.save", {"handle": store, "snapshot_id": "bad", "payload": payload})

        string_code = code_of(lambda: save("text"))
        array_code = code_of(lambda: save([1]))
        invoke("persistence.snapshot.save", {"handle": store, "snapshot_id": "good", "payload": {"status": "running"}})
        saved = invoke("persistence.snapshot.get", {"handle": store, "snapshot_id": "good"})
        invoke("handle.close", {"handle": store})
        return {"string_payload_code": string_code, "array_payload_code": array_code, "object_payload": _at(saved, "payload")}
    if kind == "persistence_db_path":
        directory = pathlib.Path(tempfile.gettempdir()) / f"ish-db-path-{uuid.uuid4()}"
        try:
            directory.mkdir(parents=True, exist_ok=True)
        except OSError as error:
            raise InvokeError(str(error)) from error
        path = str(directory / "store.db")
        on_disk = invoke("persistence.create", {"path": path})
        in_memory = invoke("persistence.create", {})
        for opened in (on_disk, in_memory):
            invoke("handle.close", {"handle": _at(opened, "handle")})
        import shutil

        shutil.rmtree(directory, ignore_errors=True)
        return {"file_db_path_matches": _at(on_disk, "db_path") == path, "memory_db_path": _at(in_memory, "db_path")}
    if kind == "tool_openai_tool":
        def tool(request: Any) -> Any:
            return invoke("tool.openai_tool", request)

        return {
            "tool": _at(tool({"name": "lookup", "description": "Find a record", "parameters_schema": {
                "type": "object", "properties": {"query": {"type": "string", "description": "What to find"}},
                "required": ["query"]}}), "tool"),
            "name_only_tool": _at(tool({"name": "ping"}), "tool"),
            "empty_name_code": code_of(lambda: tool({"name": ""})),
        }
    if kind == "mailbox_stats_fields":
        mailbox = handle_of(invoke("events.mailbox.create", {"max_queue_messages": 2, "overflow_policy": "drop_oldest"}))

        def stats() -> Any:
            return invoke("events.mailbox.stats", {"handle": mailbox})

        empty = stats()
        for index in range(3):
            invoke("events.mailbox.send", {"handle": mailbox, "topic": "t", "payload": {"n": index}})
        full = stats()
        invoke("handle.close", {"handle": mailbox})
        return {
            "empty_len": _at(empty, "len"), "empty_is_empty": _at(empty, "is_empty"),
            "empty_current_bytes": _at(empty, "current_bytes"),
            "len": _at(full, "len"), "is_empty": _at(full, "is_empty"), "current_bytes": _at(full, "current_bytes"),
            "quota": _at(full, "quota"), "overflow_policy": _at(full, "overflow_policy"),
        }
    if kind == "approval_resume_session_settle":
        store = handle_of(invoke("persistence.create", {}))
        invoke("persistence.snapshot.save", {"handle": store, "snapshot_id": "snap_settle", "payload": {
            "snapshot_id": "snap_settle", "trace_id": "tr_settle", "status": "pending_approval", "step_index": 0,
            "history_json": "[]", "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]'}})
        session = handle_of(invoke("approval.resume.session.begin", {"persistence_handle": store, "snapshot_id": "snap_settle", "approved": True}))
        inspected = invoke("approval.resume.session.inspect", {"handle": session, "verify_environment": False})
        history = _at(invoke("approval.resume.history", {
            "history": [{"role": "user", "content": [{"type": "text", "text": "go"}]}],
            "actions": [{"id": "call_1", "name": "write", "arguments": {}}],
            "action_results": [{"id": "call_1", "content": "done"}]}), "history")
        settled = invoke("approval.resume.session.settle", {"handle": session, "outcome": "completed", "history": history})
        second = _err(lambda: invoke("approval.resume.session.settle", {"handle": session, "outcome": "completed"}))
        finished = _at(invoke("approval.resume.session.state", {"handle": session}), "finished")
        invoke("handle.close", {"handle": session})
        claim = invoke("persistence.snapshot.get_resume_claim", {"handle": store, "snapshot_id": "snap_settle"})
        invoke("handle.close", {"handle": store})
        return {
            "inspect_blocked": _at(inspected, "blocked"), "inspect_revision": _at(inspected, "revision"),
            "inspect_snapshot_status": _at(inspected, "snapshot", "status"), "history": history,
            "settled": _at(settled, "settled"), "settle_status": _at(settled, "status"),
            "second_settle_refused": second is not None and "already finished" in second.message,
            "claim_status": _at(claim, "claim", "status"), "finished": finished,
        }
    if kind == "skills_bind_tool":
        catalog = handle_of(invoke("skills.create", {}))
        invoke("skills.register", {"handle": catalog, "name": "demo", "description": "Demo", "content": "Body"})
        bound = _at(invoke("skills.bind_tool", {"handle": catalog, "tool": {"name": "lookup", "description": "Find"},
                                                "skill_name": "demo"}), "tool")
        empty = code_of(lambda: invoke("skills.bind_tool", {"handle": catalog, "tool": {"name": "lookup"}, "skill_name": ""}))
        invoke("handle.close", {"handle": catalog})
        return {
            "tool_name": _at(bound, "name"), "tool_description": _at(bound, "description"),
            "requires_skill": _at(bound, "requires_skill"),
            "catalog_handle_matches": _at(bound, "skill_catalog_handle") == catalog, "empty_skill_name_code": empty,
        }
    if kind == "data_policy_engine":
        policy = handle_of(invoke("data_policy.create", {
            "rules": [{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"}],
            "default_mode": "allow", "mask_secrets": True}))
        masker = handle_of(invoke("security.masker.create", {}))
        probe = EngineProbe
        policy_facade = python_host.attached(DataPolicy, policy, True)

        def with_engine_call(op: str, payload: Any, engine: EngineProbe | None) -> Any:
            return invoke_with_engine(policy_facade, op, payload, engine)

        check = {"handle": policy, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize", "payload": "hello"}
        without = with_engine_call("data_policy.engine.check", dict(check), None)
        allow = probe(lambda _: {"allowed": True})
        with_engine = with_engine_call("data_policy.engine.check", check, allow)
        plain = with_engine_call("data_policy.engine.sanitize",
                                 {"handle": policy, "payload": "api_key=sk-abcdef1234567890abcdef"}, None)
        rewrite = probe(lambda args: {"allowed": True, "sanitized_payload": f"engine:{_str(_at(args, 'payload'))}"})
        engined = with_engine_call("data_policy.engine.sanitize",
                                   {"handle": policy, "payload": "hello", "agent_name": "worker", "source_tool": "db"}, rewrite)
        deny = probe(lambda _: {"allowed": False, "reason": "blocked by engine"})
        denial = _err(lambda: with_engine_call("data_policy.engine.sanitize", {"handle": policy, "payload": "hello"}, deny))
        reference = _at(invoke("security.masker.register", {"handle": masker, "secret": "hunter2-secret"}), "reference")
        unmasked = with_engine_call("data_policy.engine.unmask",
                                    {"handle": policy, "masker_handle": masker, "value": {"a": reference, "b": [reference]}}, None)
        replace = probe(lambda _: {"allowed": True, "sanitized_payload": "[engine]"})
        unmasked_engine = with_engine_call("data_policy.engine.unmask",
                                           {"handle": policy, "masker_handle": masker, "value": {"a": reference}}, replace)
        unmasked_opaque = with_engine_call("data_policy.engine.unmask",
                                           {"handle": policy, "masker_handle": masker, "value": {"token": "[SECRET:forged]"},
                                            "fail_closed": True, "opaque_paths": [["token"]]}, None)
        for handle in (masker, policy):
            invoke("handle.close", {"handle": handle})
        policy_facade.close()

        def first(engine: EngineProbe) -> Any:
            with engine.lock:
                return engine.seen[0] if engine.seen else None

        with replace.lock:
            unmask_payloads = [_at(args, "payload") for args in replace.seen]
        return {
            "check_without_engine": _at(without, "allowed"), "check_with_engine": _at(with_engine, "allowed"),
            "engine_check_request": first(allow),
            "sanitized_without_engine": _at(plain, "sanitized"), "sanitized_with_engine": _at(engined, "sanitized"),
            "engine_sanitize_request": first(rewrite),
            "engine_denial_code": None if denial is None else denial.code,
            "engine_denial_message": None if denial is None else denial.message,
            "unmasked_without_engine": _at(unmasked, "value"), "unmasked_with_engine": _at(unmasked_engine, "value"),
            "unmask_engine_payloads": unmask_payloads,
            "unmasked_opaque": _at(unmasked_opaque, "value"),
        }
    if kind == "policy_rule_json":
        permissions = handle_of(invoke("permissions.create", {
            "default_mode": "deny", "rules": [{"paths": ["/vault/**"], "operations": ["read"], "mode": "allow"}]}))
        policy = handle_of(invoke("data_policy.create", {
            "rules": [
                {"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"},
                {"agent_pattern": "*", "source_tool_pattern": "db", "mode": "allow"}],
            "default_mode": "allow", "mask_secrets": True, "custom_patterns": [["SECRET-[0-9]+", "[secret]"]]}))
        described = invoke("permissions.describe", {"handle": permissions})
        policy_described = invoke("data_policy.describe", {"handle": policy})
        again = handle_of(invoke("permissions.create", described))
        policy_again = handle_of(invoke("data_policy.create", policy_described))
        round_trip = invoke("permissions.describe", {"handle": again}) == described
        policy_round_trip = invoke("data_policy.describe", {"handle": policy_again}) == policy_described
        for handle in (permissions, policy, again, policy_again):
            invoke("handle.close", {"handle": handle})
        return {
            "permissions": described, "permissions_round_trip": round_trip,
            "data_policy": policy_described, "data_policy_round_trip": policy_round_trip,
        }
    raise InvokeError(f"not a restored-surface case kind: {kind}")
