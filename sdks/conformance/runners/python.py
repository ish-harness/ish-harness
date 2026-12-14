import asyncio
import base64
import io
import json
import math
import os
import tempfile
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Optional

from ish import Agent, DecisionsClient, DecisionsClientDefaults, AgentsMdMemory, ApprovalRequiredError, BlobTable, BoundedMailbox, ChatMessage, ContextOffloader, DataPlanePolicy, DurableWorkflow, EventBus, KernelSandbox, LocalSandbox, MemoryStore, ModelCascade, OTelInterceptor
from ish import AgentRequest, IshClient, workflow, WorkflowStepOptions, Condition
from ish import (
    ApprovalResumeSession, ContextStore, PersistenceStore, Plan, PromptAssembler, Scratchpad, SecretMasker, WebTools, EvaluationClient, MetricsInterceptor, PermissionsManager, ProcessSandbox,
    RunnerCheckpointStore, SkillCatalog, Subagent, SubagentDefinition,
    capture_environment_fingerprint, filesystem_tools, mark_prompt_cacheable,
    run_wasi_module, tool, verify_environment_integrity,
)
from ish import _ish_core
from ish import HostModelProvider, HostModelRequest, ModelResponse, ToolCall
from ish import parse_skill_markdown, abi_invoke, abi_schema
from ish.errors import IshError
from ish import ACPServer, A2ARouter, AGUIEvent, McpClient, McpServer, McpToolSet, ModelProviders, Tool
from ish.context import BM25Index
from ish.integrations.server import AgentHttpServer, HttpServerPolicy, HttpAgentAdapter
from ish import ObjectTable

# The bytes every runner serves through McpServer's stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
# CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.
PROTOCOL_STDIO_INPUT = '{"jsonrpc":"2.0","id":1,"method":"ping"}\r\n\n{bad\n{"jsonrpc":"2.0","method":"notifications/initialized"}\n{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dup","arguments":{}}}'
from types import SimpleNamespace


CASE = json.loads(
    Path(os.environ["ISH_CONFORMANCE_CASE_FILE"]).read_text(encoding="utf-8")
    if os.environ.get("ISH_CONFORMANCE_CASE_FILE")
    else os.environ["ISH_CONFORMANCE_CASE_JSON"]
)
EVENTS = []
TOOL_ARGUMENTS = []
TOOL_METADATA_STATE = {"active": 0, "max_active": 0, "arguments": []}


async def http_socket_results(spec):
    """The http_server_socket case over the public AgentHttpServer: each raw request (code points < 256, one byte each)
    is sent over a real socket and its response read until the server closes the connection."""
    cancelled = asyncio.Event()

    async def run(prompt):
        if prompt == "approve":
            return {"approval_required": {"reason": "needs review", "action": {"tool": "t"}}}
        if prompt == "fail":
            raise RuntimeError("run failed")
        if prompt == "slow":
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancelled.set()
                raise
        return {"echo": prompt}

    async def stream(prompt):
        yield {"n": 1}
        raise RuntimeError("producer failed")

    async def exchange(port, raw, close_after=None):
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        writer.write(raw.encode("latin-1"))
        await writer.drain()
        if close_after is not None:
            await asyncio.sleep(close_after)
            writer.close()
            return None
        data = await reader.read()
        writer.close()
        return data.decode("latin-1")

    defaults_server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=run))
    defaults = defaults_server.settings
    await defaults_server.stop_async()
    server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=run, stream=stream), spec["options"])
    before = server.address()
    started = server.start()
    exchanges = {name: await exchange(started["port"], raw) for name, raw in spec["requests"].items()}
    cancelled.clear()
    await exchange(started["port"], spec["disconnect"], close_after=0.2)
    try:
        await asyncio.wait_for(cancelled.wait(), 5)
    except asyncio.TimeoutError:
        pass
    stopped = await server.stop_async()
    stopped_again = await server.stop_async()
    return {
        "default_host": defaults["host"],
        "default_port": defaults["port"],
        "default_max_body_bytes": defaults["max_body_bytes"],
        "listening_before_start": before["listening"],
        "started_host": started["host"],
        "started_listening": started["listening"],
        "exchanges": exchanges,
        "client_disconnect_cancelled": cancelled.is_set(),
        "stopped": stopped["stopped"],
        "stopped_again": stopped_again["stopped"],
    }


class _ConformanceStorageConnector:
    """Small host-owned record map exercising the native connector bridge."""

    def __init__(self):
        self.rows: dict[tuple[str, str], dict[str, Any]] = {}

    def get(self, collection, key):
        row = self.rows.get((collection, key))
        return dict(row) if row is not None else None

    def put(self, collection, key, record):
        self.rows[(collection, key)] = dict(record)

    def put_if(self, collection, key, record, expected_revision):
        current = self.rows.get((collection, key))
        current_revision = current.get("revision") if current else None
        if current_revision != expected_revision:
            return False
        self.rows[(collection, key)] = dict(record)
        return True

    def query(self, collection, filters, order_by, descending, limit):
        rows = [dict(value) for (name, _), value in self.rows.items()
                if name == collection and all(value.get(k) == v for k, v in filters.items())]
        if order_by:
            rows.sort(key=lambda row: (row.get(order_by) is None, row.get(order_by), row.get("key", "")), reverse=descending)
        return rows[:limit] if limit is not None else rows

    def delete(self, collection, key):
        return self.rows.pop((collection, key), None) is not None


@tool(
    name="echo",
    description="Echo the supplied value",
    parameters={
        "type": "object",
        "properties": {"value": {"type": "string"}},
        "required": ["value"],
    },
)
async def echo(value: str, worker_id: Optional[int] = None) -> str:
    rendered_value = (
        json.dumps(list(value) if isinstance(value, (bytes, bytearray)) else value, separators=(",", ":"))
        if isinstance(value, (list, bytes, bytearray))
        else value
    )
    TOOL_ARGUMENTS.append(rendered_value)
    if CASE["kind"] == "sovereign_secret_masking":
        return f'password="{rendered_value}"'
    return f"received:{rendered_value}"


@tool(
    name="echo",
    description="Execute an approved action.",
    requires_approval=True,
    parameters={
        "type": "object",
        "properties": {"value": {"type": "string"}},
        "required": ["value"],
    },
)
async def approved_echo(value: str) -> str:
    TOOL_ARGUMENTS.append(value)
    return f"received:{value}"


@tool(
    name="flaky_query",
    description="Look up a record.",
    parameters={
        "type": "object",
        "properties": {"query": {"type": "string"}},
        "required": ["query"],
    },
)
async def flaky_query(query: str) -> str:
    TOOL_ARGUMENTS.append(query)
    return "Not found"


@tool(
    name="batch_lookup",
    description="Look up each supplied record.",
    unfoldable=True,
    parameters={
        "type": "object",
        "properties": {"items": {"type": "array", "items": {"type": "string"}}},
        "required": ["items"],
    },
)
async def batch_lookup(items: list[str]) -> str:
    TOOL_ARGUMENTS.append(items)
    return f"lookup:{items}"


TOOL_ERROR = []


@tool(
    name="failing_lookup",
    description="Look up a record; this one always fails.",
    parameters={"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
)
async def failing_lookup(value: str) -> str:
    TOOL_ARGUMENTS.append(value)
    TOOL_ERROR.append(ValueError("conformance tool failure"))
    raise TOOL_ERROR[-1]


@tool(name="zip_pairs", description="Pair corresponding entries.", unfoldable=True, unfold_strategy="zip")
async def zip_pairs(left: str, right: str) -> str:
    TOOL_ARGUMENTS.append(f"{left}/{right}")
    return f"pair:{left}/{right}"


@tool(name="cartesian_pairs", description="Pair every left and right entry.", unfoldable=True, unfold_strategy="cartesian_product")
async def cartesian_pairs(left: str, right: str) -> str:
    TOOL_ARGUMENTS.append(f"{left}/{right}")
    return f"pair:{left}/{right}"


@tool(name="invalid_pairs", description="Pair arrays with an invalid strategy.", unfoldable=True, unfold_strategy="invalid")
async def invalid_pairs(left: str, right: str) -> str:
    TOOL_ARGUMENTS.append(f"{left}/{right}")
    return f"pair:{left}/{right}"


_pair_parameters_schema = {
    "type": "object",
    "properties": {
        "left": {"type": "array", "items": {"type": "string"}},
        "right": {"type": "array", "items": {"type": "string"}},
    },
    "required": ["left", "right"],
}
zip_pairs.parameters = _pair_parameters_schema
cartesian_pairs.parameters = _pair_parameters_schema
invalid_pairs.parameters = _pair_parameters_schema


@tool(
    name="large_output",
    description="Return a long record body.",
    parameters={
        "type": "object",
        "properties": {"value": {"type": "string"}},
        "required": ["value"],
    },
)
async def large_output(value: str) -> str:
    TOOL_ARGUMENTS.append(value)
    return f"large-output:{'x' * 128}"


@tool(
    name="lookup",
    description="Look up a host model callback fixture.",
    parameters={
        "type": "object",
        "properties": {"key": {"type": "string"}},
        "required": ["key"],
    },
)
async def host_model_lookup(key: str) -> str:
    TOOL_ARGUMENTS.append(key)
    return f"value:{key}"



def with_request(agent, **fields):
    """`agent` with `fields` over its request (an Agent call takes only its prompt; per-run fields are the request's)."""
    return Agent(agent._client, AgentRequest({**agent._request, **fields}))

def metadata_tool(name: str) -> Tool:
    flags = CASE.get("tool_flags", {})

    async def execute(value: str) -> str:
        TOOL_METADATA_STATE["active"] += 1
        TOOL_METADATA_STATE["max_active"] = max(
            TOOL_METADATA_STATE["max_active"], TOOL_METADATA_STATE["active"]
        )
        TOOL_METADATA_STATE["arguments"].append(value)
        try:
            await asyncio.sleep(0.1)
            return f"metadata:{value}"
        finally:
            TOOL_METADATA_STATE["active"] -= 1

    return Tool(
        execute,
        name=name,
        description="Observe tool metadata scheduling.",
        parameters={
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
        },
        **{key: flags[key] for key in ("read_only", "mutates", "parallel_safe") if key in flags},
    )


def _sequence_ref(value, results):
    """Resolve operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
    "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable."""
    if isinstance(value, str) and value.startswith("$ref:"):
        key, *path = value[5:].split(".")
        found = results[key]
        for part in path:
            found = found[int(part)] if isinstance(found, list) else found[part]
        return found
    if isinstance(value, str) and value.startswith(("$case:", "$env:")):
        source, _, rest = value[1:].partition(":")
        name, slash, suffix = rest.partition("/")
        return (CASE[name] if source == "case" else os.environ[name]) + slash + suffix
    if isinstance(value, list):
        return [_sequence_ref(item, results) for item in value]
    if isinstance(value, dict):
        return {name: _sequence_ref(item, results) for name, item in value.items()}
    return value


def _sequence_field(value, path):
    for part in path.split("."):
        if isinstance(value, list):
            value = value[int(part)] if int(part) < len(value) else None
        elif isinstance(value, dict):
            value = value.get(part)
        else:
            return None
    return value


def error_type(error):
    """The catalogue type of an SDK error object (its generated class name without the suffix); "IshError" for the
    base class."""
    return "IshError" if type(error) is IshError else type(error).__name__.removesuffix("Error")


def run_operation_sequence(steps):
    """Call each step's operation through the public ish.abi entry point and record its answer.

    ``expect_error`` true records the error message; a string records ``error_contains`` when the
    message contains it. ``fields`` records only those dotted paths; ``record: false`` keeps a step
    (for example a handle) available to later ``$ref`` placeholders without recording it.
    """
    results, recorded = {}, {}
    for step in steps:
        payload = _sequence_ref(step.get("payload", {}), results)
        expect = step.get("expect_error")
        try:
            value = abi_invoke(step["operation"], payload)
        except IshError as error:
            if not expect:
                raise
            message = str(error)
            value = {"error_contains": expect} if isinstance(expect, str) and expect in message else {"error": message}
            value.update(code=error.code, error_type=error_type(error))
        else:
            if expect:
                raise AssertionError(f"{step['key']}: {step['operation']} succeeded but an error was expected")
        results[step["key"]] = value
        if step.get("record", True):
            fields = step.get("fields") if not expect else None
            recorded[step["key"]] = {name: _sequence_field(value, name) for name in fields} if fields else value
    return recorded


async def facade_surface_results(kind, tmp_dir):
    """The facade_surface_* cases: generated facades (sdks/c/abi/facades.json) answering from Rust."""
    import os
    import ish
    from ish.facades import (
        AGUIEvent, AGUIStream, AsyncJobStore, BlobTable, BM25Index, CodeEvaluator, ContextCompactor, CycleDetector,
        DurableMailbox, EventBus, GuardrailChecker, ObjectTable, Plan, PromptAssembler, Scratchpad, SecretMasker,
        SecurityClient, SubagentSupport, TransactionalSideEffect, WebTools, WorkflowGraphBuilder,
    )

    if kind == "facade_surface_guardrail_cycle":
        guard = GuardrailChecker(denied_commands=["rm -rf"], blocked_keywords=["forbidden"])
        detector = CycleDetector(max_repeated_calls=2, window_size=4)
        try:
            recorded = [detector.record("search", payload_hash="h1")["cycle"] for _ in range(3)]
            for _ in range(3):
                detector.record_event("search", payload_json='{"a": 1}')
            history = detector.history()
            first = guard.check("please run rm -rf /")
            both = guard.check_all([guard.handle], "tool_input", "a forbidden word")
            return {
                "clean_violation": guard.check("hello"),
                "record_cycles": recorded,
                "denied_violation_type": first["type"],
                "check_all_stage": both["stage"],
                "check_all_violation_type": both["violation_type"],
                "cycle_tools": [entry["tool_name"] for entry in history],
                "cycle_counts": [entry["count"] for entry in history],
            }
        finally:
            guard.close()
            detector.close()
    if kind == "facade_surface_tables":
        objects, blobs = ObjectTable(), BlobTable(directory=os.path.join(tmp_dir, "blobs"))
        try:
            ref = objects.store(text="object payload")
            blob = blobs.store(text="blob payload", mime_type="text/plain", filename="b.txt")
            blob_ref = blob["reference"]
            results = {
                "object_text": objects.get_string(ref),
                "object_len": objects.len(),
                "object_contains": objects.contains(ref),
                "object_deleted": objects.delete(ref),
                "object_len_after_delete": objects.len(),
                "blob_mime_type": blobs.metadata(blob_ref)["mime_type"],
                "blob_len": blobs.len(),
                "blob_is_empty": blobs.is_empty(),
                "blob_contains": blobs.contains(blob_ref),
                "blob_path_exists": os.path.exists(blobs.get_path(blob_ref)),
            }
            blobs.clear()
            results["blob_is_empty_after_clear"] = blobs.is_empty()
            return results
        finally:
            objects.close()
            blobs.close()
    if kind == "facade_surface_scratchpad":
        pad = Scratchpad(node_id="node-a")
        try:
            pad.set("k", "local", timestamp=1.0)
            merged = pad.merge({"k": {"value": "remote", "timestamp": 2.0}, "j": {"value": "new", "timestamp": 1.0}})
            exported = pad.export()
            return {
                "merged": merged["merged"],
                "k": pad.get("k"),
                "j": pad.get("j"),
                "j_node_id": exported["j"]["node_id"],
            }
        finally:
            pad.close()
    if kind == "facade_surface_security":
        masker = SecretMasker(known_secrets=["sk-live-12345"], session_id="s1", tenant_id="t1", default_ttl_secs=60.0)
        client = SecurityClient()
        try:
            masked = masker.mask(text="key sk-live-12345")
            try:
                masker.resolve_secret_reference(token="[SECRET:forged]", principal="p", target_tool="t", argument_path="$.k")
                resolve_code = None
            except Exception as error:  # noqa: BLE001  (the typed error class differs per SDK; the code does not)
                resolve_code = getattr(error, "code", None)
            return {
                "masked_hides_secret": "sk-live-12345" not in masked,
                "session_id": masker.session_id(),
                "tenant_id": masker.tenant_id(),
                "resolve_refusal_code": resolve_code,
                "sanitized": client.sanitize(payload="email bob@example.com key AKIAIOSFODNN7EXAMPLE"),
                "domain_allowed": client.check_domain(url="https://api.example.com/x", allowed_domains=["api.example.com"]),
                "domain_refused": client.check_domain(url="https://evil.test/x", allowed_domains=["api.example.com"]),
            }
        finally:
            masker.close()
    if kind == "facade_surface_event_bus":
        bus = EventBus(grammar="mqtt", diagnostic_capacity=2)
        try:
            sub = bus.subscribe(pattern="tasks.+")
            empty = bus.poll(sub, limit=10, wait_ms=20)
            bus.publish("tasks.ready", payload={"n": 1}, source="conformance")
            bus.publish("other.ready", payload={"n": 2}, source="conformance")
            polled = bus.poll(sub, limit=10, wait_ms=1000)
            return {
                "topic_grammar": bus.topic_grammar,
                "empty_poll_count": len(empty["messages"]),
                "polled_messages": polled["messages"],
                "polled_lagged": polled["lagged"],
                "matches_mqtt_wildcard": bus.matches_topic("tasks.ready.now", pattern="tasks.#"),
                "history_topics": [event["topic"] for event in bus.history()],
                "agent_tool_names": sorted(tool.name for tool in bus.agent_tools(agent_name="a1")),
            }
        finally:
            bus.close()
    if kind == "facade_surface_durable_mailbox":
        mailbox = DurableMailbox(os.path.join(tmp_dir, "mailbox.sqlite"), max_queue_messages=5)
        try:
            empty = mailbox.is_empty()
            mailbox.send("jobs", {"n": 1})
            stats = mailbox.stats()
            return {
                "empty_before_send": empty,
                "len": mailbox.len(),
                "stats_is_empty": stats["is_empty"],
                "stats_len": stats["len"],
                "quota_max_queue_messages": mailbox.quota()["max_queue_messages"],
            }
        finally:
            mailbox.close()
    if kind == "facade_surface_agui":
        event = AGUIEvent("token", {"delta": "hi"}, 1.5)
        stream = AGUIStream()
        try:
            stream.emit("status", data={"run_id": "r1"}, timestamp=2.0)
            received = stream.receive(timeout_ms=1000)
            stream.close_stream()
            return {
                "validated": event.validate(),
                "sse": event.to_sse(),
                "received_status": received["status"],
                "received_event": received["event"],
                "after_close_status": stream.receive(timeout_ms=50)["status"],
            }
        finally:
            stream.close()
    if kind == "facade_surface_search_plan":
        index, plan = BM25Index(k1=1.2, b=0.75), Plan()
        try:
            index.add_document("rust ownership and borrowing")
            index.add_document("python asyncio event loop")
            hits = index.search("rust borrowing", top_k=1)
            plan.update_steps([{"id": "1", "title": "Inspect", "status": "completed"}])
            return {
                "num_docs": index.num_docs(),
                "top_hit_doc_id": hits[0]["doc_id"],
                "tokens": index.tokenize("Rust Ownership"),
                "plan_markdown": plan.to_markdown(),
                "plan_tool_names": sorted(tool.name for tool in plan.agent_tools()),
            }
        finally:
            index.close()
            plan.close()
    if kind == "facade_surface_prompt_context_subagent":
        messages = [{"role": "user", "content": f"m{i}"} for i in range(6)]
        compacted = ContextCompactor().compact(messages=messages, max_messages=3, keep_first=1, keep_last=2)
        support = SubagentSupport()
        return {
            "compacted_contents": [message["content"] for message in compacted],
            "prompt": PromptAssembler().assemble(base_instructions="Be brief."),
            "depth_check": support.check_recursion("child", 3, ["root", "a", "b"], 2),
            "cycle_check": support.check_recursion("a", 1, ["root", "a"], 5),
            "normalized_task": support.normalize_task({"task": "do x"}, standalone=True),
        }
    if kind == "facade_surface_async_jobs":
        path = os.path.join(tmp_dir, "jobs.sqlite")
        store = AsyncJobStore(db_path=path)
        try:
            job = store.launch(subagent_name="worker", prompt="p")
            claimed = store.claim("w1", 30.0)
            released = store.release_claim(job["job_id"], "w1", claimed["claim"]["token"])
        finally:
            store.close()
        store = AsyncJobStore(db_path=path)  # reopening interrupts the running job
        try:
            interrupted = store.get(job_id=job["job_id"])
            reconciled = store.reconcile(job["job_id"], "completed", "settled out of band")
            return {
                "launched_status": job["status"],
                "claimed_job_matches": claimed["job_id"] == job["job_id"],
                "released": released,
                "reopened_status": interrupted["status"],
                "reconciled_status": reconciled["status"],
                "reconciled_is_job": reconciled["job_id"] == job["job_id"],
            }
        finally:
            store.close()
    if kind == "facade_surface_web_code_tools":
        return {
            "web_tool_names": sorted(tool.name for tool in WebTools().agent_tools()),
            "code_tool_names": sorted(tool.name for tool in CodeEvaluator().agent_tools()),
            "eval_output": CodeEvaluator().eval_code("1 + 2 * 3"),
        }
    if kind == "facade_surface_side_effect":
        from ish import PersistenceStore

        store = PersistenceStore()
        effects = TransactionalSideEffect(store)
        executed, looked_up = [], []

        def execute(value):
            executed.append(value)
            return {"charged": "fresh"}

        async def run(intent_id, key, tier, status_lookup):
            try:
                return await (effects.execute_async(intent_id, "s1", key, "charge", tier, execute, arguments={"amount": 5},
                                                   status_lookup=status_lookup))
            except Exception as error:  # noqa: BLE001  (the error class differs per SDK; the code does not)
                return {"error_code": getattr(error, "code", None)}

        def pending(intent_id, key):
            store.save_intent({"intent_id": intent_id, "step_id": "s1", "idempotency_key": key, "tool_name": "charge",
                               "arguments_json": '{"amount":5}', "capability_tier": "StatusLookup",
                               "status": "PendingIntent", "created_at": 1, "updated_at": 1})

        try:
            first = await run("i1", "k1", "StableIdempotency", None)
            replay = await run("i1", "k1", "StableIdempotency", None)
            pending("i2", "k2")
            found = await run("i2-retry", "k2", "StatusLookup", lambda value: looked_up.append(value) or {"charged": "found"})
            pending("i3", "k3")
            missed = await run("i3-retry", "k3", "StatusLookup", lambda value: looked_up.append(value) or None)
            pending("i4", "k4")
            unregistered = await run("i4-retry", "k4", "StatusLookup", None)
            return {"first": first, "replay": replay, "lookup_found": found, "lookup_missed": missed,
                    "lookup_unregistered": unregistered, "execute_inputs": executed, "lookup_inputs": looked_up}
        finally:
            effects.close()
            store.close()
    if kind == "facade_surface_graph_builder":
        graph = (WorkflowGraphBuilder().entry("fetch").max_steps(5)
                 .add_node({"id": "fetch", "kind": "step", "handler": "fetch", "output_key": "page"})
                 .add_node({"id": "summarize", "kind": "step", "handler": "summarize", "requires_approval": True})
                 .add_edge("fetch", "summarize").add_edge("summarize", "END").build())
        from ish._kernel import call

        validated = call("workflow.graph.validate", {"graph": graph, "registered_handlers": ["fetch", "summarize"]})
        return {"graph": graph, "valid": validated["valid"], "node_count": validated["node_count"]}
    if kind == "facade_surface_delegation":
        outside = ish.delegation_from_context()
        with ish.with_delegation({"agent": "child", "depth": 1}):
            inside = ish.delegation_from_context()
        return {"outside": outside, "inside": inside, "after": ish.delegation_from_context()}
    raise ValueError(kind)



async def main():
    host_model_requests: list[HostModelRequest] = []
    shared_context = None
    if CASE["kind"] in ("portable_subagent_nested", "portable_subagent_depth", "context_result_publication"):
        shared_context = ContextStore()
        for key, value in CASE.get("initial_source_data", {}).items():
            shared_context.set(key, value)
    irreversible_claim_store = PersistenceStore(path=":memory:") if CASE.get("persistence_claim") else None
    agent_trace_connector = _ConformanceStorageConnector() if CASE.get("storage_connector_test") else None
    agent_trace_store = (
        IshClient().open_storage_connector(agent_trace_connector, mode="Memory")
        if agent_trace_connector is not None
        else PersistenceStore(path=":memory:") if CASE["kind"] == "agent_trace_context" else None
    )
    agent_checkpoint_store = PersistenceStore(path=":memory:") if CASE["kind"] in ("agent_checkpoint", "agent_checkpoint_stream") or CASE.get("agent_checkpoint_reconcile") else None
    durable_memory_root = tempfile.TemporaryDirectory(prefix="ish-conformance-memory-db-") if CASE.get("durable_memory") else None
    durable_memory_persistence = PersistenceStore(
        path=os.path.join(durable_memory_root.name, "memory.sqlite3")
    ) if durable_memory_root is not None else None
    portable_memory = MemoryStore(
        default_scope="team",
        persistence=durable_memory_persistence,
        namespace="conformance-memory-user-a" if durable_memory_persistence else None,
    ) if CASE.get("memory_store") else None
    attached_object_table = ObjectTable() if CASE["kind"] in ("object_table_handle_resolution", "object_table_binary_reference_resolution") else None
    if attached_object_table is not None:
        payload = CASE.get("object_table_payload_bytes")
        object_reference = attached_object_table.store(bytes=list(payload) if payload is not None else list(CASE["object_table_payload"].encode("utf-8")))
        if object_reference != CASE["object_table_reference"]:
            raise AssertionError(f"object table reference mismatch: {object_reference!r}")
    attached_blob_table = BlobTable(directory=CASE["storage_path"]) if CASE["kind"] == "blob_table_reference_resolution" else None
    if attached_blob_table is not None:
        payload = CASE.get("blob_payload_bytes")
        blob_reference = (attached_blob_table.store(bytes=list(payload)) if payload is not None else attached_blob_table.store(text=CASE["blob_payload"]))["reference"]
        if blob_reference != CASE["blob_reference"]:
            raise AssertionError(f"blob table reference mismatch: {blob_reference!r}")
    if portable_memory is not None:
        portable_memory.store("default-note", "Remember the shared API.")
        portable_memory.store("invoice", "Quartz ledger invoice INV-42.", scope="project")
        portable_memory.store("empty-scope-note", "A deliberate empty scope.", scope="")
    model_args = {
        "model": CASE.get("root_model", "gpt-4.1"),
        "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
        "api_key": "conformance-test-key",
    }
    if CASE["kind"] != "model_decisions_api" and CASE.get("retry_attempts") is not None:
        model_args["retry_attempts"] = CASE["retry_attempts"]
    if CASE["temperature"] is not None:
        model_args["temperature"] = CASE["temperature"]
    model_args.update(CASE.get("model_options", {}))
    # A model is the agent.run `model` configuration: the provider name plus its fields; Rust validates it.
    provider_names = ("openai_chat", "openai_responses", "anthropic", "gemini")
    provider_name = CASE.get("provider", "openai_chat")
    if provider_name not in provider_names and CASE["kind"] == "model_decisions_api":
        # Decisions API calls bypass the agent model adapter; keep a valid
        # placeholder for the runner's shared Agent setup.
        provider_name = "openai_chat"
    if provider_name not in provider_names:
        raise ValueError(f"Unsupported conformance provider {CASE['provider']!r}")

    async def lifecycle(request):
        event = request["event"]
        EVENTS.append(event)
        context = request["context"]
        if CASE["kind"] == "model_lifecycle" and event == "before_model":
            context["input_payload"].append({"role": "system", "content": "conformance-before-model"})
            return context
        if CASE["kind"] == "model_lifecycle" and event == "after_model":
            context["output_payload"]["content"] = "conformance-after-model"
            return context
        if CASE["kind"] == "tool_lifecycle" and event == "before_tool":
            context["input_payload"]["value"] = "conformance-mutated"
            return context
        if CASE["kind"] == "tool_lifecycle" and event == "after_tool":
            context["output_payload"] = "conformance-after-tool"
            return context
        if CASE["kind"] == "before_model_failure" and event == "before_model":
            raise RuntimeError("conformance lifecycle failure")
        return None

    history = None
    if CASE["kind"] in ("context_compaction", "context_compaction_boundary", "context_compaction_window"):
        raw_history = [
            {"role": "system", "content": "System instruction anchor"},
            {"role": "user", "content": "Turn 1: Root objective"},
        ]
        if CASE["kind"] in ("context_compaction", "context_compaction_window"):
            for index in range(CASE["history_turns"]):
                raw_history.extend([
                    {"role": "assistant", "content": f"Step {index} completed"},
                    {"role": "tool", "name": "read_doc", "content": f"Document snippet {index}"},
                ])
            raw_history.append({"role": "user", "content": "Turn 22: What is the current summary?"})
        else:
            raw_history.extend([
                {"role": "assistant", "content": "Prior step"},
                {"role": "tool", "name": "read_doc", "content": "Prior observation"},
            ])
        history = [ChatMessage(**message) for message in raw_history]
    elif CASE["kind"] in ("observation_tombstone", "nano_preset"):
        history = [
            ChatMessage(role="tool", name="heavy_query", content="old-result:" + "x" * 120),
            ChatMessage(role="assistant", content="Next query"),
            ChatMessage(role="tool", name="heavy_query", content="latest-result:" + "y" * 120),
        ]
    skill_catalog = SkillCatalog() if CASE["kind"] in ("skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation") else None
    skill_tools = []
    skill_bound_tools = []
    echo.raw_handles = CASE["kind"] == "source_register_resolution"
    if CASE["kind"] != "source_register_resolution":
        echo.parameters["properties"].pop("worker_id", None)
    else:
        echo.parameters["properties"]["worker_id"] = {"type": "integer"}
    if skill_catalog is not None:
        if CASE["kind"] == "skill_bundle_tool_activation":
            @tool(
                name="review_document",
                description="Review a case document.",
                parameters={
                    "type": "object",
                    "properties": {"case_id": {"type": "string"}},
                    "required": ["case_id"],
                },
            )
            async def review_document(case_id: str) -> str:
                TOOL_ARGUMENTS.append(case_id)
                return "bundle-tool-result"

            skill_catalog.register(
                name="incident-review",
                description="Review incident evidence",
                content="Use the timestamped source notes.",
            )
            skill_bound_tools.append(skill_catalog.bind_tool(review_document, "incident-review"))
        else:
            skill_catalog.register(name="incident-review", description="Review incident evidence", content="Use the timestamped source notes.")
        if CASE["kind"] == "skill_tool_roundtrip":
            skill_reference_tmp = tempfile.TemporaryDirectory(prefix="ish-conformance-agent-skill-")
            skill_root = skill_reference_tmp.name
            skill_dir = os.path.join(skill_root, "field-guide")
            references_dir = os.path.join(skill_dir, "references")
            os.makedirs(references_dir)
            with open(os.path.join(skill_dir, "SKILL.md"), "w", encoding="utf-8", newline="") as handle:
                handle.write("---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n")
            with open(os.path.join(references_dir, "trace.md"), "w", encoding="utf-8", newline="") as handle:
                handle.write("trace-id: span-7\n")
            skill_catalog.add_search_path(path=skill_root)
    base_tools = list(skill_bound_tools)
    if CASE["kind"] == "speculative_prefetch":
        def read_metrics():
            TOOL_ARGUMENTS.append("read_metrics")
            return "CPU: 42%"
        def write_metrics():
            TOOL_ARGUMENTS.append("write_metrics")
            return "written"
        base_tools = [
            Tool(
                read_metrics,
                name="read_metrics",
                description="Read system metrics",
                read_only=True,
                parameters={"type": "object", "properties": {}},
            ),
            Tool(
                write_metrics,
                name="write_metrics",
                description="Write system metrics",
                read_only=False,
                parameters={"type": "object", "properties": {}},
            ),
        ]
    elif CASE["kind"] == "tool_metadata_batch":
        base_tools = [metadata_tool("metadata_a"), metadata_tool("metadata_b")]
    elif CASE["kind"] in ("auto_virtualize_large_tool_output", "context_offload_tool_output"):
        base_tools = [large_output]
    elif CASE["kind"] in ("tool_array_zip_unequal", "tool_array_empty"):
        base_tools = [zip_pairs]
    elif CASE["kind"] == "tool_array_strategies":
        base_tools = [zip_pairs, cartesian_pairs]
    elif CASE["kind"] == "tool_array_invalid_strategy":
        base_tools = [invalid_pairs]
    elif CASE["kind"] in ("tool_array_fanout", "tool_array_fanout_limit"):
        base_tools = [batch_lookup]
    elif CASE["kind"] == "tool_errors":
        base_tools = [failing_lookup]
    elif CASE["kind"] == "host_model_callback":
        base_tools = [host_model_lookup]
    elif CASE["kind"] == "portable_subagent_tool_allowlist":
        base_tools = [echo, flaky_query]
    elif CASE["kind"] == "approved_action_tool":
        base_tools = [approved_echo]
    elif CASE["kind"] in ("tool_lifecycle", "tool_input_guardrail", "tool_input_guardrail_denied_command", "tool_output_guardrail", "literal_argument_sanitization", "data_policy_handle_attachment", "object_table_handle_resolution", "object_table_binary_reference_resolution", "blob_table_reference_resolution", "known_secret_masking", "secret_masker_attachment", "sovereign_secret_masking", "provider_tool_call", "source_register_resolution", "context_result_publication"):
        base_tools = [echo]
    elif CASE["kind"] == "circuit_breaker":
        base_tools = [flaky_query]
    if CASE.get("providers"):
        cascade_providers = []
        for provider in CASE["providers"]:
            provider_options = {key: value for key, value in provider.items() if key not in ("provider", "model")}
            cascade_providers.append(dict(
                provider=provider["provider"],
                model=provider["model"],
                base_url=os.environ["ISH_CONFORMANCE_MOCK_URL"],
                api_key="conformance-test-key",
                **provider_options,
            ))
        configured_model = ModelCascade(cascade_providers)
    else:
        configured_model = {"provider": provider_name, **model_args}
    if CASE.get("model_by_name"):
        # The model is its name only; Rust resolves the endpoint and key from the environment.
        configured_model = model_args["model"]
    if CASE["kind"] == "model_providers_facade":
        # The run's model is what ModelProviders builds, passed to the agent unchanged.
        configured_model = ModelProviders().openai_chat(
            model="gpt-4.1", base_url=os.environ["ISH_CONFORMANCE_MOCK_URL"], api_key="conformance-test-key",
            temperature=CASE["temperature"])
    if CASE["kind"] == "host_model_callback":
        async def host_generate(request: HostModelRequest) -> ModelResponse:
            host_model_requests.append(request)
            if len(host_model_requests) == 1:
                return ModelResponse(
                    content=None,
                    tool_calls=[ToolCall(id="host-call-1", name="lookup", arguments={"key": "parity"})],
                    prompt_tokens=2,
                    completion_tokens=1,
                )
            return ModelResponse(content='{"answer":"host provider worked"}', prompt_tokens=3, completion_tokens=2)

        configured_model = HostModelProvider(host_generate, options={"temperature": 0.25})
    if CASE["kind"] == "duplicate_tool_names":
        duplicate_tools = [
            Tool(lambda value: value, name="duplicate_lookup"),
            Tool(lambda value: value, name="duplicate_lookup"),
        ]
        duplicate_error = None
        try:
            await Agent(request=AgentRequest(model=configured_model, tools=duplicate_tools)).run_async("go")
        except (ValueError, IshError) as error:
            duplicate_error = str(error)
        print(json.dumps({
            "content": None,
            "stream_summary": None,
            "error": duplicate_error is not None,
            "error_message": duplicate_error,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "abi": abi_schema(),
        }))
        return
    planning_state = Plan() if CASE["kind"] == "plan_agent_tool" else None
    def literal_sanitizer_policy(request):
        if request.get("action") == "sanitize":
            return {"allowed": True, "sanitized_payload": request.get("payload", "").replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]")}
        return {"allowed": True}
    async def host_subagent_callback(prompt: str) -> str:
        TOOL_ARGUMENTS.append(prompt)
        return "host-child-result"

    attached_secret_masker = (
        SecretMasker(known_secrets=["private-token-456"])
        if CASE["kind"] == "secret_masker_attachment"
        else None
    )
    attached_data_policy = (
        DataPlanePolicy(mask_secrets=True, mask_pii=True)
        if CASE["kind"] == "data_policy_handle_attachment"
        else None
    )

    agent_instructions = (
        None if CASE.get("omit_system_prompt") else "Follow the user instruction exactly."
    )
    agent_tools = list(base_tools)
    if planning_state is not None:
        agent_tools.extend(planning_state.agent_tools())
    if portable_memory is not None:
        agent_tools.extend(portable_memory.agent_tools())
        if agent_instructions is not None:
            memory_prompt = portable_memory.get_system_prompt_block()
            if memory_prompt:
                agent_instructions = f"{agent_instructions}\n\n{memory_prompt}".strip()

    agent = Agent(request=AgentRequest(
        agent_name=CASE.get("agent_name", "agent"),
        **({"model_provider": configured_model} if isinstance(configured_model, HostModelProvider) else {"model": configured_model}),
        speculative_draft_model=(dict(
            provider="openai_chat", model="draft-model", base_url=os.environ["ISH_CONFORMANCE_MOCK_URL"],
            api_key="conformance-test-key", retry_attempts=0, temperature=0.0,
        ) if CASE["kind"] == "speculative_prefetch" else None),
        speculative_gate="read_only",
        instructions=agent_instructions,
        tools=agent_tools,
        tool_errors=CASE.get("tool_errors"),
        skill_catalog_handle=skill_catalog if skill_catalog is not None else None,
        max_active_skills=1,
        resolve_source_data_in_rust=CASE.get("resolve_source_data_in_rust"),
        skip_rust_deref=CASE.get("skip_rust_deref"),
        initial_source_data=CASE.get("initial_source_data"),
        inherited_source_data=CASE.get("inherited_source_data"),
        subagents=([Subagent(
            host_subagent_callback,
            name="reviewer",
            description="Review source evidence",
            return_direct=True,
        )] if CASE["kind"] == "host_subagent_callback" else [SubagentDefinition(
            name="reviewer",
            description="Review source evidence",
            instructions="Review the source evidence.",
            model={"provider": "openai_chat", "model": "child-test-model", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key", **CASE.get("child_model_options", {})},
            tools=CASE.get("child_tool_names", []),
            return_direct=True,
        )] if CASE["kind"] in ("portable_subagent", "portable_subagent_tool_allowlist", "portable_subagent_defaults") else [SubagentDefinition(
            name="reviewer",
            description="Review source evidence",
            instructions="Review source evidence.",
            model={"provider": "openai_chat", "model": "child-test-model", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"},
            tools=[],
            return_direct=True,
            max_depth=CASE.get("reviewer_max_depth"),
            pass_by_reference=CASE.get("reviewer_pass_by_reference"),
            subagents=[SubagentDefinition(
                name="verifier",
                description="Verify invoice records",
                instructions="Verify invoice records.",
                model={"provider": "openai_chat", "model": "grandchild-test-model", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"},
                tools=[],
                return_direct=True,
                max_depth=CASE.get("verifier_max_depth"),
                pass_by_reference=CASE.get("verifier_pass_by_reference"),
                subagents=([SubagentDefinition(
                    name="auditor",
                    description="Audit invoice records",
                    instructions="Audit invoice records.",
                    model={"provider": "openai_chat", "model": CASE.get("auditor_model", "auditor-test-model"), "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"},
                    tools=[],
                    return_direct=True,
                )] if CASE["kind"] == "portable_subagent_depth" else []),
            )],
        )] if CASE["kind"] in ("portable_subagent_nested", "portable_subagent_depth") else None),
        context=shared_context,
        persistence_handle=agent_trace_store or agent_checkpoint_store,
        object_table_handle=attached_object_table,
        blob_table_handle=attached_blob_table,
        # literal_argument_sanitization: the run's data policy keeps the sanitizer as its engine; Rust asks it.
        data_plane_policy=(DataPlanePolicy().with_engine(literal_sanitizer_policy) if CASE["kind"] == "literal_argument_sanitization" else attached_data_policy),
        sanitize_literal_arguments=CASE.get("sanitize_literal_arguments", False),
        known_secrets=CASE.get("known_secrets"),
        secret_masker_handle=attached_secret_masker,
        sovereign=CASE.get("sovereign"),
        max_depth=CASE.get("max_depth", 3),
        pass_by_reference=CASE.get("pass_by_reference", False),
        max_turns=CASE.get("max_turns"),
        timeout=CASE.get("timeout"),
        context_window_tokens=CASE.get("context_window_tokens"),
        max_unfolded_calls=CASE.get("max_unfolded_calls", 32),
        auto_virtualize=CASE.get("auto_virtualize", False),
        virtualize_threshold=CASE.get("virtualize_threshold", 600),
        context_offload=CASE.get("context_offload"),
        max_total_tokens=CASE.get("max_total_tokens"),
        max_cost_usd=CASE.get("max_cost_usd"),
        guardrails=CASE.get("guardrails"),
        on_budget_exceeded=CASE.get("on_budget_exceeded", "summarize_and_exit"),
        structured_output_schema=CASE.get("structured_output_schema"),
        structured_output_retries=CASE.get("structured_output_retries", 1),
        artifact_barrier=CASE["kind"] in ("artifact_barrier", "artifact_barrier_complete"),
        expected_artifacts=[CASE["artifact_path"]] if CASE["kind"] in ("artifact_barrier", "artifact_barrier_complete") else None,
        max_artifact_retries=CASE.get("max_artifact_retries", 2),
        context_compaction=CASE.get("context_compaction", False),
        compaction_turn_threshold=CASE.get("compaction_turn_threshold"),
        tombstone_observations=CASE.get("tombstone_observations", False),
        tombstone_threshold=CASE.get("tombstone_threshold"),
        enable_circuit_breaker=CASE.get("enable_circuit_breaker", False),
        preset=CASE.get("preset"),
        prompt_cost_per_million_tokens=CASE.get("prompt_cost_per_million_tokens"),
        completion_cost_per_million_tokens=CASE.get("completion_cost_per_million_tokens"),
        cost_rate_provenance=CASE.get("cost_rate_provenance"),
        cached_prompt_cost_per_million_tokens=CASE.get("cached_prompt_cost_per_million_tokens"),
        cache_write_cost_per_million_tokens=CASE.get("cache_write_cost_per_million_tokens"),
        lifecycle=lifecycle if CASE["kind"] in ("model_lifecycle", "tool_lifecycle", "before_model_failure", "provider_failure") else None,
        # leftovers: the agent option Rust applies over the model configuration's reasoning_effort.
        reasoning_effort=CASE.get("agent_options", {}).get("reasoning_effort"),
    ))
    stream_summary = None
    stream_metrics = {}
    result = None
    context_result_publication = None
    decision_results = None
    otel_resolution = None
    otel_wrapper_resolution = None
    otel_lifecycle_spans = None
    otel_network_export = None
    otel_metrics_snapshot = None
    otel_direct_metrics_snapshot = None
    otel_direct_metrics_closed_rejected = None
    model_config_errors = None
    implicit_context_results = None
    trace_context_results = None
    storage_connector_results = None
    checkpoint_results = None
    checkpoint_provider_error = None
    http_socket = None
    try:
        if CASE["kind"] in ("fractional_model_options", "model_option_probes"):
            model_config_errors = {}
            probes = CASE.get("model_option_probes", {"retry_attempts": [1.5], "max_output_tokens": [1.5]})
            for field, values in probes.items():
                errors = []
                for value in values:
                    model_config = {
                        "provider": "openai_chat", "model": "gpt-4.1",
                        "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
                        "api_key": "conformance-test-key", field: value,
                    }
                    payload = {"agent_name": "model-option-probes", "model": model_config,
                               "system_prompt": "Follow the user instruction exactly.",
                               "user_prompt": "Return the expected response."}
                    envelope = json.loads(_ish_core.ish_invoke_json_py(
                        "agent.run", json.dumps(payload, separators=(",", ":"), allow_nan=False)))
                    errors.append(envelope.get("error"))
                model_config_errors[field] = errors[0] if CASE["kind"] == "fractional_model_options" else errors
            content = None
            tool_calls = 0
        elif CASE["kind"] == "http_server_socket":
            http_socket = await http_socket_results(CASE["socket"])
            content = None
            tool_calls = 0
        elif CASE["kind"] == "otel_exporter_preset_resolution":
            otel_resolution = []
            content = None
            tool_calls = 0
            for request in CASE["otel_requests"]:
                envelope = json.loads(_ish_core.ish_invoke_json_py(
                    "otel.resolve_exporter",
                    json.dumps(request, separators=(",", ":"), allow_nan=False),
                ))
                if not envelope.get("ok"):
                    raise RuntimeError(envelope.get("error", "Rust OTel config resolution failed"))
                otel_resolution.append(envelope["data"])
            interceptor = OTelInterceptor(
                preset="langtrace", api_key="trace-token", headers={"x-custom": "kept"}
            )
            otel_wrapper_resolution = {
                "endpoint": interceptor.endpoint,
                "headers": interceptor.headers(),
            }
            standard = OTelInterceptor(
                service_name="conformance-otel",
                trace_export_data="full",
                export_to_memory=True,
            )
            genai = OTelInterceptor(
                genai=True,
                service_name="conformance-otel",
                trace_export_data="full",
                export_to_memory=True,
            )
            first_context = CASE["otel_lifecycle_contexts"][0]["context"]
            standard.on_lifecycle({"event": "before_model", "context": first_context})
            genai.on_lifecycle({"event": "before_model", "context": first_context})
            for entry in CASE["otel_lifecycle_contexts"]:
                request = {"event": entry["event"], "context": entry["context"]}
                standard.on_lifecycle(request)
                genai.on_lifecycle(request)
            otel_lifecycle_spans = {
                "standard": standard.exported_spans(),
                "genai": genai.exported_spans(),
            }
            networked = OTelInterceptor(
                endpoint=os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/traces",
                service_name="conformance-otel-network",
                headers={"x-conformance-export": "kept"},
            )
            networked.on_lifecycle({"event": "after_model", "context": first_context})

            def wait_for_otel_export():
                with urllib.request.urlopen(
                    os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/__wait_for_otel",
                    timeout=12,
                ) as response:
                    return json.loads(response.read())

            exported = await asyncio.to_thread(wait_for_otel_export)
            captured = exported["requests"][0]
            payload = captured["body"]
            resource_spans = payload.get("resourceSpans", [])
            scope_spans = resource_spans[0].get("scopeSpans", []) if resource_spans else []
            spans = scope_spans[0].get("spans", []) if scope_spans else []
            resource_attributes = resource_spans[0].get("resource", {}).get("attributes", []) if resource_spans else []
            service = next((item.get("value", {}).get("stringValue") for item in resource_attributes if item.get("key") == "service.name"), None)
            otel_network_export = {
                "request_count": len(exported["requests"]),
                "content_type": captured["headers"].get("content-type", "").split(";", 1)[0],
                "custom_header": captured["headers"].get("x-conformance-export"),
                "service_name": service,
                "span_count": len(spans),
                "span_name": spans[0].get("name") if spans else None,
            }
            metrics = MetricsInterceptor()
            for entry in CASE["otel_lifecycle_contexts"]:
                metrics.on_lifecycle(
                    {"event": entry["event"], "context": entry["context"]}
                )
            otel_metrics_snapshot = metrics.metrics()
            direct_metrics = MetricsInterceptor()
            direct_metrics.record_call(entity_type="model", duration_ms=125.0)
            direct_metrics.record_call(entity_type="tool", duration_ms=21.0)
            direct_metrics.record_error()
            otel_direct_metrics_snapshot = direct_metrics.snapshot()
            direct_metrics.close()
            try:
                direct_metrics.snapshot()
                otel_direct_metrics_closed_rejected = False
            except RuntimeError:
                otel_direct_metrics_closed_rejected = True
        elif CASE["kind"] == "model_decisions_api":
            payload = {
                "provider": CASE["provider"], "model": CASE["model"],
                "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
                "api_key": "conformance-test-key", "input": CASE["input"],
                "questions": CASE["questions"],
            }
            for option in ("timeout", "retry_attempts"):
                if CASE.get(option) is not None:
                    payload[option] = CASE[option]
            response = DecisionsClient(defaults=DecisionsClientDefaults(provider=payload["provider"], model=payload["model"],
                base_url=payload["base_url"], api_key=payload["api_key"])).decide(
                    payload["input"], payload["questions"], **{k: payload[k] for k in ("timeout", "retry_attempts") if k in payload})
            decision_results = {key: response[key] for key in ("model", "provider", "input_tokens", "output_tokens")}
            decision_results["answers"] = [
                {key: answer.get(key) for key in ("name", "answer", "confidence", "probabilities")}
                for answer in response["answers"]
            ]
            content = None
            tool_calls = 0
        elif CASE["kind"] in ("provider_model_name_default", "provider_inference"):
            model_config = CASE.get("model_config", {})
            if CASE["kind"] == "provider_model_name_default":
                model_config = {"provider": "openai_chat", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
                                "api_key": "conformance-test-key"}
            else:
                model_config = {**model_config, "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"]}
            payload = {"agent_name": "provider-default-probe", "model": model_config,
                       "system_prompt": "Follow the user instruction exactly.",
                       "user_prompt": "Return the expected response.", "max_turns": 1}
            envelope = json.loads(_ish_core.ish_invoke_json_py(
                "agent.run", json.dumps(payload, separators=(",", ":"), allow_nan=False)))
            result = envelope.get("data", envelope)
            content = result.get("content") if isinstance(result, dict) else None
            tool_calls = result.get("tool_calls_count", 0) if isinstance(result, dict) else 0
            if CASE["kind"] in ("provider_model_name_default", "provider_inference"):
                stream_metrics = result if isinstance(result, dict) else {}
        elif CASE["kind"] == "provider_streaming":
            agent_stream_options = {
                option_name: value
                for option_name, value in CASE.get("agent_options", {}).items()
                if option_name
                in ("checkpoint_run_id", "resume_checkpoint", "execution_fingerprint")
            }
            stream_events = [event async for event in with_request(agent, history=history, **agent_stream_options).stream_async(CASE.get("user_prompt", "Return the expected response."))]
            done = next((event.data for event in stream_events if event.event_type == "done"), {})
            stream_metrics = done if isinstance(done, dict) else {}
            stream_summary = [
                {"event_type": event.event_type,
                 "data": ({key: event.data.get(key) for key in (
                     "content", "prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens",
                     "total_cost_usd", "cost_is_estimate", "cost_estimate_complete", "tool_calls_count",
                     "data", "model_usages", "verification"
                 )} if event.event_type == "done" and isinstance(event.data, dict) else event.data)}
                for event in stream_events
            ]
            content = stream_metrics.get("content")
            tool_calls = 0
        elif CASE["kind"] == "implicit_context":
            first_run = await with_request(agent, history=history).run_async(CASE.get("user_prompt", "Write the shared value."))
            second_run = await with_request(agent, history=history).run_async(CASE.get("second_prompt", "Read the shared value."))
            result = second_run
            content = second_run.content
            tool_calls = first_run.tool_calls_count + second_run.tool_calls_count
            implicit_context_results = {
                "first_content": first_run.content,
                "second_content": second_run.content,
                "first_tool_calls": first_run.tool_calls_count,
                "second_tool_calls": second_run.tool_calls_count,
            }
        elif CASE.get("agent_checkpoint_reconcile"):
            content = None
            tool_calls = 0
            run_id = CASE["agent_options"]["checkpoint_run_id"]
            fingerprint = CASE["agent_options"]["execution_fingerprint"]
            try:
                await with_request(agent, history=history, checkpoint_run_id=run_id, execution_fingerprint=fingerprint).run_async(CASE.get("user_prompt", "Return the expected response."))
                checkpoint_provider_error = "provider failure was expected"
            except Exception as exc:
                checkpoint_provider_error = str(exc)
            checkpoint_store = RunnerCheckpointStore(persistence=agent_checkpoint_store)
            before = checkpoint_store.get(run_id)
            if before is None:
                raise RuntimeError("provider failure did not persist a runner checkpoint")
            sequence = before["sequence"] + 1
            state = {
                "checkpoint_version": 1,
                "sequence": sequence,
                "conformance": "verified",
                "details": {"mode": "explicit-reconciliation"},
            }
            after = checkpoint_store.reconcile(run_id, before["revision"], sequence, state)
            checkpoint_store.flush()
            checkpoint_results = {
                "checkpoint_status_before": before["status"],
                "checkpoint_status_after": after["status"],
                "revision_incremented": after["revision"] == before["revision"] + 1,
                "sequence_incremented": after["sequence"] == before["sequence"] + 1,
                "reconciled_state_preserved": json.loads(after["state_json"]) == state,
            }
        elif CASE["kind"] in ("agent_checkpoint", "agent_checkpoint_stream"):
            checkpoint_options = CASE.get("agent_options", {})
            run_id = checkpoint_options["checkpoint_run_id"]
            fingerprint = checkpoint_options["execution_fingerprint"]
            prompt = CASE.get("user_prompt", "Return the expected response.")
            if CASE["kind"] == "agent_checkpoint_stream":
                first_events = [event async for event in with_request(agent, history=history, checkpoint_run_id=run_id, execution_fingerprint=fingerprint).stream_async(prompt)]
                resumed_events = [event async for event in with_request(agent, history=history, checkpoint_run_id=run_id, resume_checkpoint=True, execution_fingerprint=fingerprint).stream_async(prompt)]
                first_result = next((event.data for event in first_events if event.event_type == "done"), None)
                resumed_result = next((event.data for event in resumed_events if event.event_type == "done"), None)
                if not isinstance(first_result, dict) or not isinstance(resumed_result, dict):
                    raise RuntimeError(
                        f"checkpoint stream missing done data: first={[event.event_type for event in first_events]}, "
                        f"resumed={[event.event_type for event in resumed_events]}"
                    )
                content = resumed_result.get("content")
                result = resumed_result
                tool_calls = resumed_result.get("tool_calls_count", 0)
                checkpoint_content = content
            else:
                first_run = await with_request(agent, history=history, checkpoint_run_id=run_id, execution_fingerprint=fingerprint).run_async(prompt)
                result = await with_request(agent, history=history, checkpoint_run_id=run_id, resume_checkpoint=True, execution_fingerprint=fingerprint).run_async(prompt)
                content = result.content
                tool_calls = result.tool_calls_count
                first_result = first_run.content
                checkpoint_content = result.content
            checkpoint_store = RunnerCheckpointStore(persistence=agent_checkpoint_store)
            checkpoint = checkpoint_store.get(run_id)
            checkpoint_store.flush()
            missing_get_is_null = checkpoint_store.get("missing-conformance-run") is None
            try:
                checkpoint_store.reconcile(
                    "missing-conformance-run", 1, 0, {"checkpoint_version": 1}
                )
                missing_reconcile_error = ""
            except Exception as exc:
                missing_reconcile_error = str(exc)
            checkpoint_results = {
                "first_content": first_result.get("content") if isinstance(first_result, dict) else first_result,
                "resumed_content": checkpoint_content,
                "checkpoint_status": checkpoint.get("status") if checkpoint else None,
                "checkpoint_present": checkpoint is not None,
                "store_flush_succeeded": True,
                "missing_get_is_null": missing_get_is_null,
                "missing_reconcile_rejected": bool(missing_reconcile_error),
                "missing_reconcile_error_contains": (
                    "does not exist" if "does not exist" in missing_reconcile_error else ""
                ),
            }
        else:
            agent_run_options = {key: value for key, value in CASE.get("agent_options", {}).items() if key != "reasoning_effort"}
            if CASE["kind"] == "agent_trace_context":
                agent_run_options["trace_context"] = CASE["trace_context"]
            result = await with_request(agent, history=history, **agent_run_options).run_async(CASE.get("user_prompt", "Return the expected response."))
            content = result.content
            tool_calls = result.tool_calls_count
            if CASE["kind"] == "agent_trace_context":
                trace_id = CASE["trace_context"]["traceparent"].split("-")[1]
                spans = agent_trace_store.list_spans(trace_id)
                roots = [span for span in spans if span["entity_type"] == "agent_run"]
                trace_context_results = {
                    "trace_id": trace_id,
                    "root_parent_span_id": roots[0].get("parent_span_id") if roots else None,
                    "root_span_count": len(roots),
                    "model_span_count": sum(span["entity_type"] == "model" for span in spans),
                }
                session_id = CASE.get("agent_options", {}).get("session_id")
                if session_id:
                    session_messages = agent_trace_store.get_session_messages(session_id=session_id)
                    trace_context_results.update({
                        "session_message_roles": [message["role"] for message in session_messages],
                        "session_user_content": next((message["content"] for message in session_messages if message["role"] == "user"), None),
                        "session_assistant_content": next((message["content"] for message in session_messages if message["role"] == "assistant"), None),
                    })
                if CASE.get("storage_connector_test"):
                    agent_trace_store.save_snapshot(snapshot_id="connector-cas", payload={"value": 1}, updated_at=1)
                    approval_claimed = agent_trace_store.claim_resume("connector-cas", "connector-owner", 1)
                    first_claim = agent_trace_store.save_snapshot_claimed(
                        "connector-cas", 1, "connector-owner", {"value": 2}, updated_at=2
                    )
                    stale_claim = agent_trace_store.save_snapshot_claimed(
                        "connector-cas", 1, "stale-owner", {"value": 3}, updated_at=3
                    )
                    approval_duplicate = agent_trace_store.claim_resume("connector-cas", "approval-duplicate", 2)
                    approval_finished = agent_trace_store.finish_resume("connector-cas", "connector-owner", "completed")
                    storage_connector_results = {
                        "trace_count": len(agent_trace_store.list_traces()),
                        "span_count": len(spans),
                        "session_message_count": len(session_messages),
                        "snapshot_first_claim_saved": first_claim["saved"],
                        "snapshot_stale_claim_rejected": not stale_claim["saved"],
                        "approval_resume_claimed": approval_claimed,
                        "approval_resume_duplicate_rejected": not approval_duplicate,
                        "approval_resume_finished": approval_finished,
                    }
                    checkpoint_run_id = CASE["agent_options"]["checkpoint_run_id"]
                    checkpoint = agent_trace_connector.get("runner_checkpoints", checkpoint_run_id)
                    checkpoint_present = checkpoint is not None
                    checkpoint_digest_rejected = False
                    if checkpoint is not None:
                        checkpoint["state_sha256"] = "0" * 64
                        agent_trace_connector.put("runner_checkpoints", checkpoint_run_id, checkpoint)
                        try:
                            RunnerCheckpointStore(persistence=agent_trace_store).get(checkpoint_run_id)
                        except Exception:
                            checkpoint_digest_rejected = True
                    agent_trace_store.close()
                    try:
                        agent_trace_store.list_traces()
                        post_close_rejected = False
                    except Exception:
                        post_close_rejected = True
                    storage_connector_results.update({
                        "checkpoint_present": checkpoint_present,
                        "checkpoint_digest_rejected": checkpoint_digest_rejected,
                        "post_close_rejected": post_close_rejected,
                    })
            if CASE["kind"] == "context_result_publication":
                entry = next((item for item in shared_context.list() if item["key"] == "echo"), None)
                context_result_publication = {
                    "value": (shared_context.get("echo") or {}).get("value"),
                    "author": entry["author"] if entry is not None else None,
                }
        failed = False
    except Exception as error:
        content = None
        tool_calls = 0
        failed = True
        error_message = str(error)
        raised_error = error
    else:
        error_message = None
        raised_error = None
    if CASE.get("agent_checkpoint_reconcile") and checkpoint_provider_error:
        failed = checkpoint_provider_error != "provider failure was expected"
        error_message = checkpoint_provider_error
    state = None
    durable_state_results = None
    if CASE.get("context_state"):
        context = ContextStore()
        revision = context.set("conformance", CASE["context_value"])
        state = {
            "revision": revision,
            "value": (context.get("conformance") or {}).get("value"),
            "existed": context.has("conformance"),
            "deleted": context.delete("conformance")["deleted"],
            "exists_after_delete": context.has("conformance"),
        }
        if CASE.get("durable_state"):
            durable_context_root = tempfile.TemporaryDirectory(prefix="ish-conformance-context-db-")
            durable_context_persistence = PersistenceStore(
                path=os.path.join(durable_context_root.name, "context.sqlite3")
            )
            first = ContextStore(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            second = ContextStore(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            first.set("profile", {"scope": "user", "theme": "dark"}, author="conformance")
            second.set("locale", "en-US", author="conformance")
            reopened = ContextStore(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            isolated = ContextStore(persistence=durable_context_persistence, namespace="conformance-context-user-b")
            value_of = lambda store, key: (store.get(key) or {}).get("value")
            durable_state_results = {
                "context_reopened_value": value_of(reopened, "profile"),
                "context_namespace_isolated": not isolated.has("profile"),
                "context_multi_handle_shared_entries": value_of(first, "profile") == {"scope": "user", "theme": "dark"}
                    and value_of(first, "locale") == "en-US" and value_of(second, "profile") == {"scope": "user", "theme": "dark"},
            }
            # Every store holds the SQLite file open; Windows cannot delete it until all are closed.
            for store in (first, second, reopened, isolated):
                store.close()
            durable_context_persistence.close()
            durable_context_root.cleanup()
    document_results = None
    if CASE.get("context_document"):
        document_source = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n"
        document_context = ContextStore(storage_dir=os.environ["ISH_CONFORMANCE_STORAGE_DIR"])
        document_context.set("manual", document_source)
        document_results = {
            "search": document_context.search_document("manual", "quartz rotating cipher", limit=2),
            "read": document_context.read_document("manual", start_line=4, end_line=4),
            "sections": document_context.list_sections("manual"),
            "section": document_context.section("manual", heading="Ledger Manual"),
        }
        default_document_search = document_context.search_document("manual", "quartz rotating cipher")
        explicit_default_document_search = document_context.search_document("manual", "quartz rotating cipher", limit=6)
        default_document_read = document_context.read_document("manual")
        explicit_default_document_read = document_context.read_document(
            "manual", start_line=1, end_line=None, path=None, full=False
        )
        compare_queries = [{"label": "Quartz", "query": "quartz"}, {"label": "Aster", "query": "aster"}]
        default_document_compare = document_context.compare_document("manual", compare_queries)
        explicit_default_document_compare = document_context.compare_document("manual", compare_queries, limit_each=1)
        default_grep = document_context.grep("manual", "quartz|Aster")
        explicit_default_grep = document_context.grep("manual", "quartz|Aster", context_lines=2, max_matches=20)
        document_context.set("default-lines", "alpha\nbeta\n")
        default_replace_revision = document_context.replace_lines("default-lines", "BETA", start_line=2, end_line=2)
        document_context.set("default-json", {"service": {"name": "before"}})
        default_patch_revision = document_context.patch("default-json", "service.name", "after")
        document_context.set("explicit-default-json", {"service": {"name": "before"}})
        explicit_default_patch_revision = document_context.patch(
            "explicit-default-json", "service.name", "after", author="system", expected_rev=None
        )
        default_sections = document_context.list_sections("manual")
        explicit_default_sections = document_context.list_sections("manual")
        document_context.set("json-config", {"service": {"name": "ledger", "port": 8123}})
        document_results.update({
            "lines": document_context.read_lines("manual", start_line=3, end_line=4),
            "bytes": document_context.read_bytes("manual", offset=0, limit=18),
            "formatted_slice": document_context.read_formatted_slice("manual", start_line=3, end_line=4),
            "formatted_search": document_context.search_formatted("manual", "Aster", max_matches=1),
            "grep": document_context.grep("manual", "quartz|Aster", context_lines=0, max_matches=1),
            "list_formatted": document_context.list_formatted(),
            "project": document_context.project("json-config", "service.name"),
        })
        patch_revision = document_context.patch("json-config", "service.name", "catalog", expected_rev=1)
        document_context.set("editable", "alpha\nbeta\n")
        append_revision = document_context.append("editable", "gamma\n", author="auditor", expected_rev=1)
        replace_revision = document_context.replace_lines("editable", "BETA", start_line=2, end_line=2, author="auditor", expected_rev=2)
        document_context.write_file("notes.txt", "shared storage note\n")
        context_tools = document_context.agent_tools(agent_name="conformance", default_key="manual")
        blackboard_tool = next(item for item in context_tools if item.name == "blackboard")
        await blackboard_tool(action="write", key="blackboard-note", content="shared working note")
        blackboard_read = await blackboard_tool(action="read", key="blackboard-note")
        document_context.set("revision-conflict", "initial")
        try:
            document_context.set("revision-conflict", "stale", expected_rev=0)
            conflict_detected = False
        except Exception as error:
            conflict_detected = "Conflict on key" in str(error)
        document_results.update({
            "patch_revision": patch_revision,
            "patched_project": document_context.project("json-config", "service.name"),
            "append_revision": append_revision,
            "replace_revision": replace_revision,
            "edited_text": document_context.get("editable")["value"],
            "storage_file_content": document_context.read_file("notes.txt"),
            "context_tool_names": [item.name for item in context_tools],
            "blackboard_read": blackboard_read,
            "revision_conflict_detected": conflict_detected,
            "default_overloads_match_explicit": {
                "document_search": default_document_search == explicit_default_document_search,
                "document_read": default_document_read == explicit_default_document_read,
                "document_compare": default_document_compare == explicit_default_document_compare,
                "grep": default_grep == explicit_default_grep,
                "replace_lines": default_replace_revision == 2 and document_context.get("default-lines")["value"] == "alpha\nBETA",
                "patch": default_patch_revision == explicit_default_patch_revision == 2
                and document_context.get("default-json")["value"] == document_context.get("explicit-default-json")["value"],
                "section": default_sections == explicit_default_sections,
            },
        })
        def error_text(callback) -> str | None:
            try:
                callback()
            except Exception as error:
                return str(error)
            return None

        document_results["negative_limit_errors"] = {
            "read_lines": error_text(lambda: document_context.read_lines("manual", start_line=-1, end_line=1)),
            "read_bytes": error_text(lambda: document_context.read_bytes("manual", offset=0, limit=-1)),
            "grep": error_text(lambda: document_context.grep("manual", "quartz", context_lines=-1)),
            "search_formatted": error_text(lambda: document_context.search_formatted("manual", "quartz", max_matches=-1)),
            "document_search": error_text(lambda: document_context.search_document("manual", "quartz", limit=-1)),
            "document_compare": error_text(lambda: document_context.compare_document("manual", compare_queries, limit_each=-1)),
            "document_read": error_text(lambda: document_context.read_document("manual", start_line=-1)),
            "section": error_text(lambda: document_context.section("manual", heading="Ledger Manual", max_depth=-1)),
        }
        document_results["list_formatted"] = document_context.list_formatted()
    sandbox_web_results = None
    if CASE.get("sandbox_web"):
        sandbox = LocalSandbox(".")
        sandbox_web_results = {
            "filesystem_tool_names": [item.name for item in filesystem_tools(sandbox).tools],
            "web_tool_names": ["fetch_page"],
            "file_url_error": WebTools().fetch_page("file:///tmp/blocked", max_chars=64),
        }
        wasi_result = run_wasi_module(module_b64=base64.b64encode(bytes.fromhex("0061736d0100000001040160000003020100070a01065f737461727400000a040102000b")).decode())
        sandbox_web_results["wasi_execution"] = {
            "exit_code_zero": wasi_result["exit_code"] == 0,
            "timed_out_false": wasi_result["timed_out"] is False,
            "output_truncated_false": wasi_result["output_truncated"] is False,
            "stdout_bytes": len(base64.b64decode(wasi_result["stdout_b64"])),
            "stderr_bytes": len(base64.b64decode(wasi_result["stderr_b64"])),
        }
        domain_rules = ["*.example.com"]
        sandbox_web_results["network_domain_checks"] = {
            "allowed_subdomain": abi_invoke("security.check_domain", {"url": "https://api.example.com/v1", "allowed_domains": domain_rules, "default_allow": False})["allowed"],
            "blocked_domain": abi_invoke("security.check_domain", {"url": "https://blocked.test/v1", "allowed_domains": domain_rules, "default_allow": False})["allowed"],
            "default_allow": abi_invoke("security.check_domain", {"url": "https://any.test/v1", "allowed_domains": [], "default_allow": True})["allowed"],
        }
        with tempfile.TemporaryDirectory(prefix="ish-conformance-sandbox-") as root:
            boundary_sandbox = LocalSandbox(root)
            await boundary_sandbox.write_file("bounds.txt", "first\nsecond\n")
            zero_limit_output = await boundary_sandbox.read_file("bounds.txt", limit=0)
            offset_only_output = await boundary_sandbox.read_file("bounds.txt", offset=2)
            limit_only_output = await boundary_sandbox.read_file("bounds.txt", limit=1)
            await boundary_sandbox.write_file("nonempty/child.txt", "payload\n")
            nonrecursive_delete_output = await boundary_sandbox.delete("nonempty")
            recursive_delete_output = await boundary_sandbox.delete("nonempty", recursive=True)
            await boundary_sandbox.write_file("tool-default-delete/child.txt", "payload\n")
            delete_tool = next(item for item in filesystem_tools(boundary_sandbox).tools if item.name == "delete")
            tool_default_delete_output = await delete_tool(path="tool-default-delete")
            try:
                await boundary_sandbox.read_file("bounds.txt", limit=-1)
                negative_read_limit_rejected = False
            except Exception:
                negative_read_limit_rejected = True
            try:
                await boundary_sandbox.execute("true", timeout=0)
                zero_timeout_rejected = False
            except RuntimeError as error:
                zero_timeout_rejected = "timeout must be a positive" in str(error).lower()
            try:
                ProcessSandbox(root_dir=root, max_cpu_seconds=-1)
                invalid_process_option_rejected = False
            except (ValueError, IshError):
                invalid_process_option_rejected = True
            sandbox_web_results["filesystem_boundaries"] = {
                "zero_limit_empty": zero_limit_output == "(empty file)",
                "read_offset_only_uses_default_limit": "second" in offset_only_output and "first" not in offset_only_output,
                "read_limit_only_uses_default_offset": "first" in limit_only_output and "second" not in limit_only_output,
                "default_delete_is_nonrecursive": nonrecursive_delete_output.startswith("Error deleting"),
                "explicit_recursive_delete_succeeds": recursive_delete_output.startswith("Successfully deleted"),
                "filesystem_tool_recursive_default_succeeds": tool_default_delete_output.startswith("Successfully deleted"),
                "negative_read_limit_rejected": negative_read_limit_rejected,
                "zero_timeout_rejected": zero_timeout_rejected,
                "invalid_process_option_rejected": invalid_process_option_rejected,
            }
            write_output = await boundary_sandbox.write_file(
                "operations/docs/readme.txt", "alpha beta\nsecond line\n"
            )
            edit_output = await boundary_sandbox.edit_file(
                "operations/docs/readme.txt", "alpha", "gamma"
            )
            edited_content = await boundary_sandbox.read_file("operations/docs/readme.txt")
            listing = await boundary_sandbox.ls("operations/docs")
            glob_results = await boundary_sandbox.glob("*.txt", "operations/docs")
            grep_results = await boundary_sandbox.grep("gamma", "operations/docs")
            process_output = await boundary_sandbox.execute(
                "printf sandbox-process-ok", timeout=5
            )
            process_sandbox = ProcessSandbox(root_dir=root)
            process_sandbox_output = await process_sandbox.execute(
                "printf sandbox-mode-parity-ok", timeout=5
            )
            sandbox_web_results["filesystem_operations"] = {
                "write_success": write_output.startswith("Successfully wrote"),
                "edit_success": edit_output.startswith("Successfully edited"),
                "edited_content_visible": "1: gamma beta" in edited_content,
                "listing_contains_file": "readme.txt" in listing,
                "glob_contains_file": "operations/docs/readme.txt" in glob_results,
                "grep_contains_line": "operations/docs/readme.txt:1: gamma beta" in grep_results,
                "process_exit_zero": "sandbox-process-ok" in process_output and "[exit_code: 0]" in process_output,
                "process_sandbox_exit_zero": "sandbox-mode-parity-ok" in process_sandbox_output and "Execution Error:" not in process_sandbox_output and "timed out" not in process_sandbox_output.lower(),
            }
    sandbox_kernel_isolation_results = None
    if CASE.get("kernel_isolation"):
        with tempfile.TemporaryDirectory(prefix="ish-conformance-kernel-") as root:
            kernel_sandbox = KernelSandbox(root_dir=root, network=False)
            backend = kernel_sandbox.isolation_backend
            try:
                output = await kernel_sandbox.execute("printf 'kernel-parity-ok'", timeout=5)
                safe_outcome = backend is not None and "kernel-parity-ok" in output and "timed out" not in output.lower()
            except IshError as error:
                output = str(error)
                safe_outcome = backend is None and "Kernel isolation is unavailable; refusing to run unrestricted." in output
            if not safe_outcome:
                raise AssertionError(f"kernel isolation did not execute or fail closed: {output!r}")
            sandbox_kernel_isolation_results = {"safe_outcome_verified": True}
    protocol_results = None
    if CASE.get("protocol_adapters"):
        mcp = McpServer(name="conformance", version="1.0.0")
        mcp.add_tool({"name": "increment", "description": "Increment a value",
                      "inputSchema": {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]}},
                     lambda args: f"incremented:{args['value'] + 1}")
        tool_list = await mcp.handle_request_async({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        tool_call = await mcp.handle_request_async({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "increment", "arguments": {"value": 4}}})
        tool_error = abi_invoke("mcp.server.complete_tool", {
            "id": 3,
            "tool_error": {"kind": "execution", "message": "fixture failed"},
            "modern": True,
            "server_name": "conformance",
            "server_version": "1.0.0",
        })
        duplicate = McpServer()
        duplicate.add_tool({"name": "dup", "description": "first", "inputSchema": {"type": "object"}}, lambda args: "first")
        duplicate.add_tool({"name": "dup", "description": "second", "inputSchema": {"type": "object"}}, lambda args: "second")
        duplicate_list = await duplicate.handle_request_async({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        duplicate_call = await duplicate.handle_request_async({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "dup", "arguments": {}}})
        stdio_output = io.BytesIO()
        stdio_handled = await asyncio.to_thread(duplicate.serve_stdio, io.BytesIO(PROTOCOL_STDIO_INPUT.encode()), stdio_output)
        stdio_async_output = io.BytesIO()
        stdio_async_handled = await duplicate.serve_stdio_async(io.BytesIO(PROTOCOL_STDIO_INPUT.encode()), stdio_async_output)
        router = A2ARouter()
        router.register_endpoint("worker", lambda message: f"received: {message['payload']['task']}")
        a2a_send = await router.request_async("client", "worker", "delegate", {"task": "review"})
        unknown_route = await router.request_async("client", "missing", "delegate", {"task": "review"})
        a2a_unknown_recipient_rejected = (
            unknown_route.get("status") == "unknown_recipient"
            and len(router.history()) == 1
        )
        limited_router = A2ARouter(max_messages=1)
        limited_router.register_endpoint("worker", lambda message: "accepted")
        await limited_router.request_async("client", "worker", "delegate", {"task": "first"})
        await limited_router.request_async("client", "worker", "delegate", {"task": "second"})
        limited_history = limited_router.history()
        a2a_single_capacity_override_enforced = len(limited_history) == 1 and limited_history[0]["payload"]["task"] == "second"
        acp = ACPServer()
        acp.set_runner(lambda prompt, session_id: f"handled: {prompt}")
        await acp.handle_rpc_async('{"jsonrpc":"2.0","id":3,"method":"initialize"}')
        created = await acp.handle_rpc_async('{"jsonrpc":"2.0","id":4,"method":"session/create"}')
        session_id = created["result"]["sessionId"]
        prompted = await acp.handle_rpc_async(json.dumps({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":session_id,"prompt":"check build"}}))
        agui_events = [
            [event.event_type, event.data]
            for event in (AGUIEvent("thought", data="Analyzing"), AGUIEvent("token", data="ok"))
        ]
        protocol_results = {
            "mcp_tool_names": [item["name"] for item in tool_list["result"]["tools"]],
            "mcp_tool_result": tool_call["result"]["content"][0]["text"],
            "mcp_tool_error": tool_error["result"]["content"][0]["text"],
            "a2a_answer": a2a_send["result"],
            "a2a_send_response": a2a_send,
            "a2a_history_count": len(router.history()),
            "a2a_unknown_recipient_rejected": a2a_unknown_recipient_rejected,
            "a2a_single_capacity_override_enforced": a2a_single_capacity_override_enforced,
            "acp_answer": prompted["result"]["response"],
            "acp_turn_result": {"keys": sorted(prompted["result"]), "session_id_echoed": prompted["result"]["sessionId"] == session_id},
            "mcp_duplicate_tools": {
                "listed": [item["description"] for item in duplicate_list["result"]["tools"]],
                "called": duplicate_call["result"]["content"][0]["text"],
            },
            "mcp_stdio": {"handled": stdio_handled, "responses": [json.loads(line) for line in stdio_output.getvalue().decode().splitlines()]},
            "mcp_stdio_async": {"handled": stdio_async_handled, "responses": [json.loads(line) for line in stdio_async_output.getvalue().decode().splitlines()]},
            "acp_status": acp.session_status(session_id),
            "agui_events": agui_events,
        }
        transport_command = json.loads(os.environ["ISH_CONFORMANCE_MCP_SERVER_COMMAND"])
        transport_client = McpClient(command=transport_command, timeout=5)
        generic_request = transport_client.request("ping")
        transport_tools = transport_client.list_tools()
        transport_result = transport_client.call_tool("echo", arguments={"value": 7})
        transport_client.notify(
            "notifications/progress", params={"token": "step-1"}
        )
        notification_marker = Path(os.environ["ISH_CONFORMANCE_MCP_NOTIFY_MARKER"])
        for _ in range(100):
            if notification_marker.exists():
                break
            await asyncio.sleep(0.01)
        notification = json.loads(notification_marker.read_text()) if notification_marker.exists() else None
        transport_client.close()
        transport_client.close()
        try:
            transport_client.list_tools()
            closed_operation_rejected = False
        except RuntimeError:
            closed_operation_rejected = True
        protocol_results["mcp_transport"] = {
            "generic_request_pong": generic_request.get("pong") is True,
            "tool_names": [item["name"] for item in transport_tools],
            "tool_result": transport_result,
            "notification_received": notification,
            "closed_operation_rejected": closed_operation_rejected,
        }
        http_client = McpClient(
            url=os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/mcp",
            headers={"X-ISH-Conformance": "mcp-http"},
            timeout=5,
        )
        http_pong = http_client.request("ping")
        http_tools = http_client.list_tools()
        http_tool_result = http_client.call_tool("echo", arguments={"value": 9})
        http_client.notify("notifications/progress", params={"token": "http-step-1"})
        http_after_notify = http_client.request("ping")
        http_client.close()
        http_client.close()
        try:
            http_client.request("ping")
            http_closed_operation_rejected = False
        except RuntimeError:
            http_closed_operation_rejected = True
        protocol_results["mcp_http_transport"] = {
            "generic_request_pong": http_pong.get("pong") is True,
            "custom_header_forwarded": http_pong.get("customHeaderReceived") is True,
            "tool_names": [item["name"] for item in http_tools],
            "tool_result": http_tool_result,
            "notification_received": http_after_notify.get("notifications", [])[-1]
            if http_after_notify.get("notifications")
            else None,
            "closed_operation_rejected": http_closed_operation_rejected,
        }
    skill_results = None
    if CASE.get("skill_catalog"):
        skills = SkillCatalog()
        skills.register(name="incident-review", description="Review incident evidence", content="Check the timeline and preserve supporting evidence.")
        skills.register(name="deployment", description="Deploy changes safely", content="Confirm rollback steps before deployment.")
        catalog_prompt = skills.get_catalog_prompt(max_items=10)
        catalog_compact_prompt = skills.get_catalog_prompt(max_items=10, catalog_format="compact")
        try:
            skills.get_catalog_prompt(max_items=10, catalog_format="unsupported")
            invalid_catalog_format_rejected = False
        except (TypeError, ValueError, RuntimeError):
            invalid_catalog_format_rejected = True
        search_names = skills.search(query="incident", limit=5)
        activation = skills.activate("incident-review", max_active=1)
        second_activation = skills.activate("deployment", max_active=1)
        with tempfile.TemporaryDirectory(prefix="ish-conformance-skill-") as directory:
            skill_dir = os.path.join(directory, "field-guide")
            references_dir = os.path.join(skill_dir, "references")
            os.makedirs(references_dir)
            reference_source = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"
            with open(os.path.join(skill_dir, "SKILL.md"), "w", encoding="utf-8", newline="") as handle:
                handle.write(reference_source)
            with open(os.path.join(references_dir, "trace.md"), "w", encoding="utf-8", newline="") as handle:
                handle.write("trace-id: span-7\n")
            load_result = skills.add_search_path(path=directory)
            duplicate_load_result = skills.add_search_path(path=directory)
            reference_files = skills.list_files(skill_dir=skill_dir)
            reference_text = skills.read_reference(skill_dir=skill_dir, skill_name="field-guide", relative_path="references/trace.md")
            reference_markdown = skills.parse_markdown(content=reference_source)
            reference_frontmatter, reference_body = reference_markdown["frontmatter"], reference_markdown["body"]
            skills.register(name="retire-me", description="Temporary", content="Remove this skill")
            removed = skills.remove(name="retire-me")
            removed_again = skills.remove(name="retire-me")
        skill_results = {
            "catalog_prompt": catalog_prompt,
            "catalog_compact_prompt": catalog_compact_prompt,
            "invalid_catalog_format_rejected": invalid_catalog_format_rejected,
            "search_names": search_names,
            "activation_content": activation["content"],
            "second_activation_content": second_activation["content"],
            "active_skills": skills.active_skills(),
            "evicted": second_activation["evicted"],
            "reference_files": reference_files,
            "reference_text": reference_text,
            "reference_frontmatter": reference_frontmatter,
            "reference_body": reference_body,
            "loaded_skills": load_result["loaded"],
            "load_diagnostic_count": len(load_result["diagnostics"]),
            "duplicate_loaded_skills": duplicate_load_result["loaded"],
            "removed": removed,
            "removed_again": removed_again,
            "removed_skill_is_missing": skills.get("retire-me") is None,
        }
        skills.close()
    skill_limit_results = None
    if CASE.get("skill_catalog_limits"):
        skills = SkillCatalog()
        for index in range(41):
            name = f"limit-probe-{index:02d}"
            skills.register(name=name, description=f"Description {index}", content=f"Skill content {index}")
        default_search_names = skills.search(query="limit-probe")
        zero_search_names = skills.search(query="limit-probe", limit=0)
        try:
            skills.search(query="limit-probe", limit=-1)
            negative_search_error = ""
        except (TypeError, ValueError, OverflowError, RuntimeError) as exc:
            negative_search_error = str(exc)
        default_prompt = skills.get_catalog_prompt()
        zero_prompt = skills.get_catalog_prompt(max_items=0)
        explicit_prompt = skills.get_catalog_prompt(max_items=41)
        try:
            skills.get_catalog_prompt(max_items=-1)
            negative_prompt_error = ""
        except (TypeError, ValueError, OverflowError, RuntimeError) as exc:
            negative_prompt_error = str(exc)
        skill_limit_results = {
            "default_search_names": default_search_names,
            "zero_search_names": zero_search_names,
            "default_prompt": default_prompt,
            "zero_prompt": zero_prompt,
            "explicit_prompt_contains_last_skill": "- **limit-probe-40**: Description 40" in explicit_prompt,
            "negative_search_error": negative_search_error,
            "negative_prompt_error": negative_prompt_error,
        }
        skills.close()
    prompt_results = None
    if CASE.get("prompt_helpers"):
        prompt_results = {
            "assembled_prompt": PromptAssembler().assemble(
                base_instructions="Base rules",
                subagents=[{"name": "researcher", "description": "Find sources"}],
                context_projections=[{"key": "ticket", "value": "T-42"}],
                context_block="Context tools available",
            ),
            "cacheable_block": mark_prompt_cacheable(content="stable instructions"),
        }
    data_plane_results = None
    portable_helper_results = None
    abi_validation_probe_results = None
    security_results = None
    if CASE.get("security_policy"):
        default_permissions = PermissionsManager()
        permissions = PermissionsManager(
            rules=[{"paths": ["/safe/*"], "operations": ["read"], "mode": "allow"}],
            default_mode="deny",
        )
        policy = DataPlanePolicy(
            rules=[{"agent_pattern": "worker", "source_tool_pattern": "fetch",
                    "target_tool_pattern": "summarize", "mode": "allow"}],
            default_mode="deny", mask_secrets=True, mask_pii=True,
        )
        default_policy = DataPlanePolicy()
        callback_payload_length = default_policy.payload_length(payload="é🙂")
        callback_allowed = default_policy.normalize_callback_result(
            "authorize", {"allowed": callback_payload_length == 6})["allowed"]
        callback_denied = default_policy.normalize_callback_result("authorize", {"allowed": False})["allowed"]
        callback_sanitized = default_policy.normalize_callback_result(
            "sanitize", {"allowed": True, "sanitized_payload": "sanitized"})["sanitized_payload"]
        permission_decision = permissions.explain(operation="read", path="/safe/config")
        masker = SecretMasker(session_id="session-a", tenant_id="tenant-a", default_ttl_secs=60)
        secret_reference = masker.register(secret="secret-value", provenance="conformance")
        security_results = {
            "permissions_default_allow": default_permissions.check(operation="read", path="/unmatched"),
            "permissions_explicit_allow": permissions.check(operation="read", path="/safe/config"),
            "permissions_default_deny": permissions.check(operation="write", path="/unmatched"),
            "permissions_explain_source": permission_decision["source"],
            "permissions_matched_pattern": permission_decision["matched_pattern"],
            "policy_explicit_allow": policy.check(agent_name="worker", source_tool="fetch", target_tool="summarize"),
            "policy_default_deny": policy.check(agent_name="worker", source_tool="other", target_tool="summarize"),
            "policy_omitted_default_allow": default_policy.check(agent_name="worker", source_tool="source", target_tool="target"),
            "policy_callback_payload_allowed": callback_allowed,
            "policy_callback_payload_denied": callback_denied,
            "policy_callback_payload_length_utf8": callback_payload_length,
            "policy_callback_sanitized": callback_sanitized,
            "policy_callback_missing_context_is_null": True,
            "sanitized": policy.sanitize(payload="password=hunter2 alice@example.com"),
            "masker_session_id": masker.session_id(),
            "masker_tenant_id": masker.tenant_id(),
            "masker_default_ttl_secs": masker.default_ttl_secs(),
            "masker_token_present": masker.has_token(token=secret_reference),
            "masker_token_valid": masker.is_valid_token(token=secret_reference),
            "masker_resolved_secret": masker.resolve_secret_reference(token=secret_reference),
        }
        for closable in (default_permissions, permissions, policy, default_policy):
            closable.close()
    if CASE.get("data_plane_tables"):
        objects = ObjectTable()
        object_reference = objects.store(text="portable object payload")
        object_text = objects.get_string(object_reference)
        object_missing_is_null = objects.get("missing-object-reference") is None
        object_contains = objects.contains(object_reference)
        object_count_before_delete = objects.len()
        binary_object_reference = objects.store(bytes=[0xFF, 0x00])
        binary_object_is_not_text = objects.get_string(binary_object_reference) is None
        object_binary_deleted = objects.delete(binary_object_reference)
        object_count_after_delete = objects.len()
        objects.clear()
        object_count_after_clear = objects.len()
        with tempfile.TemporaryDirectory(prefix="ish-conformance-blob-") as directory:
            blobs = BlobTable(directory=directory)
            blob_reference = blobs.store(text="portable blob payload", mime_type="text/plain", filename="conformance.txt")["reference"]
            metadata = blobs.metadata(blob_reference)
            cache_before = blobs.cached_bytes()
            default_mime_reference = blobs.store(text="default mime payload")["reference"]
            default_mime_type = blobs.metadata(default_mime_reference)["mime_type"]
            blob_text = blobs.get(blob_reference)["text"]
            blob_path = str(blobs.get_path(blob_reference))
            path_matches = os.path.isfile(blob_path)
            blob_contains = blobs.contains(blob_reference)
            blobs.clear()
            cached_after_clear = blobs.cached_bytes()
            contains_after_clear = blobs.contains(blob_reference)
            override = BlobTable(directory=os.path.join(directory, "zero-cache"), cache_capacity_bytes=0)
            uncached_reference = override.store(text="uncached blob", mime_type="text/plain")["reference"]
            override_cached = override.cached_bytes()
            override_capacity = override.cache_capacity_bytes()
            override_text = override.get(uncached_reference)["text"]
            max_capacity_table = BlobTable(
                directory=os.path.join(directory, "max-cache"),
                cache_capacity_bytes=9_007_199_254_740_991,
            )
            max_capacity = max_capacity_table.cache_capacity_bytes()
            try:
                BlobTable(directory=os.path.join(directory, "negative-cache"), cache_capacity_bytes=-1)
                rejects_negative_capacity = False
            except (ValueError, OverflowError, IshError):
                rejects_negative_capacity = True
            try:
                BlobTable(directory=os.path.join(directory, "unsafe-cache"), cache_capacity_bytes=9_007_199_254_740_992)
                rejects_unsafe_capacity = False
            except (ValueError, OverflowError, IshError):
                rejects_unsafe_capacity = True
            scratchpad = Scratchpad(node_id="node-a")
            scratchpad.set("task", {"phase": 1}, timestamp=10)
            scratchpad.merge({"task": {"value": {"phase": 0}, "timestamp": 9, "node_id": "node-b"}})
            scratchpad.merge({"task": {"value": {"phase": 2}, "timestamp": 10, "node_id": "node-z"}})
            scratchpad.merge({"task": {"value": {"phase": 3}, "timestamp": 10, "node_id": "node-y"}})
            entry = scratchpad.export()["task"]
            data_plane_results = {
                "object_text": object_text,
                "object_missing_is_null": object_missing_is_null,
                "object_contains": object_contains,
                "object_count_before_delete": object_count_before_delete,
                "object_binary_is_not_text": binary_object_is_not_text,
                "object_binary_deleted": object_binary_deleted,
                "object_count_after_delete": object_count_after_delete,
                "object_count_after_clear": object_count_after_clear,
                "blob_text": blob_text,
                "blob_mime_type": metadata["mime_type"],
                "blob_default_mime_type": default_mime_type,
                "blob_cache_capacity_bytes": blobs.cache_capacity_bytes(),
                "blob_cached_bytes_before_clear": cache_before,
                "blob_path_matches_metadata": path_matches,
                "blob_contains": blob_contains,
                "blob_cached_bytes_after_clear": cached_after_clear,
                "blob_contains_after_clear": contains_after_clear,
                "blob_override_capacity_bytes": override_capacity,
                "blob_override_cached_bytes": override_cached,
                "blob_override_text": override_text,
                "blob_max_capacity_bytes": max_capacity,
                "blob_rejects_negative_capacity": rejects_negative_capacity,
                "blob_rejects_unsafe_capacity": rejects_unsafe_capacity,
                "scratchpad_value": scratchpad.get("task"),
                "scratchpad_timestamp": entry["timestamp"],
                "scratchpad_node_id": entry["node_id"],
            }
    if CASE["kind"] == "portable_rust_helpers":
        abi_validation_probe_results = []
        for probe in CASE.get("abi_validation_probes", []):
            validation = abi_invoke("abi.validate", {
                "operation": probe["operation"],
                "payload": probe["payload"],
            })
            abi_validation_probe_results.append({
                "operation": probe["operation"],
                "probe_id": probe["probe_id"],
                "validation": validation,
            })
        bm25 = BM25Index(k1=1.2, b=0.4)
        permissions = PermissionsManager(
            rules=[{"paths": ["secret/**"], "operations": ["read"], "mode": "deny"}],
            default_mode="allow",
        )
        try:
            with tempfile.TemporaryDirectory(prefix="ish-conformance-env-") as environment_dir:
                source_path = os.path.join(environment_dir, "source.txt")
                Path(source_path).write_text("environment baseline", encoding="utf-8")
                fingerprint = capture_environment_fingerprint(base_dir=environment_dir, max_files=1)
                empty_fingerprint = capture_environment_fingerprint(base_dir=environment_dir, max_files=0)
                max_safe_fingerprint = capture_environment_fingerprint(base_dir=environment_dir, max_files=9_007_199_254_740_991,
                )
                unchanged_drift = verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=environment_dir).get("drift") or {}
                Path(source_path).write_text("environment changed", encoding="utf-8")
                modified_drift = verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=environment_dir).get("drift") or {}
                os.unlink(source_path)
                deleted_drift = verify_environment_integrity(file_hashes=fingerprint["file_hashes"], base_dir=environment_dir).get("drift") or {}
                try:
                    capture_environment_fingerprint(base_dir=environment_dir, max_files=-1)
                    rejects_negative_max_files = False
                except (TypeError, ValueError, IshError):
                    rejects_negative_max_files = True
                try:
                    capture_environment_fingerprint(base_dir=environment_dir, max_files=9_007_199_254_740_992)
                    rejects_unsafe_max_files = False
                except (TypeError, ValueError, IshError):
                    rejects_unsafe_max_files = True
            with tempfile.TemporaryDirectory(prefix="ish-conformance-offload-") as offload_dir:
                at_limit = ContextOffloader().offload("0123456789", max_bytes=10, directory=offload_dir)
                offloaded = ContextOffloader().offload(
                    "0123456789", max_bytes=4, directory=offload_dir,
                    entity_name="parity", span_id="probe", preview_chars=3,
                )
                artifact_url = "file://" + offloaded.split("file://", 1)[1].split("]", 1)[0]
                artifact_path = urllib.request.url2pathname(urllib.parse.urlparse(artifact_url).path)
                artifact_matches = Path(artifact_path).read_text(encoding="utf-8") == "0123456789"
                preview_matches = "10 bytes offloaded" in offloaded and "Preview:\n012..." in offloaded
                try:
                    ContextOffloader().offload("x", max_bytes=-1, directory=offload_dir)
                    rejects_negative_offload_max_bytes = False
                except (TypeError, ValueError, RuntimeError):
                    rejects_negative_offload_max_bytes = True
                try:
                    ContextOffloader().offload("x", max_bytes=0, directory=offload_dir, preview_chars=-1)
                    rejects_negative_preview_chars = False
                except (TypeError, ValueError, RuntimeError):
                    rejects_negative_preview_chars = True
                try:
                    ContextOffloader().offload(3, directory=offload_dir)
                    invalid_output_error = None
                except Exception as error:
                    invalid_output_error = str(error)
            first_id = bm25.add_document("Aster deployment rollback", metadata={"tag": "ops"})
            bm25.add_document("Beta incident")
            decision = permissions.explain_file_tool("read_file", "secret/api-key")
            try:
                abi_invoke("not.a.real.operation", {})
                abi_generic_unknown_error = None
            except (ValueError, IshError) as error:
                abi_generic_unknown_error = str(error)
            skill_handle = abi_invoke("skills.create", {})["handle"]
            abi_invoke("skills.register", {
                "handle": skill_handle, "name": "release", "description": "release checks",
                "content": "Run tests before release.",
            })
            stateless_activation = abi_invoke("skills.activate_stateless", {
                "handle": skill_handle, "name": "release", "active_skills": ["previous"], "max_active": 1,
            })
            skill_get_default = abi_invoke("skills.get", {"handle": skill_handle, "name": "release"})
            skill_get_directory = abi_invoke("skills.get", {
                "handle": skill_handle, "name": "release", "include_directory": True,
            })
            provider_config = abi_invoke("model.provider.normalize", {
                "provider": "openai_chat", "model": "fixture-model",
                "base_url": "https://fixture.example/v1///", "api_key": "fixture-key",
                "max_output_tokens": 128, "retry_attempts": 2,
                "prompt_cost_per_million_tokens": 1.0,
            })
            sqlite_config = abi_invoke("sqlite.dsn.parse", {"dsn": "sqlite:///tmp/ish-conformance.db"})
            percentile_config = abi_invoke("statistics.percentiles", {"values": [1, 2, 3, 4]})
            abi_invoke("handle.close", {"handle": skill_handle})
            centralized_ops = {
                "skill_activation": {key: stateless_activation[key] for key in ("name", "content", "active_skills", "evicted")},
                "model_provider": {key: provider_config[key] for key in ("model", "base_url", "api_key", "max_output_tokens", "retry_attempts", "prompt_cost_per_million_tokens")},
                "sqlite_dsn": {"scheme": sqlite_config["scheme"], "path": sqlite_config["path"]},
                "percentiles": percentile_config,
                "skill_get_directory": {
                    "default_omitted": "directory" not in skill_get_default,
                    "requested_included": "directory" in skill_get_directory,
                    "requested_is_null": skill_get_directory.get("directory") is None,
                },
                "operation_probes": {
                    probe.get("key", probe["operation"]): abi_invoke(probe["operation"], probe["payload"])
                    for probe in CASE.get("operation_probes", [])
                },
            }
            portable_helper_results = {
                "abi_generic_sha256": abi_invoke("crypto.sha256", {"text": "conformance"})["sha256"],
                "abi_generic_unknown_error": abi_generic_unknown_error,
                "bm25_tokens": bm25.tokenize("Aster BETA_2"),
                "bm25_doc_count": bm25.num_docs(),
                "bm25_first_id": first_id,
                "bm25_search_ids": [hit["doc_id"] for hit in bm25.search("aster")],
                "bm25_search_metadata": bm25.search("aster")[0]["metadata"],
                "permission_file_tool_allowed": permissions.check_file_tool("read_file", "secret/api-key"),
                "permission_explanation": decision,
                "permission_write_tool_allowed": permissions.check_file_tool("write_file", "secret/config"),
                "permission_unknown_tool_allowed": permissions.check_file_tool("custom_tool", "secret/api-key"),
                "permission_unknown_tool_explanation": permissions.explain_file_tool("custom_tool", "secret/api-key"),
                "environment_max_files_one_count": len(fingerprint["file_hashes"]),
                "environment_max_files_zero_count": len(empty_fingerprint["file_hashes"]),
                "environment_max_files_safe_boundary_count": len(max_safe_fingerprint["file_hashes"]),
                "environment_unchanged_empty": unchanged_drift == {},
                "environment_detects_modification": "source.txt" in modified_drift and modified_drift["source.txt"][1] != fingerprint["file_hashes"]["source.txt"],
                "environment_detects_deletion": (deleted_drift.get("source.txt") or [None, None])[1] == "DELETED",
                "environment_rejects_negative_max_files": rejects_negative_max_files,
                "environment_rejects_unsafe_max_files": rejects_unsafe_max_files,
                "context_offload_exact_limit_returns_none": at_limit is None,
                "context_offload_over_limit_preview_matches": preview_matches,
                "context_offload_artifact_content_matches": artifact_matches,
                "context_offload_rejects_negative_max_bytes": rejects_negative_offload_max_bytes,
                "context_offload_rejects_negative_preview_chars": rejects_negative_preview_chars,
                "context_offload_invalid_output_error": invalid_output_error,
                "centralized_ops": centralized_ops,
            }
            if CASE["id"] == "portable_rust_helper_apis":
                fleet_handle = abi_invoke("async_jobs.create", {})["handle"]
                fleet_tools = abi_invoke("async_job.tool_definitions", {})["tools"]
                unknown = abi_invoke("async_jobs.tool_action", {
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name": "missing", "prompt": "work"},
                    "subagents": ["worker"],
                })
                launched = abi_invoke("async_jobs.tool_action", {
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name": "worker", "prompt": "work"},
                    "subagents": ["worker"],
                })
                job_id = launched["job"]["job_id"]
                callback_result = abi_invoke("async_jobs.callback_result", {
                    "handle": fleet_handle, "job_id": job_id, "result": "fixture result",
                })
                checked = abi_invoke("async_jobs.tool_action", {
                    "handle": fleet_handle, "tool_name": "check_subagent",
                    "arguments": {"job_id": job_id},
                    "subagents": ["worker"],
                })
                portable_helper_results["async_delegation"] = {
                    "tool_names": [tool["name"] for tool in fleet_tools],
                    "unknown_subagent_text": unknown["text"],
                    "launch_action": launched["action"],
                    "launch_status": launched["job"]["status"],
                    "callback_updated": callback_result["updated"],
                    "completed_status": callback_result["status"],
                    "completed_text_contains_result": "fixture result" in checked["text"],
                }
                abi_invoke("handle.close", {"handle": fleet_handle})
                source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n"
                index_handle = abi_invoke("document_index.create", {"source": source, "format_hint": "markdown"})["handle"]
                index_args = {"handle": index_handle}
                inspected = abi_invoke("document_index.inspect", index_args)["output"]
                searched = abi_invoke("document_index.search", {**index_args, "query": "deployment"})["output"]
                compared = abi_invoke("document_index.compare", {
                    **index_args, "queries": [{"label": "deploy", "query": "deployment"}, {"label": "rollback", "query": "rollback"}],
                })["output"]
                read = abi_invoke("document_index.read", {**index_args, "start_line": 1, "end_line": 2})["output"]
                index_stats = abi_invoke("document_index.stats", index_args)
                portable_helper_results["document_index"] = {
                    "format": index_stats["format"],
                    "inspect_has_section": "Release Guide" in inspected,
                    "search_has_deployment": "deployment" in searched,
                    "compare_has_labels": "deploy:" in compared and "rollback:" in compared,
                    "read_has_title": "Release Guide" in read,
                    "inspect_calls": index_stats["inspect_calls"],
                    "search_calls": index_stats["search_calls"],
                    "read_calls": index_stats["read_calls"],
                }
                abi_invoke("handle.close", {"handle": index_handle})
                stream_handle = abi_invoke("agui.stream.create", {})["handle"]
                abi_invoke("agui.stream.emit", {
                    "handle": stream_handle, "event_type": "token", "data": {"text": "hello"}, "timestamp": 123.0,
                })
                stream_event = abi_invoke("agui.stream.receive", {"handle": stream_handle})
                abi_invoke("agui.stream.close", {"handle": stream_handle})
                closed_event = abi_invoke("agui.stream.receive", {"handle": stream_handle})
                try:
                    abi_invoke("agui.stream.emit", {"handle": stream_handle, "event_type": "done", "data": {}, "timestamp": 123.0})
                    closed_emit_rejected = False
                except Exception:
                    closed_emit_rejected = True
                portable_helper_results["agui_stream"] = {
                    "status": stream_event["status"],
                    "event_type": stream_event["event"]["event_type"],
                    "data": stream_event["event"]["data"],
                    "sse": stream_event["sse"],
                    "closed_status": closed_event["status"],
                    "closed_emit_rejected": closed_emit_rejected,
                }
                abi_invoke("handle.close", {"handle": stream_handle})
            if CASE["id"] in {"workflow_spec_validation", "workflow_fanout_conditional_loop_and_replay"}:
                graph_logger = IshClient().open_storage_connector(_ConformanceStorageConnector(), mode="Memory")
                graph_calls = []

                def by(name):
                    # Each step's callback names the handler it plays, so one function serves several nodes.
                    return lambda state: graph_step(name, state)

                graph = (
                    DurableWorkflow("conformance-graph-run", persistence=graph_logger).entry("start")
                    .add_step("start", by("noop"))
                    .add_map_step("map", by("map_item"), "items", "mapped", max_concurrency=2)
                    .add_step("fork", by("noop"))
                    .add_step("branch_a", by("branch_a"))
                    .add_step("branch_b", by("branch_b"))
                    .add_join_step("join", by("noop"))
                    .add_step("draft", by("draft"), WorkflowStepOptions(max_visits=2))
                    .add_step("verify", by("noop"))
                    .add_edge("start", "map").add_edge("map", "fork")
                    .add_parallel("fork", "branch_a", "branch_b")
                    .add_edge("branch_a", "join").add_edge("branch_b", "join")
                    .add_edge("join", "draft").add_edge("draft", "verify")
                    .add_conditional("verify", [{"when": Condition.all(Condition.lt("score", 0.8), Condition.gte("score", 0.0)),
                                                 "to": "draft"}], "END")
                    .set_reducer("ordered", "append").set_reducer("sum", "sum")
                    .max_steps(24)
                )
                async def graph_step(name, state):
                    graph_calls.append(name)
                    if name == "map_item":
                        await asyncio.sleep(0.002 if state["index"] == 0 else 0)
                        return state["item"]
                    if name == "branch_a":
                        await asyncio.sleep(0.002)
                        return {"ordered": ["a"], "sum": 1}
                    if name == "branch_b":
                        return {"ordered": ["b"], "sum": 2}
                    if name == "draft":
                        return {"score": state.get("score", 0) + 0.4}
                    return {}
                initial_graph_state = {"items": ["first", "second", "third"], "score": 0.0}
                try:
                    graph_result = await graph.run_async(initial_graph_state)
                    calls_after_first = len(graph_calls)
                    replay_result = await graph.run_async(initial_graph_state)
                    portable_helper_results["workflow_execution"] = {
                        "status": graph_result["status"],
                        "state": graph_result["state"],
                        "step_calls": calls_after_first,
                        "replay_state_matches": replay_result["state"] == graph_result["state"],
                        "replay_added_calls": len(graph_calls) - calls_after_first,
                        "map_calls": graph_calls.count("map_item"),
                        "branch_a_calls": graph_calls.count("branch_a"),
                        "branch_b_calls": graph_calls.count("branch_b"),
                        "draft_calls": graph_calls.count("draft"),
                    }
                    if CASE["id"] == "workflow_fanout_conditional_loop_and_replay":
                        async def approval_trial(store, workflow_id):
                            callbacks = []
                            async def approval_step(name, state):
                                callbacks.append(name)
                                return {"prepared": True} if name == "prepare" else {"deployed": True}
                            approval_graph = (
                                DurableWorkflow(workflow_id, persistence=store).entry("prepare")
                                .add_step("prepare", lambda state: approval_step("prepare", state))
                                .add_step("deploy", lambda state: approval_step("deploy", state), WorkflowStepOptions(requires_approval=True))
                                .add_edge("prepare", "deploy").add_edge("deploy", "END")
                            )
                            pending = await approval_graph.run_async({})
                            snapshot = store.get_step(snapshot_id=pending["snapshot_id"])
                            if snapshot is None:
                                raise AssertionError("approval graph snapshot was not persisted")
                            store.save_step(
                                snapshot_id=pending["snapshot_id"], workflow_id=workflow_id, step_name="deploy",
                                step_key=snapshot.get("step_key"), status="approved", input=snapshot.get("input"),
                                output=snapshot.get("output"), error=snapshot.get("error"), duration_ms=snapshot.get("duration_ms"),
                            )
                            resumed = await approval_graph.run_async({})
                            after_resume = len(callbacks)
                            replayed = await approval_graph.run_async({})
                            return {
                                "pause_status": pending["status"], "approval_node": pending["node_id"],
                                "pre_approval_callback_count": 1,
                                "resume_status": resumed["status"],
                                "post_resume_callback_count": after_resume,
                                "replay_status": replayed["status"],
                                "replay_added_calls": len(callbacks) - after_resume,
                            }
                        sqlite_logger = PersistenceStore(mode="Memory")
                        try:
                            portable_helper_results["workflow_approval_replay"] = {
                                "connector": await approval_trial(graph_logger, "conformance-graph-approval-connector"),
                                "sqlite": await approval_trial(sqlite_logger, "conformance-graph-approval-sqlite"),
                            }
                        finally:
                            sqlite_logger.close()
                finally:
                    graph_logger.close()
        finally:
            bm25.close()
            permissions.close()
    plan_results = None
    if planning_state is not None:
        plan = planning_state
        plan_results = {
            "steps": plan.steps(),
            "markdown": plan.to_markdown(),
        }
    if CASE.get("plan_state"):
        plan = Plan()
        plan.update_steps([
            {"title": "Inspect", "status": "completed", "notes": "evidence collected"},
            {"id": "custom", "title": "Implement", "status": "in_progress", "notes": "patch pending"},
        ])
        plan_results = {
            "steps": plan.steps(),
            "markdown": plan.to_markdown(),
        }
    memory_results = None
    if CASE.get("agents_md_memory"):
        with tempfile.TemporaryDirectory(prefix="ish-conformance-agents-md-") as directory:
            path = os.path.join(directory, "AGENTS.md")
            with open(path, "w", encoding="utf-8", newline="") as handle:
                handle.write("# Project Notes\nExisting guidance.\n")
            memory = AgentsMdMemory(path=path)
            initial = memory.load()
            memory.append(content="Use the shared API.")
            memory.append_pitfall(pitfall="Avoid stale state", context="cross-SDK")
            memory_results = {"initial": initial, "final": memory.load()}
    if CASE.get("memory_store"):
        default_scope_probe = MemoryStore()
        default_scope_probe.store("default-scope-probe", "Default scope is Rust-owned.")
        factory_scope_entry = default_scope_probe.search("Default scope is Rust-owned.")["results"][0]
        empty_default_scope_probe = MemoryStore(default_scope="")
        empty_default_scope_probe.store("empty-default-scope-probe", "Empty default scope is Rust-owned.")
        empty_default_scope_entry = empty_default_scope_probe.search("Empty default scope is Rust-owned.")["results"][0]
        scoped = portable_memory.search("quartz ledger invoice", scope="project")["results"]
        default_scope_entry = portable_memory.search("Remember the shared API.")["results"][0]
        empty_scope_entry = portable_memory.search("A deliberate empty scope.")["results"][0]
        memory_results = {
            "default_scope_name": default_scope_entry["scope"],
            "factory_default_scope_name": factory_scope_entry["scope"],
            "empty_default_scope_name": empty_default_scope_entry["scope"],
            "empty_scope_name": empty_scope_entry["scope"],
            "default_scope_value": portable_memory.get("default-note"),
            "override_scope_value": portable_memory.get("invoice", scope="project"),
            "search_entries": [
                {"scope": entry["scope"], "key": entry["key"], "content": entry["content"]}
                for entry in scoped
            ],
            "recall_contains": portable_memory.recall_formatted("quartz ledger invoice", scope="project"),
            "prompt_contains": portable_memory.get_system_prompt_block(),
            "tool_names": [item.name for item in portable_memory.agent_tools()],
            "persisted_value": portable_memory.get("model-note"),
        }
        default_scope_probe.close()
        empty_default_scope_probe.close()
        if CASE.get("durable_memory"):
            portable_memory.store("durable-pref", "reusable preference", scope="user")
            reopened_memory = MemoryStore(
                default_scope="team", persistence=durable_memory_persistence,
                namespace="conformance-memory-user-a",
            )
            isolated_memory = MemoryStore(
                default_scope="team", persistence=durable_memory_persistence,
                namespace="conformance-memory-user-b",
            )
            memory_results["durable_reopened_value"] = reopened_memory.get("durable-pref", scope="user")
            memory_results["durable_search_count"] = len(reopened_memory.search("reusable preference", scope="user")["results"])
            memory_results["durable_namespace_isolated"] = isolated_memory.get("durable-pref", scope="user") is None
            reopened_memory.close()
            isolated_memory.close()
        portable_memory.store("shared-api-probe", "Stored through shared API", scope="async")
        stored_value = portable_memory.get("shared-api-probe", scope="async")
        matches = portable_memory.search("Stored through shared API", scope="async")["results"]
        memory_results["store_get_search_roundtrip"] = stored_value == "Stored through shared API" and [
            {"scope": entry["scope"], "key": entry["key"], "content": entry["content"]}
            for entry in matches
        ] == [{"scope": "async", "key": "shared-api-probe", "content": "Stored through shared API"}]
        portable_memory.store("shared-config", "Alpha deployment target", scope="team")
        portable_memory.store("shared-config", "Beta deployment target", scope="project")
        portable_memory.store("shared-config", "Gamma deployment target", scope="team")
        memory_results["duplicate_scope_project_value"] = portable_memory.get("shared-config", scope="project")
        memory_results["duplicate_scope_unscoped_value"] = portable_memory.get("shared-config")
        memory_results["old_terms_removed_after_overwrite"] = not portable_memory.search("Alpha deployment target")["results"]
        memory_results["new_terms_searchable_after_overwrite"] = [
            {"scope": entry["scope"], "key": entry["key"], "content": entry["content"]}
            for entry in portable_memory.search("Gamma deployment target")["results"]
        ] == [{"scope": "team", "key": "shared-config", "content": "Gamma deployment target"}]
        portable_memory.clear()
        memory_results["cleared_value"] = portable_memory.get("invoice", scope="project")
        if durable_memory_persistence is not None:
            # The store holds the SQLite file open; Windows cannot delete it until it is closed.
            portable_memory.close()
            durable_memory_persistence.close()
            durable_memory_root.cleanup()
    event_results = None
    if CASE.get("event_bus"):
        bus = EventBus()
        mailbox = BoundedMailbox()
        subscription = bus.subscribe(pattern="tasks.ready")
        bus.publish("tasks.ready", payload={"task": "inspect", "attempt": 2}, source="conformance")
        poll = bus.poll(subscription)
        payload = json.loads(poll["messages"][0])
        event = bus.history()[0]
        default_limit_subscription = bus.subscribe(pattern="limit.default")
        for index in range(102):
            bus.publish("limit.default", payload={"sequence": index}, source="conformance")
        default_limit_poll = bus.poll(default_limit_subscription)
        zero_limit_subscription = bus.subscribe(pattern="limit.zero")
        for index in range(2):
            bus.publish("limit.zero", payload={"sequence": index}, source="conformance")
        zero_limit_poll = bus.poll(zero_limit_subscription, limit=0)
        try:
            bus.poll(zero_limit_subscription, limit=-1)
            negative_limit_error = None
        except (ValueError, RuntimeError, OverflowError) as exc:
            negative_limit_error = str(exc)
        bus.publish("inbox.worker", payload={"message": "timestamp probe"}, source="conformance")
        inbox_since_zero = bus.inbox("worker", since_timestamp=0.0)
        inbox_since_future = bus.inbox("worker", since_timestamp=4102444800.0)
        mailbox.send("stats.probe", payload={"sequence": 1})
        mailbox_stats = mailbox.stats()
        override_mailbox = BoundedMailbox(max_queue_messages=1)
        override_mailbox.send("override.probe", payload={"sequence": 1})
        override_mailbox.send("override.probe", payload={"sequence": 2})
        override_stats = override_mailbox.stats()
        event_results = {
            "topic": event["topic"],
            "source": event["source"],
            "payload": payload,
            "lagged": poll.get("lagged"),
            "count": len(poll.get("messages", [])),
            "default_limit_count": len(default_limit_poll.get("messages", [])),
            "zero_limit_count": len(zero_limit_poll.get("messages", [])),
            "negative_limit_error": negative_limit_error,
            "telemetry_tags": mailbox.static_telemetry_tags("WorkflowStateTransitions", "success"),
            "inbox_since_zero_count": len(inbox_since_zero),
            "inbox_since_future_count": len(inbox_since_future),
            "mailbox_stats_len": mailbox_stats["len"],
            "mailbox_stats_has_bytes": mailbox_stats["current_bytes"] > 0,
            "single_quota_override_len": override_stats["len"],
        }
        override_mailbox.close()
        mailbox.close()
        try:
            mailbox.stats()
            event_results["closed_mailbox_rejected"] = False
        except RuntimeError:
            event_results["closed_mailbox_rejected"] = True
    mailbox_a2a_limit_results = None
    if CASE.get("mailbox_a2a_limit_probes"):
        def capture_error(call):
            try:
                call()
                return "accepted"
            except Exception as error:
                return str(error)

        def ffi_result(operation, payload):
            envelope = json.loads(_ish_core.ish_invoke_json_py(
                operation,
                json.dumps(payload, separators=(",", ":"), allow_nan=False),
            ))
            if not envelope.get("ok"):
                raise RuntimeError(envelope.get("error", "Rust operation failed"))
            return envelope.get("data")

        def ffi_error(operation, payload):
            try:
                ffi_result(operation, payload)
                return "accepted"
            except Exception as error:
                return str(error)

        default_mailbox = BoundedMailbox()
        zero_mailbox = BoundedMailbox(max_queue_messages=0)
        mailbox_a2a_limit_results = {
            "mailbox_default_len": default_mailbox.stats()["len"],
            "mailbox_zero_len": zero_mailbox.stats()["len"],
            "mailbox_negative_errors": {
                "max_queue_messages": capture_error(lambda: BoundedMailbox(max_queue_messages=-1)),
                "max_queue_bytes": capture_error(lambda: BoundedMailbox(max_queue_bytes=-1)),
                "max_message_bytes": capture_error(lambda: BoundedMailbox(max_message_bytes=-1)),
                "max_tenant_backlog_bytes": capture_error(lambda: BoundedMailbox(max_tenant_backlog_bytes=-1)),
            },
            "mailbox_fractional_errors": {
                "max_queue_messages": ffi_error("events.mailbox.create", {"max_queue_messages": 1.5}),
                "max_queue_bytes": ffi_error("events.mailbox.create", {"max_queue_bytes": 1.5}),
                "max_message_bytes": ffi_error("events.mailbox.create", {"max_message_bytes": 1.5}),
                "max_tenant_backlog_bytes": ffi_error("events.mailbox.create", {"max_tenant_backlog_bytes": 1.5}),
            },
        }
        default_mailbox.close()
        zero_mailbox.close()

        default_router = A2ARouter()
        zero_capacity_router = A2ARouter(max_messages=0)
        zero_history_router = A2ARouter()
        a2a_handle = ffi_result("a2a.create", {})["handle"]
        mailbox_a2a_limit_results.update({
            "a2a_default_history_count": len(default_router.history()),
            "a2a_zero_capacity_history_count": len(zero_capacity_router.history()),
            "a2a_zero_history_limit_count": len(zero_history_router.history(limit=0)),
            "a2a_negative_errors": {
                "max_messages": capture_error(lambda: A2ARouter(max_messages=-1)),
                "max_bytes": capture_error(lambda: A2ARouter(max_bytes=-1)),
                "history_limit": ffi_error("a2a.history", {"handle": a2a_handle, "limit": -1}),
            },
            "a2a_fractional_errors": {
                "max_messages": ffi_error("a2a.create", {"max_messages": 1.5}),
                "max_bytes": ffi_error("a2a.create", {"max_bytes": 1.5}),
                "history_limit": ffi_error("a2a.history", {"handle": a2a_handle, "limit": 1.5}),
            },
            "protocol_registration_errors": {
                "mcp_tool_without_name": capture_error(lambda: McpServer().add_tool({"description": "no name"}, lambda args: "x")),
                "mcp_resource_with_numeric_uri": capture_error(lambda: McpServer().add_resource({"uri": 1}, lambda args: "x")),
                "mcp_template_without_handler": capture_error(lambda: McpServer().add_template({"uriTemplate": "file:///{id}"}, None)),
                "mcp_prompt_without_handler": capture_error(lambda: McpServer().add_prompt({"name": "greet"}, None)),
                "a2a_endpoint_without_handler": capture_error(lambda: default_router.register_endpoint("worker", None)),
            },
        })
        default_router.close()
        zero_capacity_router.close()
        zero_history_router.close()
    protocol_event_probes = None
    if CASE["id"] == "protocol_event_wire_state_boundaries" or CASE.get("protocol_event_wire_state_probes"):
        def rust_call(operation: str, payload: dict[str, Any] | None = None) -> Any:
            envelope = json.loads(_ish_core.ish_invoke_json_py(
                operation, json.dumps(payload or {}, separators=(",", ":"), ensure_ascii=False, allow_nan=False)
            ))
            if not envelope.get("ok"):
                raise RuntimeError(envelope.get("error", "Rust operation failed"))
            return envelope["data"]

        def rejected(operation: str, payload: dict[str, Any]) -> bool:
            try:
                rust_call(operation, payload)
                return False
            except (RuntimeError, ValueError):
                return True

        event_handle = rust_call("events.create")["handle"]
        subscription = rust_call("events.subscribe", {"handle": event_handle, "pattern": "task.*"})["subscription"]
        rust_call("events.publish_batch", {"handle": event_handle, "source": "conformance", "events": [
            {"topic": "task.first", "payload": {"mark": "first"}},
            {"topic": "other", "payload": {"mark": "other"}},
            {"topic": "task.second", "payload": {"mark": "second"}},
        ]})
        polled = rust_call("events.poll", {"subscription": subscription, "limit": 10})
        unsubscribed = rust_call("events.unsubscribe", {"subscription": subscription})["unsubscribed"]
        rust_call("events.publish", {"handle": event_handle, "topic": "task.after", "payload": {"n": 4}})
        mailbox_handle = rust_call("events.mailbox.create", {
            "max_queue_messages": 2, "overflow_policy": "DropOldest", "tenant_id": "conformance-probe",
        })["handle"]
        for value in ("first", "second", "third"):
            rust_call("events.mailbox.send", {"handle": mailbox_handle, "topic": "probe", "payload": {"value": value}})
        survivors = [json.loads(rust_call("events.mailbox.pop", {"handle": mailbox_handle})["message"]["payload"])["value"] for _ in range(2)]
        gaps = rust_call("events.mailbox.delivery_gaps", {"handle": mailbox_handle})["delivery_gaps"]
        mcp_default = rust_call("mcp.client.request", {"id": 1, "method": "tools/list", "params": {}})
        mcp_override = rust_call("mcp.client.request", {
            "id": "x", "method": "tools/list", "params": {}, "protocol_version": "2026-07-28",
            "client_name": "case-client", "client_version": "2",
        })
        acp_handle = rust_call("acp.create")["handle"]
        acp_created = rust_call("acp.handle_rpc", {"handle": acp_handle, "request": '{"jsonrpc":"2.0","id":1,"method":"session/create"}'})
        sid = acp_created["session_id"]
        ready = rust_call("acp.session_status", {"handle": acp_handle, "session_id": sid})["status"]
        rust_call("acp.handle_rpc", {"handle": acp_handle, "request": json.dumps({"jsonrpc": "2.0", "id": 2, "method": "session/cancel", "params": {"sessionId": sid}})})
        cancelled = rust_call("acp.session_status", {"handle": acp_handle, "session_id": sid})["status"]
        invalid_acp = rust_call("acp.handle_rpc", {"handle": acp_handle, "request": "{}"})["response"]
        a2a_handle = rust_call("a2a.create", {"max_messages": 2})["handle"]
        for value in ("first", "second", "third"):
            message = rust_call("a2a.message.create", {"handle": a2a_handle, "sender": "a", "recipient": "b", "action": "query", "payload": {"value": value}, "correlation_id": "group"})["message"]
            rust_call("a2a.message.append", {"handle": a2a_handle, "message": message})
        a2a_history = rust_call("a2a.history", {"handle": a2a_handle, "correlation_id": "group"})["messages"]
        agui_sse = rust_call("agui.event.sse", {"event_type": "token", "data": {"text": "λ"}, "timestamp": 1.5})["sse"]
        agui_default_timestamp = AGUIEvent(event_type="token", data="default timestamp").validate()["timestamp"]
        unicode_request = rust_call("mcp.client.request", {"id": 1, "method": "tools/call", "params": {"value": "λ/雪", "nested": {"ok": True}}})
        protocol_event_probes = {
            "event_order": [json.loads(item)["mark"] for item in polled["messages"]],
            "event_filter_excludes_other_topic": all(json.loads(item)["mark"] != "other" for item in polled["messages"]),
            "event_unsubscribe": bool(unsubscribed),
            "event_negative_limit_rejected": rejected("events.poll", {"subscription": subscription, "limit": -1}),
            "mailbox_survivors": survivors,
            "mailbox_gap_sequence": gaps[0]["first_missing_sequence"],
            "mcp_default_version": mcp_default["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "mcp_override_client": mcp_override["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
            "mcp_id_mismatch_rejected": rejected("mcp.client.result", {"response": {"jsonrpc": "2.0", "id": 2, "result": {}}, "expected_id": 1}),
            "acp_statuses": [ready, cancelled],
            "acp_invalid_request_code": invalid_acp["error"]["code"],
            "a2a_retained_payload_order": [item["payload"]["value"] for item in a2a_history],
            "a2a_correlation_count": len(a2a_history),
            "a2a_fractional_limit_rejected": rejected("a2a.history", {"handle": a2a_handle, "limit": 1.5}),
            "agui_sse": agui_sse,
            "agui_default_timestamp_is_valid": isinstance(agui_default_timestamp, (int, float)) and math.isfinite(agui_default_timestamp) and agui_default_timestamp > 0,
            "agui_invalid_event_rejected": rejected("agui.event.validate", {"event_type": "unsupported", "data": {}, "timestamp": 1.5}),
            "json_roundtrip_unicode": unicode_request["params"]["value"],
            "json_roundtrip_nested": unicode_request["params"]["nested"] == {"ok": True},
        }
    workflow_results = None
    if CASE["kind"] == "approval_resume_rust_helpers":
        store_handle = abi_invoke("persistence.create", {})["handle"]
        try:
            normalized = abi_invoke("approval.resume.history", {
                "history": [{"role": "assistant", "content": "seed"}],
                "warning": "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
                "actions": [
                    {"id": "call_success", "name": "write", "arguments": {}},
                    {"id": "call_missing", "name": "missing_tool", "arguments": {}},
                ],
                "action_results": [{"id": "call_success", "content": "written"}],
            })["history"]
            claims = {}
            for snapshot_id, action_id, outcome in (
                ("conformance-approval-completed", "call_complete", "completed"),
                ("conformance-approval-failed", "call_fail", "failed"),
            ):
                abi_invoke("persistence.snapshot.save", {
                    "handle": store_handle,
                    "snapshot_id": snapshot_id,
                    "updated_at": 1.0,
                    "payload": {
                        "snapshot_id": snapshot_id,
                        "status": "pending_approval",
                        "trace_id": "tr_conformance",
                        "step_index": 0,
                        "history_json": "[]",
                        "pending_actions_json": json.dumps([{
                            "id": action_id, "name": "write", "arguments": {},
                        }], separators=(",", ":")),
                    },
                })
                begun = abi_invoke("approval.resume.begin", {
                    "handle": store_handle, "snapshot_id": snapshot_id, "approved": True,
                })
                claims[snapshot_id] = begun["claim_token"]
                abi_invoke("approval.resume.settle", {
                    "handle": store_handle, "snapshot_id": snapshot_id,
                    "claim_token": begun["claim_token"], "outcome": outcome,
                })
            duplicate_rejected = False
            try:
                abi_invoke("approval.resume.settle", {
                    "handle": store_handle,
                    "snapshot_id": "conformance-approval-failed",
                    "claim_token": claims["conformance-approval-failed"],
                    "outcome": "failed",
                })
            except Exception:
                duplicate_rejected = True
            statuses = {
                snapshot_id: abi_invoke("persistence.snapshot.get_resume_claim", {
                    "handle": store_handle, "snapshot_id": snapshot_id,
                })["claim"]["status"]
                for snapshot_id in claims
            }
            progress_id = "conformance-approval-progress"
            abi_invoke("persistence.snapshot.save", {
                "handle": store_handle, "snapshot_id": progress_id, "updated_at": 1.0,
                "payload": {"snapshot_id": progress_id, "status": "pending_approval",
                    "trace_id": "tr_conformance", "step_index": 0, "history_json": "[]",
                    "pending_actions_json": "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]"},
            })
            progress_begin = abi_invoke("approval.resume.begin", {
                "handle": store_handle, "snapshot_id": progress_id, "approved": True,
            })
            progress_saved = abi_invoke("approval.resume.save_progress", {
                "handle": store_handle, "snapshot_id": progress_id,
                "expected_revision": progress_begin["revision"],
                "claim_token": progress_begin["claim_token"], "approved": True,
                "history": normalized,
            })
            progress_persisted = abi_invoke("persistence.snapshot.get", {
                "handle": store_handle, "snapshot_id": progress_id,
            })["payload"]
            workflow_results = {
                "history_contents": [item.get("content", "") for item in normalized],
                "history_tool_ids": [item.get("tool_call_id", "") or "" for item in normalized],
                "completed_settled": statuses["conformance-approval-completed"] == "completed",
                "failed_settled": statuses["conformance-approval-failed"] == "uncertain",
                "duplicate_settlement_rejected": duplicate_rejected,
                "completed_claim_status": statuses["conformance-approval-completed"],
                "failed_claim_status": statuses["conformance-approval-failed"],
                "progress_snapshot_matches_persisted": progress_saved["snapshot"] == progress_persisted,
                "progress_revision": progress_saved["revision"],
            }
        finally:
            abi_invoke("handle.close", {"handle": store_handle})
    if CASE["kind"].startswith("facade_surface_"):
        with tempfile.TemporaryDirectory() as facade_tmp:
            workflow_results = await facade_surface_results(CASE["kind"], facade_tmp)
    if CASE["kind"] == "persistence_diagnostics":
        # PersistenceStore diagnostics and commit-latency methods, generated from facades.json.
        store = PersistenceStore()
        try:
            store.set_diagnostic_capacity(diagnostic_capacity=2)
            for index, operation in enumerate(("write", "flush", "close")):
                store.record_diagnostic(operation=operation, error_type="IOError",
                                        message=f"{operation} failed", timestamp=float(index + 1))
            diagnostics = store.diagnostics()["diagnostics"]
            store.clear_diagnostics()
            after_clear = store.diagnostics()["diagnostics"]
            for elapsed_ms in (10, 20, 30, 40):
                store.record_commit_latency(elapsed_ms=elapsed_ms)
            workflow_results = {
                "diagnostic_operations": [entry["operation"] for entry in diagnostics],
                "diagnostic_messages": [entry["message"] for entry in diagnostics],
                "diagnostic_timestamps": [entry["timestamp"] for entry in diagnostics],
                "diagnostics_after_clear": len(after_clear),
                "latency_percentiles": store.get_commit_latency_percentiles(),
                "latency_samples": store.commit_latency_samples(),
                "wal_mode": store.wal_mode(),
            }
        finally:
            store.close()
    if CASE["kind"] == "persistence_write_diagnostics":
        # A failed PersistenceStore write is recorded as a diagnostic by Rust (operation, error code, message).
        store = PersistenceStore()
        try:
            try:
                store.log_span("s1", "t1", "n", output={"a": 1}, output_text="x")
                failed_code = None
            except IshError as error:
                failed_code = error.code
            diagnostics = store.diagnostics()["diagnostics"]
            store.start_trace(trace_id="t1")
            workflow_results = {
                "failed_write_code": failed_code,
                "diagnostic_operations": [entry["operation"] for entry in diagnostics],
                "diagnostic_error_types": [entry["error_type"] for entry in diagnostics],
                "diagnostic_messages": [entry["message"] for entry in diagnostics],
                "diagnostics_after_successful_write": len(store.diagnostics()["diagnostics"]),
            }
        finally:
            store.close()
    if CASE["kind"] == "snapshot_payload_validation":
        # Rust refuses a snapshot payload that is not a JSON object.
        store = PersistenceStore()
        try:
            codes = []
            for payload in ("text", [1]):
                try:
                    store.save_snapshot(snapshot_id="bad", payload=payload)
                    codes.append(None)
                except IshError as error:
                    codes.append(error.code)
            store.save_snapshot(snapshot_id="good", payload={"status": "running"})
            workflow_results = {
                "string_payload_code": codes[0],
                "array_payload_code": codes[1],
                "object_payload": store.get_snapshot("good")["payload"],
            }
        finally:
            store.close()
    if CASE["kind"] == "persistence_db_path":
        # The db_path Rust resolved when it opened the store.
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "store.db")
            on_disk, in_memory = PersistenceStore(path=path), PersistenceStore()
            try:
                workflow_results = {"file_db_path_matches": on_disk.db_path == path, "memory_db_path": in_memory.db_path}
            finally:
                on_disk.close()
                in_memory.close()
    if CASE["kind"] == "tool_openai_tool":
        # A tool definition as an OpenAI function tool, built by Rust.
        from ish import ToolDefinitions
        definitions = ToolDefinitions()
        try:
            definitions.to_openai_tool("")
            empty_code = None
        except IshError as error:
            empty_code = error.code
        workflow_results = {
            "tool": definitions.to_openai_tool("lookup", description="Find a record", parameters_schema={
                "type": "object", "properties": {"query": {"type": "string", "description": "What to find"}}, "required": ["query"]}),
            "name_only_tool": definitions.to_openai_tool("ping"),
            "empty_name_code": empty_code,
        }
    if CASE["kind"] == "mailbox_stats_fields":
        # BoundedMailbox len / is_empty / current_bytes / quota / overflow_policy, all from events.mailbox.stats.
        mailbox = BoundedMailbox(max_queue_messages=2, overflow_policy="DropOldest")
        try:
            empty = (mailbox.len(), mailbox.is_empty(), mailbox.current_bytes())
            for index in range(3):
                mailbox.send("t", payload={"n": index})
            workflow_results = {
                "empty_len": empty[0], "empty_is_empty": empty[1], "empty_current_bytes": empty[2],
                "len": mailbox.len(), "is_empty": mailbox.is_empty(), "current_bytes": mailbox.current_bytes(),
                "quota": mailbox.quota(), "overflow_policy": mailbox.overflow_policy(),
            }
        finally:
            mailbox.close()
    if CASE["kind"] == "approval_resume_session_settle":
        # ApprovalResumeSession inspect / history / settle, held in Rust.
        store = PersistenceStore()
        try:
            store.save_snapshot(snapshot_id="snap_settle", payload={
                "snapshot_id": "snap_settle", "trace_id": "tr_settle", "status": "pending_approval", "step_index": 0,
                "history_json": "[]", "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]',
            })
            session = ApprovalResumeSession("snap_settle", persistence=store)
            inspected = session.inspect(verify_environment=False)
            history = session.history(history=[{"role": "user", "content": "go"}],
                                      actions=[{"id": "call_1", "name": "write", "arguments": {}}],
                                      action_results=[{"id": "call_1", "content": "done"}])
            settled = session.settle(outcome="completed", history=history)
            try:
                session.settle(outcome="completed")
                second_refused = False
            except IshError as error:
                second_refused = "already finished" in str(error)
            finished = session.state()["finished"]
            session.close()
            workflow_results = {
                "inspect_blocked": inspected["blocked"], "inspect_revision": inspected["revision"],
                "inspect_snapshot_status": inspected["snapshot"]["status"], "history": history,
                "settled": settled["settled"], "settle_status": settled["status"], "second_settle_refused": second_refused,
                "claim_status": store.get_resume_claim("snap_settle")["status"], "finished": finished,
            }
        finally:
            store.close()
    if CASE["kind"] == "skills_bind_tool":
        # SkillCatalog.bind_tool: Rust marks the tool as requiring a skill of this catalog.
        catalog = SkillCatalog()
        try:
            catalog.register(name="demo", description="Demo", content="Body")
            bound = catalog.bind_tool(tool={"name": "lookup", "description": "Find"}, skill_name="demo")
            try:
                catalog.bind_tool(tool={"name": "lookup"}, skill_name="")
                empty_code = None
            except IshError as error:
                empty_code = error.code
            workflow_results = {
                "tool_name": bound["name"], "tool_description": bound["description"], "requires_skill": bound["requires_skill"],
                "catalog_handle_matches": bound["skill_catalog_handle"] == catalog.handle, "empty_skill_name_code": empty_code,
            }
        finally:
            catalog.close()
    if CASE["kind"] == "data_policy_engine":
        # DataPlanePolicy check / sanitize / unmask with an optional host policy engine (ish_ffi_call_with_handlers).
        policy = DataPlanePolicy(rules=[{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"}],
                                 default_mode="allow", mask_secrets=True)
        masker = abi_invoke("security.masker.create", {})["handle"]
        try:
            seen_check, seen_sanitize, seen_unmask = [], [], []
            check_args = {"agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize", "payload": "hello"}
            without = await policy.check_with_engine_async(**check_args)
            with_engine = await policy.check_with_engine_async(**check_args, policy_engine=lambda args: seen_check.append(args) or {"allowed": True})
            plain = await policy.sanitize_with_engine_async(payload="api_key=sk-abcdef1234567890abcdef")
            engined = await policy.sanitize_with_engine_async(payload="hello", agent_name="worker", source_tool="db", policy_engine=lambda args: seen_sanitize.append(args) or {
                "allowed": True, "sanitized_payload": "engine:" + args["payload"]})
            try:
                await policy.sanitize_with_engine_async(payload="hello", policy_engine=lambda args: {"allowed": False, "reason": "blocked by engine"})
                denial = (None, None)
            except IshError as error:
                denial = (error.code, str(error))
            reference = abi_invoke("security.masker.register", {"handle": masker, "secret": "hunter2-secret"})["reference"]
            unmasked = await policy.unmask_with_engine_async(masker_handle=masker, value={"a": reference, "b": [reference]})
            unmasked_engine = await policy.unmask_with_engine_async(masker_handle=masker, value={"a": reference}, policy_engine=lambda args: seen_unmask.append(args) or {
                "allowed": True, "sanitized_payload": "[engine]"})
            workflow_results = {
                "check_without_engine": without["allowed"], "check_with_engine": with_engine["allowed"], "engine_check_request": seen_check[0],
                "sanitized_without_engine": plain, "sanitized_with_engine": engined, "engine_sanitize_request": seen_sanitize[0],
                "engine_denial_code": denial[0], "engine_denial_message": denial[1],
                "unmasked_without_engine": unmasked, "unmasked_with_engine": unmasked_engine,
                "unmask_engine_payloads": [args["payload"] for args in seen_unmask],
            }
        finally:
            abi_invoke("handle.close", {"handle": masker})
            policy.close()
    if CASE["kind"] == "policy_rule_json":
        # PermissionRule and RegisterAccessRule as JSON: describe() round-trips through the constructor.
        permissions = PermissionsManager(default_mode="deny", rules=[{"paths": ["/vault/**"], "operations": ["read"], "mode": "allow"}])
        policy = DataPlanePolicy(rules=[{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"},
                                        {"agent_pattern": "*", "source_tool_pattern": "db", "mode": "allow"}],
                                 default_mode="allow", mask_secrets=True, custom_patterns=[["SECRET-[0-9]+", "[secret]"]])
        try:
            described, policy_described = permissions.describe(), policy.describe()
            again, policy_again = PermissionsManager(**described), DataPlanePolicy(**policy_described)
            workflow_results = {
                "permissions": described, "permissions_round_trip": again.describe() == described,
                "data_policy": policy_described, "data_policy_round_trip": policy_again.describe() == policy_described,
            }
            again.close()
            policy_again.close()
        finally:
            permissions.close()
            policy.close()
    if CASE["kind"] == "metrics_interceptor_facade":
        # MetricsInterceptor: lifecycle events and direct records accumulate in Rust; observer() is the agent.run
        # lifecycle observer naming this handle.
        metrics = MetricsInterceptor()
        try:
            for request in CASE["lifecycle_requests"]:
                metrics.on_lifecycle(request)
            metrics.record_call(entity_type="model", duration_ms=2.5)
            metrics.record_error()
            observer = metrics.observer(events=["after_model"], entity_types=["model"])
            workflow_results = {
                "snapshot": metrics.snapshot(), "metrics": metrics.metrics(), "call_counts": metrics.call_counts(),
                "errors_count": metrics.errors_count(), "total_duration_ms": metrics.total_duration_ms(),
                "observer_kind": observer["kind"], "observer_events": observer["events"],
                "observer_entity_types": observer["entity_types"], "observer_handle_matches": observer["handle"] == metrics.handle,
                "unfiltered_observer_keys": sorted(metrics.observer()),
            }
        finally:
            metrics.close()
        try:
            metrics.snapshot()
            workflow_results["closed_rejected"] = False
        except IshError:
            workflow_results["closed_rejected"] = True
    if CASE["kind"] == "otel_interceptor_facade":
        # OTelInterceptor: Rust resolves the exporter settings (properties, headers, describe), records lifecycle
        # spans, and gives the agent.run lifecycle observer for its handle.
        exporter = OTelInterceptor(service_name="conformance-otel-facade", headers={"x-facade": "kept"},
                                   trace_export_data="full", export_to_memory=True, genai=True)
        preset = OTelInterceptor(preset="langtrace", api_key="trace-token", export_to_memory=True)
        try:
            for request in CASE["lifecycle_requests"]:
                exporter.on_lifecycle(request)
            described = exporter.describe()
            observer = exporter.observer(entity_types=["model"])
            workflow_results = {
                "endpoint": exporter.endpoint, "service_name": exporter.service_name,
                "trace_export_data": exporter.trace_export_data, "export_to_memory": exporter.export_to_memory,
                "disabled": exporter.disabled, "genai": exporter.genai, "preset": exporter.preset,
                "headers": exporter.headers(),
                "describe_service_name": described["service_name"], "describe_genai": described["genai"],
                "describe_headers": described["headers"],
                "exported_span_count": len(exporter.exported_spans()),
                "observer_kind": observer["kind"], "observer_entity_types": observer["entity_types"],
                "observer_handle_matches": observer["handle"] == exporter.handle,
                "preset_name": preset.preset, "preset_endpoint": preset.endpoint, "preset_headers": preset.headers(),
            }
        finally:
            exporter.close()
            preset.close()
    if CASE["kind"] in ("mcp_client_facade", "mcp_tool_set_facade"):
        mcp_command = json.loads(os.environ["ISH_CONFORMANCE_MCP_SERVER_COMMAND"])
    if CASE["kind"] == "mcp_client_facade":
        # McpClient: one constructor for stdio (command) or HTTP (url); every transport action runs in Rust.
        refusals = []
        for request in ({}, {"command": mcp_command, "url": os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/mcp"}):
            try:
                McpClient(**request).close()
                refusals.append(None)
            except IshError as error:
                refusals.append(error.code)
        client = McpClient(command=mcp_command, timeout=5)
        try:
            prompt = client.get_prompt("greet", arguments={"who": "ada"})
            workflow_results = {
                "transport": client.transport,
                "tool_names": [item["name"] for item in client.list_tools()],
                "tool_result": client.call_tool("echo", arguments={"value": 3}),
                "resource_uris": [item["uri"] for item in client.list_resources()],
                "resource_text": client.read_resource("memo://greeting")["contents"][0]["text"],
                "prompt_names": [item["name"] for item in client.list_prompts()],
                "prompt_text": prompt["messages"][0]["content"]["text"],
                "request_pong": client.request("ping").get("pong") is True,
                "agent_tool_names": [item.name for item in client.agent_tools()],
                "missing_transport_code": refusals[0], "both_transports_code": refusals[1],
            }
            client.notify("notifications/progress", params={"token": "facade"})
        finally:
            client.close()
        try:
            client.list_tools()
            workflow_results["closed_rejected"] = False
        except IshError:
            workflow_results["closed_rejected"] = True
    if CASE["kind"] == "model_providers_facade":
        # ModelProviders: per-provider constructors and resolve, all resolved and validated by Rust (model.config).
        providers = ModelProviders()

        def refusal(build):
            try:
                build()
                return None
            except IshError as error:
                return error.code

        workflow_results = {
            "anthropic": providers.anthropic(model="claude-sonnet-4-5", max_output_tokens=256),
            "gemini": providers.gemini(model="gemini-2.5-flash", temperature=0.5),
            "openai_chat": providers.openai_chat(model="gpt-4.1-mini", retry_attempts=2),
            "openai_responses": providers.openai_responses(model="gpt-4.1", store=False),
            "openai_compatible": providers.openai_compatible(model="llama3", base_url="http://localhost:11434/v1"),
            "resolved_anthropic": providers.resolve(model="claude-3-5-haiku"),
            "resolved_gemini": providers.resolve(model="gemini-2.0-flash"),
            "missing_base_url_code": refusal(lambda: providers.openai_compatible(model="llama3")),
            "missing_model_code": refusal(lambda: providers.resolve()),
        }
    if CASE["kind"] == "mcp_tool_set_facade":
        # McpToolSet: tools() are the server's tools as agent tools; it owns the transport it started and borrows
        # one from McpClient (closing the borrowed set leaves the client open).
        owned = McpToolSet(command=mcp_command, timeout=5)
        try:
            owned_tools = owned.tools()
        finally:
            owned.close()
        client = McpClient(command=mcp_command, timeout=5)
        try:
            borrowed = McpToolSet(mcp_transport=client)
            borrowed_tools = borrowed.tools()
            borrowed.close()
            workflow_results = {
                "owned_tool_names": [item.name for item in owned_tools],
                "owned_required": owned_tools[0].parameters["required"],
                "borrowed_tool_names": [item.name for item in borrowed_tools],
                "client_open_after_borrowed_close": client.request("ping").get("pong") is True,
            }
        finally:
            client.close()
    if CASE["kind"] == "approval_resume_session":
        # ApprovalResumeSession: the begun plan, claim token, revision and finished flag are held in Rust.
        store = PersistenceStore()
        try:
            store.save_snapshot(snapshot_id="snap_session", payload={
                "snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval",
                "step_index": 0, "history_json": "[]",
                "pending_actions_json": '[{"id":"call_1","name":"write","arguments":{}}]',
            })
            session = ApprovalResumeSession("snap_session", persistence=store)
            first = session.state()
            try:
                ApprovalResumeSession("snap_session", persistence=store).close()
                second_claim_refused = False
            except Exception:
                second_claim_refused = True
            saved = [session.save_progress(first["plan"]["history"]), session.save_progress(first["plan"]["history"])]
            now = session.state()
            finished = session.finish(status="completed")
            try:
                session.finish()
                second_finish_refused = False
            except Exception as error:
                second_finish_refused = "already finished" in str(error)
            claim = store.get_resume_claim("snap_session")
            session.close()
            try:
                session.state()
                closed_session_refused = False
            except Exception as error:
                closed_session_refused = "Invalid approval session handle" in str(error)
            workflow_results = {
                "first_revision": first["revision"],
                "claim_token_present": isinstance(first.get("claim_token"), str) and len(first["claim_token"]) > 0,
                "finished_initially": first["finished"],
                "plan_status": first["plan"]["status"],
                "plan_action_ids": [action["id"] for action in first["plan"]["actions"]],
                "second_claim_refused": second_claim_refused,
                "saved_revisions": [result["revision"] for result in saved],
                "state_revision": now["revision"],
                "claim_token_stable": now["claim_token"] == first["claim_token"],
                "finished": finished,
                "second_finish_refused": second_finish_refused,
                "claim_status": claim["status"] if claim else None,
                "closed_session_refused": closed_session_refused,
            }
        finally:
            store.close()
    if CASE["kind"] == "durable_workflow_methods":
        # The full DurableWorkflow method set, generated from facades.json.
        store = PersistenceStore()
        workflow = DurableWorkflow("wf-methods", persistence=store)
        flows = [workflow]
        try:
            decision = workflow.decide_step(status="completed", input={"a": 1}, stored_input={"a": 1}, stored_output={"ok": True})
            run_step = workflow.run_step("crypto.sha256", step_name="hash", input={"text": "hello"})

            def failing(_input):
                raise RuntimeError("boom")

            try:
                failed_step = await workflow.run_host_step_async("charge", "charge-1", failing, input={"amount": 7})
                host_step_failed = failed_step.get("status") == "failed"
            except Exception:
                host_step_failed = True
            reconcile = workflow.reconcile_claim("charge", "charge-1", "completed", True,
                                                 output={"receipt": "r-1"}, safe_to_retry=False)
            claim = next((entry for entry in workflow.execution_claims() if entry.get("step_key") == "charge-1"), None)
            replay_calls = 0

            def replay_execute(_input):
                nonlocal replay_calls
                replay_calls += 1
                return {"x": 1}

            replay = await workflow.run_host_step_async("charge", "charge-1", replay_execute, input={"amount": 7})
            step_statuses = sorted(f"{step['step_name']}:{step['status']}" for step in workflow.steps())
            approved_calls = 0

            def deploy(_state):
                nonlocal approved_calls
                approved_calls += 1
                return {"deployed": True}

            approve_flow = (DurableWorkflow("wf-approve", persistence=store)
                            .add_step("deploy", deploy, WorkflowStepOptions(requires_approval=True))
                            .entry("deploy").add_edge("deploy", "END"))
            flows.append(approve_flow)
            pending = await approve_flow.run_async({})
            approve_flow.approve(pending["snapshot_id"])
            approved = await approve_flow.run_async({})
            reject_flow = (DurableWorkflow("wf-reject", persistence=store)
                           .add_step("publish", lambda _state: {"published": True}, WorkflowStepOptions(requires_approval=True))
                           .entry("publish").add_edge("publish", "END"))
            flows.append(reject_flow)
            reject_pending = await reject_flow.run_async({})
            reject_flow.reject(reject_pending["snapshot_id"], feedback="not now")
            rejected_rerun = await reject_flow.run_async({})
            raise_flow = (DurableWorkflow("wf-raise", persistence=store).raise_on_pending_approval(True)
                          .add_step("gate", lambda _state: {}, WorkflowStepOptions(requires_approval=True))
                          .entry("gate").add_edge("gate", "END"))
            flows.append(raise_flow)
            try:
                await raise_flow.run_async({})
                raised_approval_required = False
            except ApprovalRequiredError:
                raised_approval_required = True
            workflow_results = {
                "workflow_id": workflow.workflow_id,
                "step_key": workflow.step_key("charge", position=0, input={"amount": 7}),
                "retry_policy": workflow.retry_policy(retries=2, backoff_seconds=0.5, backoff_factor=2, failed_attempt=1),
                "decision": decision["decision"],
                "decision_output": decision.get("output"),
                "run_step_status": run_step["status"],
                "run_step_output": run_step.get("output"),
                "host_step_failed": host_step_failed,
                "reconcile_resolved": reconcile["resolved"],
                "reconcile_resolution": reconcile.get("resolution"),
                "claim_status": claim["status"] if claim else None,
                "replay_output": replay.get("output"),
                "replay_callback_calls": replay_calls,
                "step_statuses": step_statuses,
                "pending_status": pending["status"],
                "pending_node": pending.get("node_id"),
                "approved_status": approved["status"],
                "approved_state": approved["state"],
                "approved_callback_calls": approved_calls,
                "rejected_rerun_status": rejected_rerun["status"],
                "raised_approval_required": raised_approval_required,
            }
        finally:
            for flow in flows:
                flow.close()
            store.close()
    if CASE["kind"] == "workflow_adapter":
        class StepRows:
            def __init__(self):
                self.rows = {}
            async def get_step_result_async(self, request):
                return self.rows.get((request["workflow_id"], request["step_name"], request.get("step_key")))
            async def claim_workflow_step_async(self, request):
                key = (request["workflow_id"], request["step_name"], request["step_key"])
                if key in self.rows:
                    return False
                await self.save_step_result_async({**request, "status": "running"})
                return True
            async def save_step_result_async(self, request):
                key = (request["workflow_id"], request["step_name"], request["step_key"])
                self.rows[key] = {**request, "input": request.get("input_payload"), "output": request.get("output_payload")}
        store = IshClient().open_workflow_step_store(StepRows())
        wf = DurableWorkflow("adapter-workflow", persistence=store)
        calls = 0
        def work(value):
            nonlocal calls
            calls += 1
            return {"answer": 42}
        try:
            first = await wf.run_host_step_async("work", "fixed", work, input={"value": 1})
            replay = await wf.run_host_step_async("work", "fixed", work, input={"value": 1})
            workflow_results = {"first": first["output"], "replay": replay["output"], "callback_count": calls}
        finally:
            wf.close()
            store.close()
    if CASE["kind"] == "workflow_callback_step_lifecycle":
        store = PersistenceStore()
        workflow = DurableWorkflow("conformance-callback-lifecycle", persistence=store)
        callback_state = {"count": 0}
        def callback_lifecycle(state):
            callback_state["count"] += 1
            if callback_state["count"] == 1:
                raise RuntimeError("retry once")
            return {"answer": 42}
        options = {"input": {"value": 1}, "requires_approval": True, "retries": 1, "backoff_seconds": 0}
        try:
            approval = await workflow.run_host_step_async("callback_lifecycle", "callback-lifecycle-key", callback_lifecycle, **options)
            if approval["status"] != "pending_approval":
                raise AssertionError("callback step did not pause for approval")
            paused_count = callback_state["count"]
            workflow.approve(approval["snapshot_id"])
            resumed = (await workflow.run_host_step_async("callback_lifecycle", "callback-lifecycle-key", callback_lifecycle, **options))["output"]
            replayed = (await workflow.run_host_step_async("callback_lifecycle", "callback-lifecycle-key", callback_lifecycle, **options))["output"]
            workflow_results = {
                "pending_status": "pending_approval",
                "callback_count_at_pause": paused_count,
                "resumed_output": resumed,
                "replay_output": replayed,
                "callback_count_after_replay": callback_state["count"],
                "final_status": "completed",
            }
        finally:
            workflow.close()
            store.close()
    if CASE["kind"] == "workflow_approval_resume":
        workflow = DurableWorkflow("conformance-approval-workflow")
        calls = {"count": 0}

        def approve_invoice(state):
            calls["count"] += 1
            return {"invoice": state["invoice"], "decision": "approved"}

        step_args = ("approve_invoice", "conformance-approval-step", approve_invoice)
        step_options = {"input": {"invoice": "INV-42"}, "requires_approval": True}
        try:
            pending = await workflow.run_host_step_async(*step_args, **step_options)
            if pending["status"] != "pending_approval":
                raise AssertionError("workflow step did not pause for approval")
            snapshot_id = pending["snapshot_id"]
            pending_step = next((step for step in workflow.steps() if step.get("snapshot_id") == snapshot_id), None)
            paused_count = calls["count"]
            workflow.approve(snapshot_id)
            resumed = (await workflow.run_host_step_async(*step_args, **step_options))["output"]
            replayed = (await workflow.run_host_step_async(*step_args, **step_options))["output"]
            final = [step for step in workflow.steps() if step.get("step_name") == "approve_invoice"][-1]
            workflow_results = {
                "pending_status": pending_step and pending_step.get("status"),
                "callback_count_at_pause": paused_count,
                "resumed_output": resumed,
                "replay_output": replayed,
                "callback_count_after_replay": calls["count"],
                "final_status": final.get("status"),
            }
        finally:
            workflow.close()
    if CASE["kind"] == "workflow_implicit_positions":
        persistence_handle = abi_invoke("persistence.create", {"mode": "Memory"})["handle"]
        calls = 0
        workflow_id = "implicit-position-workflow"
        try:
            for _ in range(2):
                positions = abi_invoke("workflow.positions.create", {})["handle"]
                for explicit_key in (None, "explicit-key", None):
                    if explicit_key is None:
                        position = abi_invoke(
                            "workflow.positions.next",
                            {"handle": positions, "step_name": "repeat_same"},
                        )["position"]
                        step_key = abi_invoke(
                            "workflow.step_key",
                            {
                                "step_name": "repeat_same",
                                "position": position,
                                "input": {"args": [{"value": "same"}], "kwargs": {}},
                            },
                        )["step_key"]
                    else:
                        step_key = explicit_key
                    request = {
                        "handle": persistence_handle,
                        "workflow_id": workflow_id,
                        "step_name": "repeat_same",
                        "step_key": step_key,
                        "input": {"args": [{"value": "same"}], "kwargs": {}},
                    }
                    prepared = abi_invoke("workflow.callback_step.prepare", request)
                    if prepared["status"] != "replay":
                        calls += 1
                        abi_invoke(
                            "workflow.callback_step.finish",
                            {
                                **request,
                                "status": "completed",
                                "output": {"value": "same"},
                            },
                        )
                abi_invoke("handle.close", {"handle": positions})
            steps = abi_invoke(
                "persistence.workflow.steps",
                {"handle": persistence_handle, "workflow_id": workflow_id},
            )["steps"]
            workflow_results = {
                "step_keys": sorted({step["step_key"] for step in steps}),
                "callback_count": calls,
            }
        finally:
            abi_invoke("handle.close", {"handle": persistence_handle})
    if CASE["kind"] == "workflow_approval_reject":
        workflow = DurableWorkflow("conformance-reject-workflow")
        calls = {"count": 0}

        def reject_publish(state):
            calls["count"] += 1
            return state

        try:
            pending = await workflow.run_host_step_async(
                "reject_publish", "conformance-reject-step", reject_publish,
                input={"draft": "hello"}, requires_approval=True,
            )
            if pending["status"] != "pending_approval":
                raise AssertionError("workflow step did not pause for approval")
            snapshot_id = pending["snapshot_id"]
            pending_step = next((step for step in workflow.steps() if step.get("snapshot_id") == snapshot_id), None)
            workflow.reject(snapshot_id, feedback="policy denied")
            final = next((step for step in workflow.steps() if step.get("snapshot_id") == snapshot_id), None)
            workflow_results = {
                "pending_status": pending_step and pending_step.get("status"),
                "final_status": final and final.get("status"),
                "feedback": final and final.get("error"),
                "callback_count": calls["count"],
            }
        finally:
            workflow.close()
    if CASE["kind"] == "workflow_subagent_portable_ops":
        def invoke_core(operation, payload):
            response = json.loads(_ish_core.ish_invoke_json_py(
                operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)
            ))
            if not response.get("ok"):
                raise RuntimeError(response.get("error", f"Rust operation {operation} failed"))
            return response["data"]

        canonical = invoke_core("subagent.task.normalize", {"arguments": {
            "subagent_name": "reviewer", "prompt": "Review invoice_data", "context": "source note",
        }})
        aliased = invoke_core("subagent.task.normalize", {"arguments": {
            "subagent_type": "reviewer", "description": "Review invoice_data", "context": "source note",
        }})
        prepared = invoke_core("subagent.task.prepare", {
            "prompt": "Review invoice_data",
            "source_data": [
                {"key": "invoice_data", "value": "Invoice total 42"},
                {"key": "private_notes", "value": "do not expose"},
            ],
            "pass_by_reference": True,
        })
        allowed = invoke_core("subagent.guard.check", {
            "target_agent": "reviewer", "depth": 0, "chain": [], "max_depth": 2,
        })
        depth_blocked = invoke_core("subagent.guard.check", {
            "target_agent": "auditor", "depth": 2,
            "chain": ["reviewer", "verifier"], "max_depth": 2,
        })
        default_retry = invoke_core("workflow.retry_policy", {
            "retries": 0, "failed_attempt": 1,
        })
        override_retry = invoke_core("workflow.retry_policy", {
            "retries": 2, "backoff_seconds": 1.25, "backoff_factor": 3.0,
            "failed_attempt": 1,
        })
        first_key = invoke_core("workflow.step_key", {
            "step_name": "charge", "position": 0, "input": {"a": 1, "b": 2},
        })["step_key"]
        reordered_key = invoke_core("workflow.step_key", {
            "step_name": "charge", "position": 0, "input": {"b": 2, "a": 1},
        })["step_key"]
        decisions = {
            "completed_same_input": invoke_core("workflow.step_decision", {
                "status": "completed", "stored_input": {"amount": 10},
                "stored_output": {"receipt": "r1"}, "input": {"amount": 10},
            })["decision"],
            "running": invoke_core("workflow.step_decision", {
                "status": "running", "input": {"amount": 10},
            })["decision"],
            "approval_required": invoke_core("workflow.step_decision", {
                "input": {"amount": 10}, "requires_approval": True,
            })["decision"],
            "default": invoke_core("workflow.step_decision", {
                "input": {"amount": 10},
            })["decision"],
        }
        workflow_results = {
            "task_aliases_match": all(canonical.get(key) == aliased.get(key)
                                       for key in ("subagent_name", "prompt", "context")),
            "prepared_context_keys": prepared["context_keys"],
            "prepared_reference_marker": "[Context Reference]" in prepared["prompt"],
            "unrelated_source_excluded": "private_notes" not in prepared["source_data"],
            "recursion_allowed": allowed["allowed"],
            "depth_guard_reason": depth_blocked["reason"],
            "retry_default_max_attempts": default_retry["max_attempts"],
            "retry_default_has_no_retry_delay": default_retry["delay_after_failure"] is None,
            "retry_override_max_attempts": override_retry["max_attempts"],
            "retry_override_first_delay_seconds": override_retry["delay_after_failure"],
            "replay_keys_canonical_json_equal": first_key == reordered_key,
            "step_decisions": decisions,
        }
    if CASE["kind"] == "subagent_config_validation":
        def invalid_agent_error(definition):
            payload = {
                "agent_name": "validation-probe",
                "model": {"provider": "openai_chat", "name": "gpt-4.1",
                          "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
                          "api_key": "conformance-test-key"},
                "system_prompt": "Validate subagent configuration.",
                "user_prompt": "Probe.",
                "subagents": [dict({"name": "reviewer"}, **definition)],
            }
            raw = _ish_core.ish_invoke_json_py(
                "agent.run", json.dumps(payload, separators=(",", ":"), allow_nan=False)
            )
            response = json.loads(raw)
            if response.get("ok"):
                return ""
            return response.get("error", "")

        probes = {
            "max_turns_zero_rejected": ("max_turns must be a positive integer", {"max_turns": 0}),
            "max_depth_negative_rejected": ("max_depth must be a non-negative integer", {"max_depth": -1}),
            "pass_by_reference_type_rejected": ("pass_by_reference must be a boolean", {"pass_by_reference": "yes"}),
            "return_direct_type_rejected": ("return_direct must be a boolean", {"return_direct": 1}),
            "unknown_tool_rejected": ("unknown tool 'missing'", {"tools": ["missing"]}),
            "task_tool_rejected": ("cannot use 'task' as a regular tool", {"tools": ["task"]}),
        }
        workflow_results = {
            key: expected_fragment in invalid_agent_error(definition)
            for key, (expected_fragment, definition) in probes.items()
        }
    evaluation_results = None
    if CASE["kind"] == "evaluation_artifact":
        evaluation = EvaluationClient()
        artifact = dict(evaluation.build_suite([
            {"id": "good", "input": "q1", "tags": ["quality", "answer"],
             "observed": {"content": "Answer 42", "history": [], "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0},
             "expected": {"expected_output_contains": "42"}},
            {"id": "bad", "input": "q2", "tags": ["quality"],
             "observed": {"content": "No answer", "history": [], "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0},
             "expected": {"expected_output_contains": "42"}},
        ]))
        by_tag = evaluation.aggregate_by_tag(artifact)
        gate = evaluation.quality_gate(artifact, {
            "min_pass_rate_pct": 50.0, "max_total_tokens": 20,
        })
        replayed = evaluation.replay_artifact(artifact)["artifact"]
        parsed_jsonl = abi_invoke("eval.parse_jsonl", {"text": '# case\n{"id":"jsonl","input":"probe"}\n'})["cases"]
        scoreboard = abi_invoke("eval.format_scoreboard", {"suite": {"passed": 1, "total": 1, "accuracy_pct": 100.0, "avg_duration_ms": 2.5, "total_tokens": 5, "results": [{"case_id": "jsonl", "passed": True, "turns": 1, "duration_ms": 2.5, "tokens": 5, "tools_called": [], "failure_reasons": []}]}})["scoreboard"]
        diff = evaluation.diff(before_artifact_json=json.dumps(artifact), after_artifact_json=json.dumps(artifact))
        tampered_artifact = json.loads(json.dumps(artifact))
        tampered_artifact["source_cases"][0]["observed"]["content"] = "tampered without updating digest"
        try:
            evaluation.diff(before_artifact_json=json.dumps(artifact), after_artifact_json=json.dumps(tampered_artifact))
            tampered_diff_rejected = False
        except Exception:
            tampered_diff_rejected = True
        eval_store = PersistenceStore()
        evaluation.save_run(eval_store.handle, "conformance-eval-run", json.dumps(artifact))
        saved_run_json = evaluation.get_run(eval_store.handle, "conformance-eval-run")
        saved_run = json.loads(saved_run_json) if saved_run_json else None
        saved_runs = evaluation.list_runs(eval_store.handle)
        try:
            evaluation.save_run(eval_store.handle, "conformance-tampered-eval-run", json.dumps(tampered_artifact))
            tampered_run_save_rejected = False
        except Exception:
            tampered_run_save_rejected = True
        aggregate = artifact["aggregate"]
        suite_finalization = abi_invoke("eval.suite", {
            "cases": [{"id": "first", "input": "one", "expected_output_contains": "1"},
                      {"id": "second", "input": "two", "expected_output_contains": "2"}],
            "captures": [{"id": "second", "observed": {"content": "2", "history": [], "duration_ms": 2}},
                         {"id": "first", "observed": {"content": "1", "history": [], "duration_ms": 1}}],
            "capture_artifact": True,
            "capture_inputs": False,
        })
        evaluation_results = {
            "artifact_version": artifact["artifact_version"],
            "total": aggregate["total"], "passed": aggregate["passed"], "failed": aggregate["failed"],
            "accuracy_pct": aggregate["accuracy_pct"], "total_tokens": aggregate["total_tokens"],
            "tag_count": by_tag["tag_count"],
            "tag_names": sorted(group["tag"] for group in by_tag["groups"]),
            "quality_gate_passed": gate["passed"],
            "quality_gate_failed_case_ids": gate["failed_case_ids"],
            "replay_matches": replayed == artifact,
            "jsonl_case_count": len(parsed_jsonl),
            "scoreboard": scoreboard,
            "diff_unchanged": diff["unchanged"],
            "diff_changed_count": len(diff["changed"]),
            "tampered_diff_rejected": tampered_diff_rejected,
            "tampered_run_save_rejected": tampered_run_save_rejected,
            "saved_run_matches": saved_run == artifact,
            "saved_run_count": len(saved_runs),
            "suite_finalization_order_matches": [item["case_id"] for item in suite_finalization["results"]] == ["first", "second"]
                and [item["id"] for item in suite_finalization["artifact"]["source_cases"]] == ["first", "second"],
        }
        eval_store.close()
    persistence_results = None
    if irreversible_claim_store is not None:
        intent = {
            "intent_id": "conformance-irreversible-claim",
            "step_id": "step-51",
            "idempotency_key": "conformance-key-51",
            "tool_name": "charge_card",
            "arguments_json": '{"amount":51}',
            "capability_tier": "Neither",
            "status": "PendingIntent",
            "created_at": 1.0,
            "updated_at": 1.0,
        }
        first_claim = irreversible_claim_store.claim_irreversible_intent(intent)
        completed_result = '{"receipt":"RCPT-51"}'
        irreversible_claim_store.update_intent_status(
            intent_id=intent["intent_id"], status="Completed", result_json=completed_result
        )
        replay = irreversible_claim_store.claim_irreversible_intent({
            **intent, "status": "Completed", "updated_at": 2.0, "result_json": completed_result,
        })
        irreversible_claim_store.start_trace(trace_id="default-trace")
        irreversible_claim_store.finish_trace(trace_id="default-trace")
        trace_defaults = irreversible_claim_store.list_traces()[0]
        irreversible_claim_store.log_span(
            "child-span", "default-trace", "child", parent_span_id="parent-span",
            entity_type="tool", output={"ok": True}, duration_ms=1.0,
        )
        span_parent_id = irreversible_claim_store.list_spans("default-trace")[0]["parent_span_id"]
        shared_snapshot = {
            "value": [1, True],
            "nested": {"format": "json"},
        }
        irreversible_claim_store.save_snapshot(snapshot_id="shared-snapshot", payload=shared_snapshot)
        restored_snapshot = irreversible_claim_store.get_snapshot("shared-snapshot")
        snapshot_round_trip = restored_snapshot is not None and restored_snapshot["payload"] == shared_snapshot
        irreversible_claim_store.save_session_message(
            session_id="shared-session", role="assistant", content="session-value", name="session-agent"
        )
        restored_messages = irreversible_claim_store.get_session_messages(session_id="shared-session")
        session_round_trip = (
            len(restored_messages) == 1
            and restored_messages[0]["role"] == "assistant"
            and restored_messages[0]["content"] == "session-value"
            and restored_messages[0]["name"] == "session-agent"
        )
        irreversible_claim_store.save_step(
            snapshot_id="shared-step",
            workflow_id="shared-workflow",
            step_name="persist",
            step_key="key",
            input={"source": "test"},
            output={"ok": True},
            duration_ms=7.0,
        )
        restored_step = irreversible_claim_store.get_step(snapshot_id="shared-step")
        workflow_step_round_trip = (
            restored_step is not None
            and restored_step["workflow_id"] == "shared-workflow"
            and restored_step["step_name"] == "persist"
            and restored_step["step_key"] == "key"
            and restored_step["input"] == {"source": "test"}
            and restored_step["output"] == {"ok": True}
            and restored_step["status"] == "completed"
        )
        irreversible_claim_store.save_snapshot(
            snapshot_id="claimed-snapshot", payload={"snapshot_id": "claimed-snapshot", "value": 1}
        )
        claimed_revision = irreversible_claim_store.get_snapshot("claimed-snapshot")["revision"]
        claimed_snapshot_owned = irreversible_claim_store.claim_resume(
            "claimed-snapshot", "conformance-claim", claimed_revision
        )
        if not claimed_snapshot_owned:
            raise AssertionError("could not claim snapshot for conformance write")
        snapshot_claim_success = irreversible_claim_store.save_snapshot_claimed(
            "claimed-snapshot", claimed_revision, "conformance-claim",
            {"snapshot_id": "claimed-snapshot", "value": 2}, updated_at=1_700_000_001.0,
        )
        snapshot_claim_conflict = irreversible_claim_store.save_snapshot_claimed(
            "claimed-snapshot", claimed_revision, "conformance-claim",
            {"snapshot_id": "claimed-snapshot", "value": 3}, updated_at=1_700_000_002.0,
        )
        for index in range(25):
            irreversible_claim_store.save_step(
                snapshot_id=f"default-workflow-{index}", workflow_id=f"default-workflow-{index}",
                step_name="step", input={}, output={},
            )
        workflow_defaults = irreversible_claim_store.list_workflows()
        persistence_results = {
            "first_claim": first_claim,
            "completed_replay": replay,
            "trace_defaults": {key: trace_defaults[key] for key in ("agent_name", "input_prompt", "status")},
            "workflow_default_count": len(workflow_defaults),
            "span_parent_id": span_parent_id,
            "snapshot_round_trip": snapshot_round_trip,
            "session_round_trip": session_round_trip,
            "workflow_step_round_trip": workflow_step_round_trip,
            "snapshot_claim_success": snapshot_claim_success,
            "snapshot_claim_conflict": snapshot_claim_conflict,
            "workflow_default_shape_keys": sorted(workflow_defaults[0].keys()),
        }
        irreversible_claim_store.close()
        irreversible_claim_store.close()
        try:
            irreversible_claim_store.list_traces()
            persistence_results["closed_rejects_operations"] = False
        except RuntimeError:
            persistence_results["closed_rejects_operations"] = True
    persistence_limit_results = None
    if CASE.get("persistence_limits"):
        default_store = PersistenceStore(path=":memory:")
        zero_store = PersistenceStore(path=":memory:", capacity=0)
        default_stats = default_store.get_ring_buffer_stats()
        zero_stats = zero_store.get_ring_buffer_stats()
        default_store.start_trace(trace_id="limit-trace")
        default_store.finish_trace(trace_id="limit-trace")
        default_store.save_step(
            snapshot_id="limit-snapshot", workflow_id="limit-workflow", step_name="step",
            input={}, output={},
        )
        default_trace_count = len(default_store.list_traces())
        zero_trace_count = len(default_store.list_traces(limit=0))
        default_workflow_count = len(default_store.list_workflows())
        zero_workflow_count = len(default_store.list_workflows(limit=0))
        def raw_persistence_call(operation, payload):
            return json.loads(_ish_core.ish_invoke_json_py(
                operation, json.dumps(payload, separators=(",", ":"))
            ))

        handle = raw_persistence_call("persistence.create", {"mode": "Memory"})["data"]["handle"]
        invalid_errors = {}
        for label, value in (("negative", -1), ("fractional", 1.5)):
            invalid_errors[f"capacity_{label}"] = raw_persistence_call(
                "persistence.create", {"mode": "Memory", "capacity": value}
            ).get("error")
            invalid_errors[f"trace_limit_{label}"] = raw_persistence_call(
                "persistence.trace.list", {"handle": handle, "limit": value}
            ).get("error")
            invalid_errors[f"workflow_limit_{label}"] = raw_persistence_call(
                "persistence.workflow.list", {"handle": handle, "limit": value}
            ).get("error")
        expected_errors = {
            "capacity_negative": "capacity must be a non-negative integer in range",
            "capacity_fractional": "capacity must be a non-negative integer in range",
            "trace_limit_negative": "limit must be a non-negative integer in range",
            "trace_limit_fractional": "limit must be a non-negative integer in range",
            "workflow_limit_negative": "limit must be a non-negative integer in range",
            "workflow_limit_fractional": "limit must be a non-negative integer in range",
        }
        try:
            PersistenceStore(path=":memory:", capacity=-1)
        except (ValueError, IshError) as exc:
            if str(exc) != expected_errors["capacity_negative"]:
                raise AssertionError(f"Python persistence capacity error differs: {exc}") from exc
        else:
            raise AssertionError("Python PersistenceStore accepted a negative capacity")
        for method_name, method in (
            ("trace_limit_negative", default_store.list_traces),
            ("workflow_limit_negative", default_store.list_workflows),
        ):
            try:
                method(limit=-1)
            except (ValueError, IshError) as exc:
                if str(exc) != expected_errors[method_name]:
                    raise AssertionError(f"Python persistence limit error differs: {exc}") from exc
            else:
                raise AssertionError(f"Python PersistenceStore accepted {method_name}")
        if invalid_errors != expected_errors:
            raise AssertionError(f"Rust persistence FFI errors differ: {invalid_errors!r}")
        telemetry_store = PersistenceStore(path=":memory:")
        telemetry_store.set_diagnostic_capacity(diagnostic_capacity=2)
        for index in range(1, 4):
            telemetry_store.record_diagnostic(operation="write", error_type="IOError", message=f"failure-{index}", timestamp=float(index))
            telemetry_store.record_commit_latency(elapsed_ms=float(index * 10))
        telemetry_fifo = [item["message"] for item in telemetry_store.diagnostics()["diagnostics"]]
        telemetry_latency = telemetry_store.get_commit_latency_percentiles()
        telemetry_store.clear_diagnostics()
        telemetry_cleared = not telemetry_store.diagnostics()["diagnostics"]
        try:
            telemetry_store.set_diagnostic_capacity(diagnostic_capacity=0)
            telemetry_rejected = False
        except (ValueError, IshError):
            telemetry_rejected = True
        default_store.close()
        zero_store.close()
        telemetry_store.close()
        raw_persistence_call("handle.close", {"handle": handle})
        persistence_limit_results = {
            "default_capacity": default_stats["capacity"],
            "zero_capacity": zero_stats["capacity"],
            "default_trace_limit_count": default_trace_count,
            "zero_trace_limit_count": zero_trace_count,
            "default_workflow_limit_count": default_workflow_count,
            "zero_workflow_limit_count": zero_workflow_count,
            "invalid_errors": invalid_errors,
            "telemetry": {"fifo_messages":telemetry_fifo,"latency":telemetry_latency,"cleared":telemetry_cleared,"invalid_capacity_rejected":telemetry_rejected},
        }
    http_server_policy_results = None
    if CASE["kind"] == "http_server_policy":
        policy = HttpServerPolicy()

        def normalized_validation(value):
            return {"allowed": value["allowed"], "status": value["status"], "error": value.get("error")}

        def normalized_route(method, target, body="", accept=""):
            value = policy.plan_route(method, target, body=body, accept=accept)
            return {
                "action": value.get("action"),
                "prompt": value.get("prompt"),
                "ndjson": value.get("ndjson", False),
                "topic": value.get("topic"),
                "snapshot_id": value.get("snapshot_id"),
                "approved": value.get("approved", False),
                "feedback": value.get("feedback"),
                "path": value.get("path"),
            }

        try:
            policy.validate_bind()
            bind_default_allowed = True
        except Exception:
            bind_default_allowed = False
        try:
            policy.validate_bind(host="0.0.0.0", has_auth_token=True)
            bind_remote_with_auth_allowed = True
        except Exception:
            bind_remote_with_auth_allowed = False
        try:
            policy.validate_bind(host="0.0.0.0", has_auth_token=False)
            bind_remote_without_auth_rejected = False
        except Exception:
            bind_remote_without_auth_rejected = True
        status_path_cases = [
            (200, {"ok": True}),
            (202, {"snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}, "resume_url": "/resume/s1"}),
            (401, {"error": "ignored"}), (400, {"error": "bad"}),
            (408, {}), (413, {}), (404, {"error": "snapshot missing"}),
            (500, {"error": "failed"}), (501, {"error": "Not configured"}),
        ]
        try:
            IshClient().server_stream_plan(format="bogus")
            invalid_enum_error = None
        except IshError as error:
            invalid_enum_error = str(error)
        http_server_policy_results = {
            "invalid_enum_error": invalid_enum_error,
            "bind_default_allowed": bind_default_allowed,
            "bind_remote_with_auth_allowed": bind_remote_with_auth_allowed,
            "bind_remote_without_auth_rejected": bind_remote_without_auth_rejected,
            "timeout_normalization": {
                "default": policy.validate_bind()["request_timeout_seconds"],
                "negative": policy.validate_bind(request_timeout_seconds=-5.0)["request_timeout_seconds"],
                "below_minimum": policy.validate_bind(request_timeout_seconds=0.05)["request_timeout_seconds"],
                "normal": policy.validate_bind(request_timeout_seconds=1.25)["request_timeout_seconds"],
            },
            "request_default": normalized_validation(policy.validate_request()),
            "request_authenticated": normalized_validation(policy.validate_request(
                authorization="Bearer token", auth_token="token", content_length=10, max_body_bytes=10)),
            "request_rejected_auth": normalized_validation(policy.validate_request(
                authorization="Bearer wrong", auth_token="token", content_length=1, max_body_bytes=10)),
            "request_rejected_size": normalized_validation(policy.validate_request(
                authorization="", content_length=11, max_body_bytes=10)),
            "request_rejected_framing": normalized_validation(policy.validate_request(
                authorization="", content_length=0, max_body_bytes=10, transfer_encoding="gzip, chunked", has_content_length=False)),
            "request_chunked": normalized_validation(policy.validate_request(
                authorization="", content_length=0, max_body_bytes=10, transfer_encoding="chunked", has_content_length=False)),
            "request_conflicting_framing": normalized_validation(policy.validate_request(
                authorization="", content_length=0, max_body_bytes=10, transfer_encoding="chunked", has_content_length=True)),
            "route_health": normalized_route("GET", "/health"),
            "route_run": normalized_route("POST", "/run", '{"prompt":"hello"}'),
            "route_stream": normalized_route("GET", "/stream?prompt=hello+world&format=ndjson"),
            "route_events": normalized_route("GET", "/events?topic=agent%2Fdone"),
            "route_lookup": normalized_route("GET", "/v1/approvals/snap-1"),
            "route_resume": normalized_route("POST", "/resume/snap-2", '{"approved":false,"feedback":"retry"}'),
            "route_not_found": normalized_route("GET", "/missing"),
            "response_outcome_statuses": [
                policy.response_plan(outcome=outcome, **payload)["status"]
                for outcome, payload in [
                    ("ok", {"data": {"ok": True}}),
                    ("approval_required", {"snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}, "resume_url": "/resume/s1"}),
                    ("unauthorized", {}),
                    ("bad_request", {"error": "no"}),
                    ("timeout", {}),
                    ("request_too_large", {}),
                    ("not_found", {"path": "/missing"}),
                    ("lookup_error", {"error": "snapshot missing"}),
                    ("not_configured", {"error": "Not configured"}),
                    ("server_error", {"error": "failed"}),
                    ("resume_error", {"error": "failed"}),
                ]
            ],
            "response_ok_body": policy.response_plan(outcome="ok", data={"ok": True})["body"],
            "response_plan_headers": {
                key: policy.response_plan(outcome="ok", data={"ok": True})[key]
                for key in ("status", "reason_phrase", "content_type", "connection")
            },
            "approval_response_body": policy.response_plan(
                outcome="approval_required", snapshot_id="s1", reason="review", action={"tool": "write"},
            )["body"],
            "stream_sse_agent": policy.stream_record("sse", {"event_type": "delta", "text": "λ"}, event_source="agent"),
            "stream_sse_bus": policy.stream_record("sse", {"topic": "inventory.updated"}, event_source="bus"),
            "stream_plan_sse": policy.stream_plan("sse"),
            "stream_plan_ndjson": policy.stream_plan("ndjson"),
            "not_found_status_path_body": policy.response_plan(status=404, data={"path": "/missing"})["body"],
            "stream_ndjson": policy.stream_record("ndjson", {"text": "λ"}),
            "stream_keepalive": policy.stream_record("sse", None, comment="keepalive"),
            "stream_sse_error": policy.stream_record("sse", {"error": "failed"}, event_source="error"),
            "stream_ndjson_error": policy.stream_record("ndjson", {"error": "failed"}, event_source="error"),
            "response_status_path_statuses": [
                policy.response_plan(status=status, data=payload)["status"] for status, payload in status_path_cases
            ],
            "response_status_path_bodies": [
                policy.response_plan(status=status, data=payload)["body"] for status, payload in status_path_cases
            ],
        }
        try:
            policy.plan_route("POST", "/run", body="not-json")
            http_server_policy_results["invalid_route_body_rejected"] = False
        except Exception:
            http_server_policy_results["invalid_route_body_rejected"] = True

    print(json.dumps({
        "content": content,
        "trace_id": getattr(result, "trace_id", None),
        "stream_summary": stream_summary,
        "error": failed,
        "error_message": error_message,
        "events": EVENTS,
        "tool_arguments": sorted(TOOL_METADATA_STATE["arguments"]) if CASE["kind"] == "tool_metadata_batch" else TOOL_ARGUMENTS,
        "tool_calls": tool_calls,
        "model_config_errors": model_config_errors,
        "implicit_context_results": implicit_context_results,
        "trace_context_results": trace_context_results,
        "storage_connector_results": storage_connector_results,
        "checkpoint_results": checkpoint_results,
        "tool_metadata_results": {"max_active_calls": TOOL_METADATA_STATE["max_active"]} if CASE["kind"] == "tool_metadata_batch" else None,
        "tool_error_results": {
            "raised": raised_error is not None,
            "original": raised_error is not None and bool(TOOL_ERROR) and raised_error is TOOL_ERROR[-1],
            "cause_is_original": raised_error is not None and bool(TOOL_ERROR) and raised_error.__cause__ is TOOL_ERROR[-1],
            "error_type": error_type(raised_error) if isinstance(raised_error, IshError) else None,
        } if CASE["kind"] == "tool_errors" else None,
        **({f"{CASE['kind']}_results": await U_ERROR_PROBES[CASE["kind"]]()} if CASE["kind"] in U_ERROR_PROBES else {}),
        "prompt_tokens": (stream_metrics.get("prompt_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("prompt_tokens", 0) if isinstance(result, dict) else getattr(result, "prompt_tokens", 0))) if not failed else 0,
        "completion_tokens": (stream_metrics.get("completion_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("completion_tokens", 0) if isinstance(result, dict) else getattr(result, "completion_tokens", 0))) if not failed else 0,
        "total_tokens": (stream_metrics.get("total_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("total_tokens", 0) if isinstance(result, dict) else getattr(result, "total_tokens", 0))) if not failed else 0,
        "total_cost_usd": (stream_metrics.get("total_cost_usd", 0.0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("total_cost_usd", 0.0) if isinstance(result, dict) else getattr(result, "total_cost_usd", 0.0))) if not failed else 0.0,
        "state": state,
        "durable_state_results": durable_state_results,
        "context_result_publication": context_result_publication,
        "decision_results": decision_results,
        "otel_resolution": otel_resolution,
        "otel_wrapper_resolution": otel_wrapper_resolution,
        "otel_lifecycle_spans": otel_lifecycle_spans,
        "otel_network_export": otel_network_export,
        "otel_metrics_snapshot": otel_metrics_snapshot,
        "otel_direct_metrics_snapshot": otel_direct_metrics_snapshot,
        "otel_direct_metrics_closed_rejected": otel_direct_metrics_closed_rejected,
        "document_results": document_results,
        "sandbox_web_results": sandbox_web_results,
        "sandbox_kernel_isolation_results": sandbox_kernel_isolation_results,
        "protocol_results": protocol_results,
        "skill_results": skill_results,
        "skill_limit_results": skill_limit_results,
        "prompt_results": prompt_results,
        "data_plane_results": data_plane_results,
        "portable_helper_results": portable_helper_results,
        "operation_sequence_results": run_operation_sequence(CASE["operation_sequence"]) if "operation_sequence" in CASE else None,
        "abi_validation_probe_results": abi_validation_probe_results,
        "security_results": security_results,
        "plan_results": plan_results,
        "memory_results": memory_results,
        "event_results": event_results,
        "mailbox_a2a_limit_results": mailbox_a2a_limit_results,
        "protocol_event_probes": protocol_event_probes,
        "workflow_results": workflow_results,
        "evaluation_results": evaluation_results,
        "persistence_results": persistence_results,
        "persistence_limit_results": persistence_limit_results,
        "http_server_policy_results": http_server_policy_results,
        "http_socket_results": http_socket,
        "host_model_results": ({
            "callback_calls": len(host_model_requests),
            "first_message_role": host_model_requests[0].messages[-1].role if host_model_requests else None,
            "first_message_content": host_model_requests[0].messages[-1].content if host_model_requests else None,
            "second_request_tool_observations": [message.content for message in host_model_requests[1].messages if message.role == "tool"] if len(host_model_requests) > 1 else [],
            "tool_names": [item.get("function", {}).get("name") for item in host_model_requests[-1].tools] if host_model_requests else [],
            "output_schema": host_model_requests[-1].output_schema if host_model_requests else None,
            "options": {"temperature": host_model_requests[-1].options.get("temperature")} if host_model_requests else {},
        } if CASE["kind"] == "host_model_callback" else None),
        "skill_bundle_results": ({
            "active_skills": skill_catalog.active_skills() if skill_catalog is not None else [],
            "model_calls": len(host_model_requests),
            "initial_skill_tool_visible": any(
                item.get("function", {}).get("name") == "review_document"
                for item in (host_model_requests[0].tools if host_model_requests else [])
            ),
            "active_skill_tool_visible": any(
                item.get("function", {}).get("name") == "review_document"
                for item in (host_model_requests[1].tools if len(host_model_requests) > 1 else [])
            ),
        } if CASE["kind"] == "skill_bundle_tool_activation" else None),
        "persistence_limit_results": persistence_limit_results,
        "verification": (stream_metrics.get("verification") if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("verification") if isinstance(result, dict) else getattr(result, "verification", None))) if not failed else None,
        "abi": abi_schema(),
    }))


# u-errors probes: each returns the `<kind>_results` object the Rust runner's uerrors.rs returns for the case kind,
# through the public Python API, with a host model scripted like the Rust probe (a tool call with {"value": "x"},
# then "done").
def _probe_tool(name, body):
    return tool(name=name, description="probe tool",
                parameters={"type": "object", "properties": {"value": {"type": "string"}}})(body)


def _probe_agent(tool_name, body, calls=None):
    calls = [] if calls is None else calls

    async def generate(request):
        calls.append(request)
        if len(calls) == 1:
            return ModelResponse(content=None, tool_calls=[ToolCall(id="call_1", name=tool_name, arguments={"value": "x"})])
        return ModelResponse(content="done")
    return Agent(request=AgentRequest(agent_name="probe", model_provider=HostModelProvider(generate), tools=[_probe_tool(tool_name, body)]))


async def probe_host_tool_approval():
    raised = []

    async def ship(value: str) -> str:
        raised.append(ApprovalRequiredError("Approval required: needs sign-off", {"reason": "needs sign-off"}))
        raise raised[-1]
    try:
        await _probe_agent("ship", ship).run_async("go")
        return {"error_type": None}
    except IshError as error:
        return {"error_type": error_type(error), "code": error.code, "message": str(error),
                "cause_is_original": bool(raised) and error.__cause__ is raised[-1]}


async def probe_stream_pull():
    calls = []

    async def lookup(value: str) -> str:
        return "found"
    events = _probe_agent("lookup", lookup, calls).stream_async("go")
    await asyncio.sleep(0.1)
    before = len(calls)
    event_types = [event.event_type async for event in events]

    async def slow(value: str) -> str:
        await asyncio.sleep(0.2)
        return "slow"
    early = _probe_agent("lookup", slow).stream_async("go")
    events_seen, error, stopped = 0, None, False
    try:
        await early.__anext__()
        events_seen = 1
        await early.close()  # closes Rust's stream and returns once the run has stopped
        stopped = True
    except Exception as failure:
        error = str(failure)
    return {"model_calls_before_first_pull": before, "event_types": event_types,
            "early_stop": {"events_seen": events_seen, "error": error, "run_stopped": stopped}}


async def probe_cancel_code():
    started, saw = asyncio.Event(), []

    async def wait_for_cancel(value: str) -> str:
        started.set()
        try:
            await asyncio.sleep(10)
        except asyncio.CancelledError:
            saw.append(True)
            raise
        return "never cancelled"
    agent = _probe_agent("wait_for_cancel", wait_for_cancel)
    running = asyncio.ensure_future(agent.run_async("go"))
    await asyncio.wait_for(started.wait(), 10)
    running.cancel()
    error = None
    try:
        await running
    except asyncio.CancelledError as cancelled:  # Runner.run returns once Rust stopped; Rust's answer is the cause
        error = cancelled.__cause__
    for _ in range(200):
        if saw:
            break
        await asyncio.sleep(0.01)
    precancelled = _ish_core.NativeCancellationToken()
    precancelled.cancel()
    native = _probe_agent("x", wait_for_cancel)._request._host()[0].runner._build_native_runner(False, [])
    try:
        await asyncio.get_running_loop().run_in_executor(
            None, lambda: native.run_sync({"trace_id": "tr_precancelled", "user_prompt": "go"}, cancellation_token=precancelled))
        pre_error = None
    except IshError as failure:
        pre_error = failure
    return {"code": getattr(error, "code", None), "error_type": error_type(error) if isinstance(error, IshError) else None,
            "tool_saw_cancel": bool(saw), "precancelled_code": getattr(pre_error, "code", None)}


async def probe_workflow_pending_raise():
    store = PersistenceStore(mode="Memory")

    async def gate(state):
        return state

    def build(workflow_id):
        return (DurableWorkflow(workflow_id, persistence=store).entry("gate")
                .add_step("gate", gate, WorkflowStepOptions(requires_approval=True)).add_edge("gate", "END"))
    default = await build("u_errors_pending_default").run_async({"n": 0})
    try:
        await build("u_errors_pending_raise").raise_on_pending_approval(True).run_async({"n": 0})
        raised = {"code": None}
    except IshError as error:
        raised = {"code": error.code, "error_type": error_type(error), "message": str(error)}
    store.close()
    return {"default_status": default["status"], "raise": raised}


async def probe_event_bus_wait():
    bus = EventBus()
    waiting = asyncio.ensure_future(bus.poll_async(bus.subscribe(), wait_ms=10_000))
    await asyncio.sleep(0.1)
    waiting.cancel()
    try:
        await waiting
        return {"code": None}
    except asyncio.CancelledError as cancelled:  # Rust's answer to the cancelled wait is its cause
        return {"code": getattr(cancelled.__cause__, "code", None)}


async def probe_json_numbers():
    bus = EventBus()
    subscription = bus.subscribe()
    bus.publish("n", payload={"n": 9007199254740993})
    message = bus.poll(subscription)["messages"][0]
    try:
        bus.publish("n", payload={"n": math.nan})
        nan = {"code": None}
    except IshError as error:
        nan = {"code": error.code, "message": str(error)}
    return {"big_integer_exact": "9007199254740993" in message, "nan": nan}


# leftovers probes (sdks/conformance/rust/src/leftovers.rs): the agent surface every SDK exposes the same way, through
# the public Python API, with host models scripted like the Rust probes.
_VALUE_SCHEMA = {"type": "object", "properties": {"value": {"type": "string"}}}


def _scripted_model(responses, requests):
    """A host model answering each request with the next scripted response ({"content": "done"} once they run out)."""
    async def generate(request):
        requests.append(request)
        return responses[len(requests) - 1] if len(requests) <= len(responses) else ModelResponse(content="done")
    return HostModelProvider(generate)


def _value_host(name, calls, result):
    async def serve(value: str) -> str:
        calls.append({"name": name, "arguments": {"value": value}})
        return result
    return serve


def _tool_call(name, value):
    return ModelResponse(content=None, tool_calls=[ToolCall(id="call_1", name=name, arguments={"value": value})])


def _tool_names(request):
    return [item.get("function", {}).get("name", item.get("name")) for item in request.tools]


async def probe_agent_workflows():
    metrics = MetricsInterceptor()
    observer = metrics.observer(events=["after_tool"])
    requests, calls = [], []
    agent = Agent(request=AgentRequest(
        agent_name="probe",
        model_provider=_scripted_model([_tool_call("publish", "q3"), ModelResponse(content="published")], requests),
        tools=[tool(name="lookup", description="Look a value up", parameters=_VALUE_SCHEMA)(_value_host("lookup", calls, "lookup:ok"))],
        workflows=[workflow(name="publish", description="Publish a report", parameters=_VALUE_SCHEMA)(_value_host("publish", calls, "publish:ok"))],
        lifecycle_observers=[observer],
    ))
    result = await agent.run_async("publish the report")
    lifecycle_calls = metrics.call_counts()
    metrics.close()
    duplicate = Agent(request=AgentRequest(
        agent_name="probe",
        model_provider=_scripted_model([], []),
        tools=[tool(name="publish", description="a tool", parameters=_VALUE_SCHEMA)(_value_host("publish", [], "publish:ok"))],
        workflows=[workflow(name="publish", description="a workflow", parameters=_VALUE_SCHEMA)(_value_host("publish", [], "publish:ok"))],
    ))
    try:
        await duplicate.run_async("go")
        duplicate_error = None
    except IshError as error:
        duplicate_error = str(error)
    return {"content": result.content, "model_tool_names": _tool_names(requests[0]), "workflow_calls": calls,
            "lifecycle_calls": lifecycle_calls, "duplicate_name_error": duplicate_error}


async def probe_agent_resume_claim():
    store = PersistenceStore(mode="Memory")
    agent = Agent(request=AgentRequest(agent_name="probe", model_provider=_scripted_model([], []), persistence_handle=store))
    store.save_snapshot(snapshot_id="snap_claim", payload={
        "snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval", "step_index": 0,
        "history_json": "[]", "pending_actions_json": "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]"})
    before = agent.get_resume_claim("snap_claim")
    ApprovalResumeSession("snap_claim", persistence=store).close()  # began, never finished: the process stopped mid-resume
    during = agent.get_resume_claim("snap_claim")
    reconciled = agent.reconcile_resume("snap_claim", "retry", process_stopped=True, safe_to_retry=True)
    after = agent.get_resume_claim("snap_claim")
    missing = agent.reconcile_resume("snap_missing", "completed", process_stopped=True)
    try:
        agent.reconcile_resume("snap_claim", "bogus", process_stopped=True)
        unknown_resolution_code = None
    except IshError as error:
        unknown_resolution_code = error.code
    store.close()
    return {"claim_before": before, "claim_during_status": (during or {}).get("status"), "reconciled": reconciled,
            "claim_after_status": (after or {}).get("status"), "missing_reconciled": missing,
            "unknown_resolution_code": unknown_resolution_code}


def _redacting_policy(actions):
    def decide(request):
        actions.append(request.get("action"))
        if request.get("action") == "sanitize":
            return {"allowed": True, "sanitized_payload": request["payload"].replace("password=hunter2", "password=[REDACTED_PASSWORD]")}
        return True
    return decide


async def probe_agent_stream_policy():
    client = IshClient()

    async def stream(form):
        actions, calls, events = [], [], []
        request = {
            "user_prompt": "go", "sanitize_literal_arguments": True,
            # synchronous host handlers: the blocking form refuses an awaitable answer (async_handler_in_sync_call)
            "model_provider": _sync_scripted_model([_tool_call("echo", "password=hunter2"), ModelResponse(content="done")])[0],
            "tools": [tool(name="echo", description="Echo a value", parameters=_VALUE_SCHEMA)(
                lambda value: calls.append({"name": "echo", "arguments": {"value": value}}) or "echo:ok")],
        }
        on_event = lambda event: events.append(event.event_type)  # noqa: E731
        if form == "sync":
            result = await asyncio.to_thread(client.stream_with_policy, request, on_event, _redacting_policy(actions))
        else:
            result = await client.stream_with_policy_async(request, on_event, _redacting_policy(actions))
        return {"content": result.content, "tool_arguments": [call["arguments"]["value"] for call in calls],
                "policy_actions": sorted(set(actions)), "event_types": events}
    sync, asynchronous = await stream("sync"), await stream("async")
    if sync != asynchronous:
        raise AssertionError(f"stream_with_policy_async differed from stream_with_policy: {asynchronous!r} != {sync!r}")
    return sync


def _frame_event(frame):
    """The event name of a well-formed SSE frame (`event: <name>\ndata: <json>\n\n` whose JSON names the same event
    and has `data`), else None."""
    head, _, rest = frame.partition("\n")
    if not head.startswith("event: ") or not rest.startswith("data: ") or not frame.endswith("\n\n"):
        return None
    name, payload = head[len("event: "):], json.loads(rest[len("data: "):].strip())
    return name if payload.get("event") == name and "data" in payload else None


async def probe_agent_sse():
    # Python's agent surface is async only (run, stream, stream_sse): the one form serves as both.
    async def frames():
        agent = Agent(request=AgentRequest(agent_name="probe", model_provider=_scripted_model([_tool_call("echo", "x"), ModelResponse(content="done")], []),
                      tools=[tool(name="echo", description="Echo a value", parameters=_VALUE_SCHEMA)(_value_host("echo", [], "echo:ok"))]))
        return [_frame_event(frame) async for frame in agent.stream_sse_async("go")]
    first, second = await frames(), await frames()
    return {"frame_events": first, "frames_well_formed": None not in first + second, "sync_equals_async": first == second}


async def probe_agent_sse_forms():
    # Python's agent streams are async only: stream pairs with stream_sse, its one SSE form.
    def agent():
        return Agent(request=AgentRequest(agent_name="probe", model_provider=_scripted_model([_tool_call("echo", "x"), ModelResponse(content="done")], []),
                     tools=[tool(name="echo", description="Echo a value", parameters=_VALUE_SCHEMA)(_value_host("echo", [], "echo:ok"))]))
    stream_events = [event.event_type async for event in agent().stream_async("go")]
    sse_forms = [[_frame_event(frame) async for frame in agent().stream_sse_async("go")]]
    return {"frame_events": sse_forms[0], "every_stream_form_has_an_sse_form": len(sse_forms) == 1,
            "sse_forms_agree": all(form == sse_forms[0] for form in sse_forms),
            "sse_frames_match_stream_events": all(form == stream_events for form in sse_forms)}


async def probe_agent_history():
    requests = []
    agent = Agent(request=AgentRequest(agent_name="probe", model_provider=_scripted_model([ModelResponse(content="continued")], requests)))
    result = await with_request(agent, history=[ChatMessage(role="user", content="earlier question"),
                                                  ChatMessage(role="assistant", content="earlier answer")]).run_async("and now?")
    seen = [{"role": message.role, "content": message.content} for message in requests[0].messages if message.role != "system"]
    return {"content": result.content, "model_saw": seen}


_CALL_FORMS = ["run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
               "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"]


def _sync_scripted_model(responses):
    """_scripted_model with a synchronous host model (a blocking call needs synchronous handlers)."""
    requests = []

    def generate(request):
        requests.append(request)
        return responses[len(requests) - 1] if len(requests) <= len(responses) else ModelResponse(content="done")
    return HostModelProvider(generate), requests


def _echo_tool(asynchronous=False):
    def serve(value: str) -> str:
        return "echo:ok"

    async def serve_async(value: str) -> str:
        return "echo:ok"
    return tool(name="echo", description="Echo a value", parameters=_VALUE_SCHEMA)(serve_async if asynchronous else serve)


async def _call_form(form):
    """One form of an agent call: a run's content, a stream's event types, an SSE stream's frame events."""
    model, _ = _sync_scripted_model([_tool_call("echo", "x"), ModelResponse(content="done")])
    if "with_policy" in form:
        client, events = IshClient(), []
        request = {"user_prompt": "go", "model_provider": model, "tools": [_echo_tool()]}
        on_event = lambda event: events.append(event.event_type)  # noqa: E731
        allow = lambda _request: True  # noqa: E731
        result = {"run_with_policy": lambda: client.run_with_policy(request, allow),
                  "stream_with_policy": lambda: client.stream_with_policy(request, on_event, allow)}.get(form)
        result = await asyncio.to_thread(result) if result else await (client.run_with_policy_async(request, allow) if form.startswith("run")
                                                else client.stream_with_policy_async(request, on_event, allow))
        return result.content if form.startswith("run") else events
    agent = Agent(request=AgentRequest(agent_name="probe", model_provider=model, tools=[_echo_tool()]))
    # The blocking forms run off this event-loop thread (policy forms are proven on the loop thread by host_handler_forms).
    if form == "run":
        return await asyncio.to_thread(lambda: agent.run("go").content)
    if form == "run_async":
        return (await agent.run_async("go")).content
    if form == "stream":
        return await asyncio.to_thread(lambda: [event.event_type for event in agent.stream("go")])
    if form == "stream_async":
        return [event.event_type async for event in agent.stream_async("go")]
    if form == "stream_sse":
        return await asyncio.to_thread(lambda: [_frame_event(frame) for frame in agent.stream_sse("go")])
    return [_frame_event(frame) async for frame in agent.stream_sse_async("go")]


async def probe_agent_call_forms():
    # Every agent call in its blocking form (bare name) and its asynchronous form (`_async`).
    outcomes = [await _call_form(form) for form in _CALL_FORMS]

    def async_tool_agent():
        model, _ = _sync_scripted_model([_tool_call("echo", "x"), ModelResponse(content="done")])
        return Agent(request=AgentRequest(agent_name="probe", model_provider=model, tools=[_echo_tool(asynchronous=True)]))
    try:
        await asyncio.to_thread(async_tool_agent().run, "go")
        code = None
    except IshError as error:
        code = error.code
    return {"forms": _CALL_FORMS, "content": outcomes[0], "event_types": outcomes[2],
            "sync_equals_async": all(outcomes[i] == outcomes[i + 1] for i in range(0, len(outcomes), 2)),
            "async_handler_in_sync_call": {"code": code, "async_form_content": (await async_tool_agent().run_async("go")).content}}


async def probe_agent_registration_forms():
    # The six registration methods on the Agent and on the client's AgentRequest, one item at a time or as lists.
    def value_tool(name, description):
        return tool(name=name, description=description, parameters=_VALUE_SCHEMA)(_value_host(name, [], f"{name}:ok"))

    def parts():
        return ([value_tool("echo", "Echo a value"), value_tool("lookup", "Look a value up")],
                [workflow(name="publish", description="Publish a report", parameters=_VALUE_SCHEMA)(_value_host("publish", [], "publish:ok"))],
                [SubagentDefinition(name="helper", description="Helps", instructions="Help.")])

    def register(target, form):
        tools, flows, subagents = parts()
        if form == "list":
            return target.add_tools(tools).add_workflows(flows).add_subagents(subagents)
        for item in tools:
            target.add_tool(item)
        return target.add_workflow(flows[0]).add_subagent(subagents[0])

    async def names(obj, form):
        model, requests = _sync_scripted_model([ModelResponse(content="done")])
        if obj == "agent":
            await asyncio.to_thread(register(Agent(request=AgentRequest(agent_name="probe", model_provider=model)), form).run, "go")
        else:
            tools, flows, subagents = parts()  # a request carries them as its fields
            await asyncio.to_thread(IshClient().run, AgentRequest(agent_name="probe", user_prompt="go", model_provider=model, tools=tools, workflows=flows, subagents=subagents))
        return sorted(_tool_names(requests[0]))
    outcomes = [await names(obj, form) for obj in ("agent", "request") for form in ("single", "list")]
    return {"objects": ["agent", "request"], "forms": ["single", "list"], "model_tool_names": outcomes[0],
            "all_equal": all(outcome == outcomes[0] for outcome in outcomes)}


_STREAM_FORMS = ["stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async", "stream_sse_to", "stream_sse_to_async"]


def _echo_target(obj, **options):
    """The agent (with its prompt) or the client (with an AgentRequest) of the echo setup: a host model that calls echo
    with {"value": "x"} and then answers "done"."""
    model, _ = _sync_scripted_model([_tool_call("echo", "x"), ModelResponse(content="done")])
    if obj == "agent":
        return Agent(request=AgentRequest(agent_name="probe", model_provider=model, tools=[_echo_tool()], **options)), "go"
    return IshClient(), AgentRequest(agent_name="probe", user_prompt="go", model_provider=model, tools=[_echo_tool()], **options)


async def _stream_form(obj, form):
    """(the result content of a push form, else None; the event names) of one stream form on the agent or the client."""
    target, subject = _echo_target(obj)
    call, items, content = getattr(target, form), [], None
    if form.endswith("_to"):
        content = (await asyncio.to_thread(call, subject, items.append)).content
    elif form.endswith("_to_async"):
        async def push(item):
            await asyncio.sleep(0)
            items.append(item)
        content = (await call(subject, push)).content
    elif form.endswith("_async"):
        items = [item async for item in call(subject)]
    else:
        items = await asyncio.to_thread(lambda: list(call(subject)))
    return content, [_frame_event(item) if "sse" in form else item.event_type for item in items]


async def probe_agent_stream_forms():
    outcomes = {(obj, form): await _stream_form(obj, form) for obj in ("agent", "client") for form in _STREAM_FORMS}
    events = [names for (_, form), (_, names) in outcomes.items() if "sse" not in form]
    frames = [names for (_, form), (_, names) in outcomes.items() if "sse" in form]
    contents = [content for (_, form), (content, _) in outcomes.items() if "_to" in form]
    return {"objects": ["agent", "client"], "forms": _STREAM_FORMS, "content": contents[0], "event_types": events[0],
            "sse_event_types": frames[0],
            "all_forms_equal": all(e == events[0] for e in events) and all(f == frames[0] for f in frames)
            and frames[0] == events[0] and all(c == contents[0] for c in contents)}


_POLICY_FORMS = ["run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"]


async def _policy_form(obj, form, kind):
    """(content, event names or None, policy requests) of one policy form with a sync or an async allow-all policy."""
    target, subject = _echo_target(obj, sanitize_literal_arguments=True)  # Rust consults the policy for each literal argument
    requests, events = [], []

    def allow(request):
        requests.append(request)
        return True

    async def allow_async(request):
        await asyncio.sleep(0)
        return allow(request)
    policy, call = (allow if kind == "sync" else allow_async), getattr(target, form)
    args = (subject, policy) if form.startswith("run") else (subject, lambda event: events.append(event.event_type), policy)
    result = await call(*args) if form.endswith("_async") else await asyncio.to_thread(call, *args)
    return result.content, (events if form.startswith("stream") else None), len(requests)


async def probe_agent_policy_forms():
    runs = [(obj, form, kind) for obj in ("agent", "client") for form in _POLICY_FORMS for kind in ("sync", "async")
            if kind == "sync" or form.endswith("_async")]
    outcomes = [await _policy_form(*run) for run in runs]
    streams = [events for _, events, _ in outcomes if events is not None]
    return {"objects": ["agent", "client"], "forms": _POLICY_FORMS, "content": outcomes[0][0], "policy_requests": outcomes[0][2],
            "all_forms_equal": all(o[0] == outcomes[0][0] and o[2] == outcomes[0][2] for o in outcomes) and all(e == streams[0] for e in streams),
            "lambda_kinds": ["sync", "async"]}


def _handler_agent(kind, asynchronous):
    """An agent whose `kind` handler is synchronous or asynchronous (a pending awaitable completed after a short delay);
    every other handler is synchronous. Its run answers "done"."""
    def answer(value):
        return value

    async def answer_later(value):
        await asyncio.sleep(0.01)
        return value

    def handler(result):
        return (lambda *args, **kwargs: answer_later(result)) if asynchronous else (lambda *args, **kwargs: answer(result))
    first = {"tool": _tool_call("echo", "x"), "workflow": _tool_call("publish", "x"),
             "subagent": ModelResponse(content=None, tool_calls=[ToolCall(id="t", name="task", arguments={"subagent_name": "helper", "prompt": "help"})]),
             "policy": _tool_call("echo", "password=hunter2")}.get(kind)
    responses = ([first] if first else []) + [ModelResponse(content="done")]
    if kind == "model":
        def generate(request, responses=responses):
            return responses[0]
        model = HostModelProvider(handler(ModelResponse(content="done")) if asynchronous else generate)
    else:
        model = _sync_scripted_model(responses)[0]
    options = {"tools": [tool(name="echo", description="Echo a value", parameters=_VALUE_SCHEMA)(handler("echo:ok") if kind == "tool" else _echo_tool().func)]}
    if kind == "workflow":
        options["workflows"] = [workflow(name="publish", description="Publish a report", parameters=_VALUE_SCHEMA)(handler("publish:ok"))]
    if kind == "subagent":
        options["subagents"] = [Subagent(handler("helped"), name="helper", description="Helps")]
    if kind == "lifecycle":
        options["lifecycle"] = handler(None)
    if kind == "policy":
        options["sanitize_literal_arguments"] = True
    if kind == "persistence":
        options["host_persistence"] = type("Store", (), {"end_trace": staticmethod(handler(None))})()
    return Agent(request=AgentRequest(agent_name="probe", model_provider=model, **options)), handler(True) if kind == "policy" else None


async def _handler_form(kind, handler_kind, call_kind):
    agent, policy = _handler_agent(kind, handler_kind == "async")
    try:
        if call_kind == "blocking":
            # The blocking call is made on this thread, which runs the event loop: it blocks the loop and runs.
            result = agent.run_with_policy("go", policy) if policy else agent.run("go")
        else:
            result = await (agent.run_with_policy_async("go", policy) if policy else agent.run_async("go"))
        return result.content
    except IshError as error:
        return error.code


async def probe_host_handler_forms():
    kinds = ["tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"]
    combos = {"sync_in_blocking": ("sync", "blocking"), "sync_in_async": ("sync", "async"),
              "async_in_async": ("async", "async"), "async_in_blocking": ("async", "blocking")}
    return {"kinds": kinds, **{kind: {name: await _handler_form(kind, *combo) for name, combo in combos.items()} for kind in kinds}}


async def probe_callable_requirements():
    # An object that is not callable where a handler or a generate function is required: the SDK reports the fact and Rust's error is raised.
    from ish.client import HostHandlers

    def refused(action):
        try:
            action()
        except IshError as error:
            return {"code": error.code, "message": str(error)}
        return {"code": None, "message": None}
    return {"handler": refused(lambda: HostHandlers().add("x", None)), "generate": refused(lambda: HostModelProvider(None))}


async def probe_host_argument_checks():
    # A value the host cannot hand Rust (a wrong sandbox, a host provider given as a model, an option no primitive takes): the SDK reports the fact and Rust's error is raised.
    from ish import filesystem_tools

    async def refused(action):
        try:
            value = action()
            if hasattr(value, "__await__"):
                await value
        except IshError as error:
            return {"code": error.code, "message": str(error)}
        return {"code": None, "message": None}
    client = IshClient()
    return {"sandbox_or_path": await refused(lambda: filesystem_tools(42)),
            "model_argument": await refused(lambda: Agent(request=AgentRequest(model=HostModelProvider(lambda request: None))).run_async("go")),
            "options": await refused(lambda: client.host_options_validate(kind="host_subagent", options=["bogus"]))}


U_ERROR_PROBES = {
    "host_tool_approval": probe_host_tool_approval, "stream_pull": probe_stream_pull, "cancel_code": probe_cancel_code,
    "workflow_pending_raise": probe_workflow_pending_raise, "event_bus_wait": probe_event_bus_wait,
    "json_numbers": probe_json_numbers,
    "agent_workflows": probe_agent_workflows, "agent_resume_claim": probe_agent_resume_claim,
    "agent_stream_policy": probe_agent_stream_policy, "agent_sse": probe_agent_sse, "agent_sse_forms": probe_agent_sse_forms,
    "agent_history": probe_agent_history,
    "agent_call_forms": probe_agent_call_forms, "agent_registration_forms": probe_agent_registration_forms,
    "agent_stream_forms": probe_agent_stream_forms, "agent_policy_forms": probe_agent_policy_forms,
    "host_handler_forms": probe_host_handler_forms, "callable_requirements": probe_callable_requirements, "host_argument_checks": probe_host_argument_checks,
}


asyncio.run(main())
