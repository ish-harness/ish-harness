import asyncio
import json
import math
import os
import tempfile
from pathlib import Path
from typing import Any, Optional

from ish import Agent, DecisionsClient, AgentsMdMemory, AnthropicModel, ApprovalRequired, AsyncDelegationFleet, AsyncJobStore, BlobTable, BoundedMailbox, ChatMessage, ConnectorPersistence, Context, ContextOffloader, ContextOffloadInterceptor, DataPlanePolicy, DocumentIndex, DurableWorkflow, EventBus, GeminiModel, KernelSandbox, LocalSandbox, MemoryStore, Metrics, ModelCascade, NativeObjectTable, NetworkPolicy, OTelInterceptor, OTelGenAIInterceptor, MetricsInterceptor, OpenAICompatibleModel, OpenAIResponsesModel, PermissionRule, PermissionsManager, Plan, ProcessSandbox, RegisterAccessRule, RunnerCheckpointStore, SecretMasker, SQLiteLogger, SharedScratchpad, Skill, SkillCatalog, SkillRegistry, Subagent, SubagentDefinition, WorkflowAdapterPersistence, aggregate_eval_artifact_by_tag, assemble_system_prompt, build_eval_artifact, capture_environment_fingerprint, diff_eval_artifacts, evaluate_eval_quality_gate, fetch_page, filesystem_tools, mark_prompt_cacheable, replay_eval_artifact, run_wasi_module, step as ish_step, tool, verify_environment_integrity
from ish import _ish_core
from ish import HostModelProvider, HostModelRequest, ModelResponse, ToolCall
from ish.skills import parse_skill_markdown
from ish.abi import abi_invoke, abi_schema
from ish import ACPServer, A2ARouter, AGUIEvent, AGUIStream, MCPClient, MCPServer, RemoteMCPClient, Tool
from ish.primitives.interceptors import PlanningInterceptor
from ish.context import BM25Index, HostObjectTable
from ish.integrations.server import HTTPServerPolicy
from types import SimpleNamespace


CASE = json.loads(
    Path(os.environ["ISH_CONFORMANCE_CASE_FILE"]).read_text(encoding="utf-8")
    if os.environ.get("ISH_CONFORMANCE_CASE_FILE")
    else os.environ["ISH_CONFORMANCE_CASE_JSON"]
)
EVENTS = []
TOOL_ARGUMENTS = []
TOOL_METADATA_STATE = {"active": 0, "max_active": 0, "arguments": []}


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


@tool(name="echo", description="Echo the supplied value")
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


@tool(name="echo", description="Execute an approved action.", requires_approval=True)
async def approved_echo(value: str) -> str:
    TOOL_ARGUMENTS.append(value)
    return f"received:{value}"


@tool(name="flaky_query", description="Look up a record.")
async def flaky_query(query: str) -> str:
    TOOL_ARGUMENTS.append(query)
    return "Not found"


@tool(name="batch_lookup", description="Look up each supplied record.", unfoldable=True)
async def batch_lookup(items: list[str]) -> str:
    TOOL_ARGUMENTS.append(items)
    return f"lookup:{items}"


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
zip_pairs.parameters_schema = _pair_parameters_schema
cartesian_pairs.parameters_schema = _pair_parameters_schema
invalid_pairs.parameters_schema = _pair_parameters_schema


@tool(name="large_output", description="Return a long record body.")
async def large_output(value: str) -> str:
    TOOL_ARGUMENTS.append(value)
    return f"large-output:{'x' * 128}"


@tool(name="lookup", description="Look up a host model callback fixture.")
async def host_model_lookup(key: str) -> str:
    TOOL_ARGUMENTS.append(key)
    return f"value:{key}"


class ConformanceWorker:
    name = "worker"

    async def __call__(self, prompt: str) -> str:
        return f"done:{prompt}"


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
        **{key: flags[key] for key in ("read_only", "mutates", "parallel_safe") if key in flags},
    )


async def main():
    host_model_requests: list[HostModelRequest] = []
    shared_context = Context(initial_data=CASE.get("initial_source_data", {})) if CASE["kind"] in ("portable_subagent_nested", "portable_subagent_depth", "context_result_publication") else None
    irreversible_claim_store = SQLiteLogger(db_path=":memory:") if CASE.get("persistence_claim") else None
    agent_trace_connector = _ConformanceStorageConnector() if CASE.get("storage_connector_test") else None
    agent_trace_store = (
        ConnectorPersistence(agent_trace_connector, wal_mode="Memory")
        if agent_trace_connector is not None
        else SQLiteLogger(db_path=":memory:") if CASE["kind"] == "agent_trace_context" else None
    )
    agent_checkpoint_store = SQLiteLogger(db_path=":memory:") if CASE["kind"] in ("agent_checkpoint", "agent_checkpoint_stream") or CASE.get("agent_checkpoint_reconcile") else None
    durable_memory_root = tempfile.TemporaryDirectory(prefix="ish-conformance-memory-db-") if CASE.get("durable_memory") else None
    durable_memory_persistence = SQLiteLogger(
        db_path=os.path.join(durable_memory_root.name, "memory.sqlite3")
    ) if durable_memory_root is not None else None
    portable_memory = MemoryStore(
        scope="team",
        persistence=durable_memory_persistence,
        namespace="conformance-memory-user-a" if durable_memory_persistence else None,
    ) if CASE.get("memory_store") else None
    attached_object_table = NativeObjectTable() if CASE["kind"] in ("object_table_handle_resolution", "object_table_binary_reference_resolution") else None
    if attached_object_table is not None:
        payload = CASE.get("object_table_payload_bytes")
        object_reference = attached_object_table.store(bytes(payload) if payload is not None else CASE["object_table_payload"].encode("utf-8"))
        if object_reference != CASE["object_table_reference"]:
            raise AssertionError(f"object table reference mismatch: {object_reference!r}")
    attached_blob_table = BlobTable(storage_dir=CASE["storage_path"]) if CASE["kind"] == "blob_table_reference_resolution" else None
    if attached_blob_table is not None:
        payload = CASE.get("blob_payload_bytes")
        blob_reference = attached_blob_table.store(bytes(payload) if payload is not None else CASE["blob_payload"])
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
    provider_models = {
        "openai_chat": OpenAICompatibleModel,
        "openai_responses": OpenAIResponsesModel,
        "anthropic": AnthropicModel,
        "gemini": GeminiModel,
    }
    provider_model = provider_models.get(CASE.get("provider", "openai_chat"))
    if provider_model is None and CASE["kind"] == "model_decisions_api":
        # Decisions API calls bypass the agent model adapter; keep a valid
        # placeholder for the runner's shared Agent setup.
        provider_model = OpenAICompatibleModel
    if provider_model is None:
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
    async_fleet = AsyncDelegationFleet(subagents=[ConformanceWorker()]) if CASE["kind"] == "async_delegation" else None
    skill_catalog = SkillCatalog() if CASE["kind"] in ("skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation") else None
    skill_tools = []
    skill_bound_tools = []
    echo.raw_handles = CASE["kind"] == "source_register_resolution"
    if CASE["kind"] != "source_register_resolution":
        echo.parameters_schema["properties"].pop("worker_id", None)
    else:
        echo.parameters_schema["properties"]["worker_id"] = {"type": "integer"}
    if skill_catalog is not None:
        if CASE["kind"] == "skill_bundle_tool_activation":
            @tool(name="review_document", description="Review a case document.")
            async def review_document(case_id: str) -> str:
                TOOL_ARGUMENTS.append(case_id)
                return "bundle-tool-result"

            skill_catalog.register(Skill(
                name="incident-review",
                description="Review incident evidence",
                instructions="Use the timestamped source notes.",
            ))
            skill_bound_tools.append(skill_catalog.bind_tool(review_document, "incident-review"))
        else:
            skill_catalog.register("incident-review", "Use the timestamped source notes.", description="Review incident evidence")
        if CASE["kind"] == "skill_tool_roundtrip":
            skill_reference_tmp = tempfile.TemporaryDirectory(prefix="ish-conformance-agent-skill-")
            skill_root = skill_reference_tmp.name
            skill_dir = os.path.join(skill_root, "field-guide")
            references_dir = os.path.join(skill_dir, "references")
            os.makedirs(references_dir)
            with open(os.path.join(skill_dir, "SKILL.md"), "w", encoding="utf-8") as handle:
                handle.write("---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n")
            with open(os.path.join(references_dir, "trace.md"), "w", encoding="utf-8") as handle:
                handle.write("trace-id: span-7\n")
            skill_catalog.add_search_path(skill_root)
    base_tools = list(skill_bound_tools)
    if CASE["kind"] == "speculative_prefetch":
        def read_metrics():
            TOOL_ARGUMENTS.append("read_metrics")
            return "CPU: 42%"
        def write_metrics():
            TOOL_ARGUMENTS.append("write_metrics")
            return "written"
        base_tools = [
            Tool(read_metrics, name="read_metrics", description="Read system metrics", read_only=True),
            Tool(write_metrics, name="write_metrics", description="Write system metrics", read_only=False),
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
            cascade_class = provider_models[provider["provider"]]
            provider_options = {key: value for key, value in provider.items()
                                if key not in ("provider", "model", "retry_attempts")}
            cascade_providers.append(cascade_class(
                model=provider["model"],
                base_url=os.environ["ISH_CONFORMANCE_MOCK_URL"],
                api_key="conformance-test-key",
                retry_attempts=provider["retry_attempts"],
                **provider_options,
            ))
        configured_model = ModelCascade(cascade_providers)
    else:
        configured_model = provider_model(**model_args)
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
            Agent(model=configured_model, tools=duplicate_tools)
        except ValueError as error:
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
    planning_interceptor = PlanningInterceptor() if CASE["kind"] == "plan_agent_tool" else None
    def literal_sanitizer_policy(request):
        if request.get("action") == "sanitize":
            return {"allowed": True, "sanitized_payload": request.get("payload", "").replace("password=hunter2", "password=[REDACTED_PASSWORD]")}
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

    agent = Agent(
        name=CASE.get("agent_name", "agent"),
        model=configured_model,
        speculative_draft_model=(OpenAICompatibleModel(
            model="draft-model", base_url=os.environ["ISH_CONFORMANCE_MOCK_URL"],
            api_key="conformance-test-key", retry_attempts=0, temperature=0.0,
        ) if CASE["kind"] == "speculative_prefetch" else None),
        speculative_gate="read_only",
        instructions=None if CASE.get("omit_system_prompt") else "Follow the user instruction exactly.",
        tools=base_tools + (async_fleet.get_tools() if async_fleet else []),
        skills=skill_catalog if skill_catalog is not None else None,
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
        persistence=agent_trace_store or agent_checkpoint_store,
        memory=portable_memory,
        object_table=attached_object_table,
        blob_table=attached_blob_table,
        data_plane_policy=(DataPlanePolicy(policy_engine=literal_sanitizer_policy) if CASE["kind"] == "literal_argument_sanitization" else attached_data_policy),
        sanitize_literal_arguments=CASE.get("sanitize_literal_arguments", False),
        known_secrets=CASE.get("known_secrets"),
        secret_masker=attached_secret_masker,
        sovereign=CASE.get("sovereign"),
        planner=planning_interceptor if planning_interceptor is not None else False,
        max_depth=CASE.get("max_depth", 3),
        pass_by_reference=CASE.get("pass_by_reference", False),
        max_turns=CASE.get("max_turns"),
        timeout=CASE.get("timeout"),
        context_window_tokens=CASE.get("context_window_tokens"),
        max_unfolded_calls=CASE.get("max_unfolded_calls", 32),
        auto_virtualize=CASE.get("auto_virtualize", False),
        virtualize_threshold=CASE.get("virtualize_threshold", 600),
        context_offload=(
            ContextOffloadInterceptor(**CASE["context_offload"])
            if CASE.get("context_offload") else None
        ),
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
        native_lifecycle=lifecycle if CASE["kind"] in ("model_lifecycle", "tool_lifecycle", "before_model_failure", "provider_failure") else None,
    )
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
                "headers": interceptor.headers,
            }
            from ish.primitives.types import EntityType, LifecycleContext

            def lifecycle_context(raw):
                values = dict(raw)
                values["entity_type"] = EntityType(values["entity_type"])
                return LifecycleContext(**values)

            standard = OTelInterceptor(
                service_name="conformance-otel",
                trace_export_data="full",
                export_to_memory=True,
            )
            genai = OTelGenAIInterceptor(
                service_name="conformance-otel",
                trace_export_data="full",
                export_to_memory=True,
            )
            first_context = lifecycle_context(CASE["otel_lifecycle_contexts"][0]["context"])
            await standard.before(first_context)
            await standard.on_stream_chunk(first_context, "ignored-stream-chunk")
            await genai.before(first_context)
            await genai.on_stream_chunk(first_context, "ignored-stream-chunk")
            for entry in CASE["otel_lifecycle_contexts"]:
                context = lifecycle_context(entry["context"])
                if entry["event"] in ("after_model", "after_tool"):
                    await standard.after(context)
                    await genai.after(context)
                else:
                    await standard.on_error(context)
                    await genai.on_error(context)
            otel_lifecycle_spans = {
                "standard": standard.exported_spans,
                "genai": genai.exported_spans,
            }
            networked = OTelInterceptor(
                endpoint=os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/traces",
                service_name="conformance-otel-network",
                headers={"x-conformance-export": "kept"},
            )
            await networked.after(first_context)
            import urllib.request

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
                context = lifecycle_context(entry["context"])
                if entry["event"] in ("after_model", "after_tool"):
                    await metrics.after(context)
                else:
                    await metrics.on_error(context)
            otel_metrics_snapshot = metrics.metrics
            direct_metrics = Metrics()
            direct_metrics.record_call("model", 125.0)
            direct_metrics.record_call("tool", 21.0)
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
            response = DecisionsClient(provider=payload["provider"], model=payload["model"],
                base_url=payload["base_url"], api_key=payload["api_key"]).decide(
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
            stream_events = [event async for event in agent.stream(
                CASE.get("user_prompt", "Return the expected response."),
                existing_history=history,
                **agent_stream_options,
            )]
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
            first_run = await agent.run(CASE.get("user_prompt", "Write the shared value."), existing_history=history)
            second_run = await agent.run(CASE.get("second_prompt", "Read the shared value."), existing_history=history)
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
                await agent.run(
                    CASE.get("user_prompt", "Return the expected response."),
                    existing_history=history,
                    checkpoint_run_id=run_id,
                    execution_fingerprint=fingerprint,
                )
                checkpoint_provider_error = "provider failure was expected"
            except Exception as exc:
                checkpoint_provider_error = str(exc)
            checkpoint_store = RunnerCheckpointStore(agent_checkpoint_store)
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
                first_events = [event async for event in agent.stream(
                    prompt, existing_history=history,
                    checkpoint_run_id=run_id, execution_fingerprint=fingerprint,
                )]
                resumed_events = [event async for event in agent.stream(
                    prompt, existing_history=history,
                    checkpoint_run_id=run_id, resume_checkpoint=True,
                    execution_fingerprint=fingerprint,
                )]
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
                first_run = await agent.run(
                    prompt, existing_history=history,
                    checkpoint_run_id=run_id, execution_fingerprint=fingerprint,
                )
                result = await agent.run(
                    prompt, existing_history=history,
                    checkpoint_run_id=run_id, resume_checkpoint=True,
                    execution_fingerprint=fingerprint,
                )
                content = result.content
                tool_calls = result.tool_calls_count
                first_result = first_run.content
                checkpoint_content = result.content
            checkpoint_store = RunnerCheckpointStore(agent_checkpoint_store)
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
            agent_run_options = {}
            agent_run_options.update(CASE.get("agent_options", {}))
            if CASE["kind"] == "agent_trace_context":
                agent_run_options["trace_context"] = CASE["trace_context"]
            result = await agent.run(
                CASE.get("user_prompt", "Return the expected response."),
                existing_history=history,
                **agent_run_options,
            )
            content = result.content
            tool_calls = result.tool_calls_count
            if CASE["kind"] == "agent_trace_context":
                trace_id = CASE["trace_context"]["traceparent"].split("-")[1]
                spans = await agent_trace_store.list_spans(trace_id)
                roots = [span for span in spans if span["entity_type"] == "agent_run"]
                trace_context_results = {
                    "trace_id": trace_id,
                    "root_parent_span_id": roots[0].get("parent_span_id") if roots else None,
                    "root_span_count": len(roots),
                    "model_span_count": sum(span["entity_type"] == "model" for span in spans),
                }
                session_id = CASE.get("agent_options", {}).get("session_id")
                if session_id:
                    session_messages = await agent_trace_store.get_session_history(session_id)
                    trace_context_results.update({
                        "session_message_roles": [message.role for message in session_messages],
                        "session_user_content": next((message.content for message in session_messages if message.role == "user"), None),
                        "session_assistant_content": next((message.content for message in session_messages if message.role == "assistant"), None),
                    })
                if CASE.get("storage_connector_test"):
                    await agent_trace_store.save_snapshot("connector-cas", {"value": 1}, updated_at=1)
                    approval_claimed = await agent_trace_store.claim_approval_resume(
                        "connector-cas", 1, "connector-owner"
                    )
                    first_claim = await agent_trace_store.save_snapshot_claimed(
                        "connector-cas", 1, "connector-owner", snapshot_data={"value": 2}, updated_at=2
                    )
                    stale_claim = await agent_trace_store.save_snapshot_claimed(
                        "connector-cas", 1, "stale-owner", snapshot_data={"value": 3}, updated_at=3
                    )
                    approval_duplicate = await agent_trace_store.claim_approval_resume(
                        "connector-cas", 2, "approval-duplicate"
                    )
                    approval_finished = await agent_trace_store.finish_approval_resume(
                        "connector-cas", "connector-owner", "completed"
                    )
                    storage_connector_results = {
                        "trace_count": len(agent_trace_store.traces),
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
                            agent_trace_store._native.get_runner_checkpoint_json(checkpoint_run_id)
                        except Exception:
                            checkpoint_digest_rejected = True
                    await agent_trace_store.close()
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
                entry = next((item for item in shared_context.list_entries() if item["key"] == "echo"), None)
                context_result_publication = {
                    "value": shared_context.get("echo"),
                    "author": entry["author"] if entry is not None else None,
                }
        failed = False
    except Exception as error:
        content = None
        tool_calls = 0
        failed = True
        error_message = str(error)
    else:
        error_message = None
    if CASE.get("agent_checkpoint_reconcile") and checkpoint_provider_error:
        failed = checkpoint_provider_error != "provider failure was expected"
        error_message = checkpoint_provider_error
    async_delegation_results = None
    if async_fleet is not None and not failed:
        invalid_named_worker = type("BlankNamedWorker", (), {"name": " ", "run": lambda self, prompt: prompt})()
        try:
            async_fleet.register_subagent(invalid_named_worker)
            invalid_name_rejected = False
        except (TypeError, ValueError):
            invalid_name_rejected = True
        jobs = []
        for _ in range(100):
            jobs = json.loads(async_fleet._native.list_json())
            if jobs and jobs[0]["status"] != "running":
                break
            await asyncio.sleep(0.01)
        async_delegation_results = {
            "tool_names": [item.name for item in async_fleet.get_tools()],
            "status": jobs[0]["status"] if jobs else None,
            "result": jobs[0].get("result") if jobs else None,
            "invalid_name_rejected": invalid_name_rejected,
        }
        store_fd, store_path = tempfile.mkstemp(prefix="ish-conformance-job-store-", suffix=".sqlite")
        os.close(store_fd)
        store = AsyncJobStore(store_path)
        created = store.launch("store-worker", "initial")
        job_id = created["job_id"]
        listed = any(job.get("job_id") == job_id for job in store.list())
        updated = store.update(job_id, "updated")
        launch_get_list_update = store.get(job_id)["prompt"].endswith("[Updated Guidance]: updated") and listed and updated["prompt"].endswith("[Updated Guidance]: updated")
        first_claim = store.claim("worker-a")
        claim_default = bool(first_claim and first_claim["claim"]["worker_id"] == "worker-a")
        first_token = first_claim["claim"]["token"]
        renewed = store.renew(job_id, "worker-a", first_token)
        renew_default = renewed["claim"]["worker_id"] == "worker-a"
        store.release(job_id, "worker-a", first_token)
        second_claim = store.claim("worker-b")
        release_reclaim = bool(second_claim and second_claim["claim"]["worker_id"] == "worker-b")
        second_token = second_claim["claim"]["token"]
        try:
            store.complete_claimed(job_id, "worker-a", first_token, "stale")
            stale_claim_rejected = False
        except RuntimeError:
            stale_claim_rejected = True
        completed = store.complete_claimed(job_id, "worker-b", second_token, "done")
        unclaimed_completed = store.complete(store.launch("store-worker", "complete")["job_id"], "plain done")
        unclaimed_failed = store.fail(store.launch("store-worker", "fail")["job_id"], "plain failure")
        unclaimed_cancelled = store.cancel(store.launch("store-worker", "cancel")["job_id"])
        callback_handle = abi_invoke("async_jobs.create", {})["handle"]
        callback_job = abi_invoke("async_jobs.launch", {"handle": callback_handle, "subagent_name": "worker", "prompt": "callback-result"})["job"]
        callback_job_id = callback_job["job_id"]
        callback_transition = abi_invoke("async_jobs.callback_result", {"handle": callback_handle, "job_id": callback_job_id, "result": "callback done"})
        callback_duplicate = abi_invoke("async_jobs.callback_result", {"handle": callback_handle, "job_id": callback_job_id, "result": "late"})
        callback_cancel_job = abi_invoke("async_jobs.launch", {"handle": callback_handle, "subagent_name": "worker", "prompt": "callback-cancel"})["job"]
        callback_cancel = abi_invoke("async_jobs.callback_result", {"handle": callback_handle, "job_id": callback_cancel_job["job_id"], "cancelled": True})
        abi_invoke("handle.close", {"handle": callback_handle})
        update_claim_job = store.launch("store-worker", "claimed update")
        update_claim = store.claim("worker-update")
        update_claim_token = update_claim["claim"]["token"]
        claimed_update = store.update_claimed(update_claim_job["job_id"], "worker-update", update_claim_token, "more guidance")
        claimed_prompt_update = claimed_update["prompt"].endswith("[Updated Guidance]: more guidance")
        store.cancel(update_claim_job["job_id"])
        failure_job = store.launch("store-worker", "claimed fail")
        failure_claim = store.claim("worker-fail")
        claimed_failure = store.fail_claimed(failure_job["job_id"], "worker-fail", failure_claim["claim"]["token"], "claimed failure")
        cancel_job = store.launch("store-worker", "claimed cancel")
        cancel_claim = store.claim("worker-cancel")
        claimed_cancellation = store.cancel_claimed(cancel_job["job_id"], "worker-cancel", cancel_claim["claim"]["token"])
        interrupted_job = store.launch("store-worker", "recover me")
        interrupted_id = interrupted_job["job_id"]
        store.close()
        store = None
        reopened_store = AsyncJobStore(store_path)
        interrupted = reopened_store.get(interrupted_id)
        store_close_interrupts_job = interrupted is not None and interrupted["status"] == "interrupted"
        invalid_reconciliation_rejected = False
        try:
            reopened_store.reconcile(interrupted_id, "invalid", "test")
        except (RuntimeError, ValueError, TypeError):
            invalid_reconciliation_rejected = True
        reconciled = reopened_store.reconcile(interrupted_id, "completed", "operator verified")
        reconciliation_completes_interrupted_job = reconciled["status"] == "completed" and reconciled.get("result") == "operator verified"
        async_delegation_results["store_contract"] = {
            "launch_get_list_update": launch_get_list_update,
            "claim_default": claim_default,
            "renew_default": renew_default,
            "release_reclaim": release_reclaim,
            "stale_claim_rejected": stale_claim_rejected,
            "claimed_completion": completed["status"] == "completed" and completed["result"] == "done",
            "unclaimed_completion": unclaimed_completed["status"] == "completed" and unclaimed_completed["result"] == "plain done",
            "unclaimed_failure": unclaimed_failed["status"] == "failed" and unclaimed_failed["error"] == "plain failure",
            "unclaimed_cancellation": unclaimed_cancelled["status"] == "cancelled",
            "callback_result_completion": callback_transition["updated"] is True and callback_transition["status"] == "completed" and callback_transition["job"]["result"] == "callback done",
            "callback_result_duplicate_ignored": callback_duplicate["updated"] is False and callback_duplicate["job"]["result"] == "callback done",
            "callback_result_cancellation": callback_cancel["updated"] is True and callback_cancel["status"] == "cancelled",
            "claimed_prompt_update": claimed_prompt_update,
            "claimed_failure": claimed_failure["status"] == "failed" and claimed_failure["error"] == "claimed failure",
            "claimed_cancellation": claimed_cancellation["status"] == "cancelled",
            "store_close_interrupts_job": store_close_interrupts_job,
            "reconciliation_completes_interrupted_job": reconciliation_completes_interrupted_job,
            "invalid_reconciliation_rejected": invalid_reconciliation_rejected,
        }
        reopened_store.close()
        os.remove(store_path)
    state = None
    durable_state_results = None
    host_context_results = None
    if CASE.get("context_state"):
        context = Context()
        revision = context.set("conformance", CASE["context_value"])
        state = {
            "revision": revision,
            "value": context.get("conformance"),
            "existed": context.has("conformance"),
            "deleted": context.delete("conformance"),
            "exists_after_delete": context.has("conformance"),
        }
        if CASE.get("durable_state"):
            durable_context_root = tempfile.TemporaryDirectory(prefix="ish-conformance-context-db-")
            durable_context_persistence = SQLiteLogger(
                db_path=os.path.join(durable_context_root.name, "context.sqlite3")
            )
            first = Context(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            second = Context(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            first.set("profile", {"scope": "user", "theme": "dark"}, author="conformance")
            second.set("locale", "en-US", author="conformance")
            reopened = Context(persistence=durable_context_persistence, namespace="conformance-context-user-a")
            isolated = Context(persistence=durable_context_persistence, namespace="conformance-context-user-b")
            durable_state_results = {
                "context_reopened_value": reopened.get("profile"),
                "context_namespace_isolated": not isolated.has("profile"),
                "context_multi_handle_shared_entries": first.get("profile") == {"scope": "user", "theme": "dark"}
                    and first.get("locale") == "en-US" and second.get("profile") == {"scope": "user", "theme": "dark"},
            }
            durable_context_persistence.close()
            durable_context_root.cleanup()
    if CASE["kind"] == "host_context_non_json_value":
        class HostOnlyValue:
            def __str__(self):
                return "host-value-preview"

        context = Context()
        value = HostOnlyValue()
        revision = context.set_host_value("opaque", value)
        null_value_revision = context.set_host_value("null-value", None)
        null_value_present = context.has("null-value")
        null_value_deleted = context.delete("null-value")
        host_context_results = {
            "revision": revision,
            "identity_preserved": context.get_host_value("opaque") is value,
            "has_after_set": context.has("opaque"),
            "prompt_contains_preview": "host-value-preview" in context.get_system_prompt_block(),
            "deleted": context.delete("opaque"),
            "absent_after_delete": not context.has("opaque"),
            "null_value_revision": null_value_revision,
            "null_value_present": null_value_present,
            "null_value_deleted": null_value_deleted,
            "null_value_absent_after_delete": not context.has("null-value"),
        }
    document_results = None
    if CASE.get("context_document"):
        document_context = Context(initial_data={
            "manual": "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n",
        }, storage_dir=os.environ["ISH_CONFORMANCE_STORAGE_DIR"])
        document_source = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n"
        document_index = DocumentIndex(document_source)
        document_results = {
            "search": document_context.document_search("manual", "quartz rotating cipher", limit=2),
            "read": document_context.document_read("manual", start_line=4, end_line=4),
            "sections": document_context.section("manual"),
            "section": document_context.section("manual", heading="Ledger Manual"),
            "index_inspect": document_index.inspect(),
            "index_search": document_index.search("rotating cipher", limit=2),
            "index_compare": document_index.compare([("Quartz", "quartz"), ("Aster", "aster")], limit_each=1),
            "index_full_read": document_index.read(full=True),
            "index_stats": document_index.stats(),
        }
        default_document_search = document_context.document_search("manual", "quartz rotating cipher")
        explicit_default_document_search = document_context.document_search("manual", "quartz rotating cipher", limit=6)
        default_document_read = document_context.document_read("manual")
        explicit_default_document_read = document_context.document_read(
            "manual", start_line=1, end_line=None, path=None, full=False
        )
        compare_queries = [("Quartz", "quartz"), ("Aster", "aster")]
        default_document_compare = document_context.document_compare("manual", compare_queries)
        explicit_default_document_compare = document_context.document_compare("manual", compare_queries, limit_each=1)
        default_grep = document_context.grep("manual", "quartz|Aster")
        explicit_default_grep = document_context.grep("manual", "quartz|Aster", context_lines=2, max_matches=20)
        default_index_search = document_index.search("rotating cipher")
        explicit_default_index_search = document_index.search("rotating cipher", limit=6)
        default_index_compare = document_index.compare(compare_queries)
        explicit_default_index_compare = document_index.compare(compare_queries, limit_each=1)
        default_index_read = document_index.read()
        explicit_default_index_read = document_index.read(start_line=1, end_line=None, path=None, full=False)
        document_context.set("default-lines", "alpha\nbeta\n")
        default_replace_revision = document_context.replace_lines("default-lines", 2, 2, "BETA")
        document_context.set("default-json", {"service": {"name": "before"}})
        default_patch_revision = document_context.patch("default-json", "service.name", "after")
        document_context.set("explicit-default-json", {"service": {"name": "before"}})
        explicit_default_patch_revision = document_context.patch(
            "explicit-default-json", "service.name", "after", author="system", expected_rev=None
        )
        default_sections = document_context.section("manual")
        explicit_default_sections = document_context.section("manual", heading=None, max_depth=None, index=None)
        document_context.set("json-config", {"service": {"name": "ledger", "port": 8123}})
        document_results.update({
            "lines": document_context.read_lines("manual", 3, 4),
            "bytes": document_context.read_bytes("manual", 0, 18),
            "formatted_slice": document_context.read_formatted("manual", 3, 4),
            "formatted_search": document_context.search_formatted("manual", "Aster", max_matches=1),
            "grep": document_context.grep("manual", "quartz|Aster", context_lines=0, max_matches=1),
            "list_formatted": document_context.list_formatted(),
            "project": document_context.project("json-config", "service.name"),
        })
        patch_revision = document_context.patch("json-config", "service.name", "catalog", expected_rev=1)
        document_context.set("editable", "alpha\nbeta\n")
        append_revision = document_context.append("editable", "gamma\n", author="auditor", expected_rev=1)
        replace_revision = document_context.replace_lines("editable", 2, 2, "BETA", author="auditor", expected_rev=2)
        document_context.write_file("notes.txt", "shared storage note\n")
        context_tools = document_context.get_tools(agent_name="conformance")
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
            "edited_text": document_context.get("editable"),
            "storage_file_content": document_context.read_file("notes.txt"),
            "context_tool_names": [item.name for item in context_tools],
            "blackboard_read": blackboard_read,
            "revision_conflict_detected": conflict_detected,
            "default_overloads_match_explicit": {
                "document_search": default_document_search == explicit_default_document_search,
                "document_read": default_document_read == explicit_default_document_read,
                "document_compare": default_document_compare == explicit_default_document_compare,
                "grep": default_grep == explicit_default_grep,
                "document_index_search": default_index_search == explicit_default_index_search,
                "document_index_compare": default_index_compare == explicit_default_index_compare,
                "document_index_read": default_index_read == explicit_default_index_read,
                "replace_lines": default_replace_revision == 2 and document_context.get("default-lines") == "alpha\nBETA",
                "patch": default_patch_revision == explicit_default_patch_revision == 2
                and document_context.get("default-json") == document_context.get("explicit-default-json"),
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
            "read_lines": error_text(lambda: document_context.read_lines("manual", -1, 1)),
            "read_bytes": error_text(lambda: document_context.read_bytes("manual", 0, -1)),
            "grep": error_text(lambda: document_context.grep("manual", "quartz", context_lines=-1)),
            "search_formatted": error_text(lambda: document_context.search_formatted("manual", "quartz", max_matches=-1)),
            "document_search": error_text(lambda: document_context.document_search("manual", "quartz", limit=-1)),
            "document_compare": error_text(lambda: document_context.document_compare("manual", compare_queries, limit_each=-1)),
            "document_read": error_text(lambda: document_context.document_read("manual", start_line=-1)),
            "section": error_text(lambda: document_context.section("manual", "Ledger Manual", max_depth=-1)),
        }
        document_results["list_formatted"] = document_context.list_formatted()
        document_index.close()
        try:
            document_index.close()
            close_idempotent = True
        except Exception:
            close_idempotent = False
        document_results["index_close_idempotent"] = close_idempotent
        document_results["index_post_close_rejected"] = error_text(lambda: document_index.search("quartz")) is not None
    sandbox_web_results = None
    if CASE.get("sandbox_web"):
        sandbox = LocalSandbox(".")
        sandbox_web_results = {
            "filesystem_tool_names": [item.name for item in filesystem_tools(sandbox)],
            "web_tool_names": ["fetch_page"],
            "file_url_error": await fetch_page("file:///tmp/blocked", max_chars=64),
        }
        wasi_result = run_wasi_module(bytes.fromhex("0061736d0100000001040160000003020100070a01065f737461727400000a040102000b"))
        sandbox_web_results["wasi_execution"] = {
            "exit_code_zero": wasi_result["exit_code"] == 0,
            "timed_out_false": wasi_result["timed_out"] is False,
            "output_truncated_false": wasi_result["output_truncated"] is False,
            "stdout_bytes": len(wasi_result["stdout"]),
            "stderr_bytes": len(wasi_result["stderr"]),
        }
        network_policy = NetworkPolicy(["*.example.com"], "deny")
        default_allow_network_policy = NetworkPolicy([], "allow")
        sandbox_web_results["network_domain_checks"] = {
            "allowed_subdomain": network_policy.is_allowed("https://api.example.com/v1"),
            "blocked_domain": network_policy.is_allowed("https://blocked.test/v1"),
            "default_allow": default_allow_network_policy.is_allowed("https://any.test/v1"),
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
            delete_tool = next(item for item in filesystem_tools(boundary_sandbox) if item.name == "delete")
            tool_default_delete_output = await delete_tool(path="tool-default-delete")
            try:
                await boundary_sandbox.read_file("bounds.txt", limit=-1)
                negative_read_limit_rejected = False
            except Exception:
                negative_read_limit_rejected = True
            timeout_zero_output = await boundary_sandbox.execute("true", timeout=0)
            try:
                ProcessSandbox(root_dir=root, max_cpu_seconds=-1)
                invalid_process_option_rejected = False
            except ValueError:
                invalid_process_option_rejected = True
            sandbox_web_results["filesystem_boundaries"] = {
                "zero_limit_empty": zero_limit_output == "(empty file)",
                "read_offset_only_uses_default_limit": "second" in offset_only_output and "first" not in offset_only_output,
                "read_limit_only_uses_default_offset": "first" in limit_only_output and "second" not in limit_only_output,
                "default_delete_is_nonrecursive": nonrecursive_delete_output.startswith("Error deleting"),
                "explicit_recursive_delete_succeeds": recursive_delete_output.startswith("Successfully deleted"),
                "filesystem_tool_recursive_default_succeeds": tool_default_delete_output.startswith("Successfully deleted"),
                "negative_read_limit_rejected": negative_read_limit_rejected,
                "zero_timeout_rejected": "timeout must be greater than zero" in timeout_zero_output.lower(),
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
            output = await kernel_sandbox.execute("printf 'kernel-parity-ok'", timeout=5)
            backend = kernel_sandbox.isolation_backend
            safe_outcome = (
                output == "Error: Kernel isolation is unavailable; refusing to run unrestricted."
                if backend is None
                else "kernel-parity-ok" in output and "timed out" not in output.lower()
            )
            if not safe_outcome:
                raise AssertionError(f"kernel isolation did not execute or fail closed: {output!r}")
            sandbox_kernel_isolation_results = {"safe_outcome_verified": True}
    protocol_results = None
    if CASE.get("protocol_adapters"):
        async def increment(value: int) -> str:
            return f"incremented:{value + 1}"
        mcp = MCPServer(tools=[Tool(increment, name="increment", description="Increment a value")], name="conformance", version="1.0.0")
        tool_list = await mcp.handle_request({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        tool_call = await mcp.handle_request({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "increment", "arguments": {"value": 4}}})
        tool_error = abi_invoke("mcp.server.complete_tool", {
            "id": 3,
            "tool_error": {"kind": "execution", "message": "fixture failed"},
            "modern": True,
            "server_name": "conformance",
            "server_version": "1.0.0",
        })
        router = A2ARouter()
        router.register_endpoint("worker", lambda message: f"received: {message.payload['task']}")
        a2a_answer = await router.request("client", "worker", "delegate", {"task": "review"})
        try:
            await router.request("client", "missing", "delegate", {"task": "review"})
            a2a_unknown_recipient_rejected = False
        except KeyError:
            a2a_unknown_recipient_rejected = len(router.get_history()) == 1
        limited_router = A2ARouter(max_messages=1)
        limited_router.register_endpoint("worker", lambda message: "accepted")
        await limited_router.request("client", "worker", "delegate", {"task": "first"})
        await limited_router.request("client", "worker", "delegate", {"task": "second"})
        limited_history = limited_router.get_history()
        a2a_single_capacity_override_enforced = len(limited_history) == 1 and limited_history[0].payload["task"] == "second"
        class ProtocolAgent:
            async def run(self, prompt: str):
                return SimpleNamespace(content=f"handled: {prompt}")
        acp = ACPServer(ProtocolAgent())
        await acp.handle_message('{"jsonrpc":"2.0","id":3,"method":"initialize"}')
        created = await acp.handle_message('{"jsonrpc":"2.0","id":4,"method":"session/create"}')
        session_id = created["result"]["sessionId"]
        prompted = await acp.handle_message(json.dumps({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":session_id,"prompt":"check build"}}))
        stream = AGUIStream()
        await stream.emit("thought", "Analyzing")
        await stream.emit("token", "ok")
        await stream.close()
        protocol_results = {
            "mcp_tool_names": [item["name"] for item in tool_list["result"]["tools"]],
            "mcp_tool_result": tool_call["result"]["content"][0]["text"],
            "mcp_tool_error": tool_error["result"]["content"][0]["text"],
            "a2a_answer": a2a_answer,
            "a2a_history_count": len(router.get_history()),
            "a2a_unknown_recipient_rejected": a2a_unknown_recipient_rejected,
            "a2a_single_capacity_override_enforced": a2a_single_capacity_override_enforced,
            "acp_answer": prompted["result"]["response"],
            "acp_status": acp.session_status(session_id),
            "agui_events": [[event.event_type, event.data] async for event in stream.events()],
        }
        from ish.integrations.protocols.mcp import MCPPromptDefinition, MCPResourceDefinition
        callback_validation_calls = set()

        def invalid_resource_result(uri: str):
            callback_validation_calls.add("resource")
            return {"contents": [{"uri": uri, "text": "invalid", "blob": "aW52YWxpZA=="}]}

        def invalid_prompt_result():
            callback_validation_calls.add("prompt")
            return {"messages": [{"role": "system", "content": "invalid"}]}

        def invalid_completion_result(**_request):
            callback_validation_calls.add("completion")
            return {"completion": {"values": [1]}}

        validation_server = MCPServer(
            resources=[MCPResourceDefinition("conformance://invalid-result", "invalid", invalid_resource_result)],
            prompts=[MCPPromptDefinition("search", invalid_prompt_result, arguments=[{"name": "query"}])],
            completion_handler=invalid_completion_result,
            name="conformance",
            version="1.0.0",
        )
        resource_validation = await validation_server.handle_request({
            "jsonrpc": "2.0", "id": 6, "method": "resources/read", "params": {"uri": "conformance://invalid-result"},
        })
        prompt_validation = await validation_server.handle_request({
            "jsonrpc": "2.0", "id": 7, "method": "prompts/get", "params": {"name": "search", "arguments": {}},
        })
        completion_validation = await validation_server.handle_request({
            "jsonrpc": "2.0", "id": 8, "method": "completion/complete",
            "params": {"ref": {"type": "ref/prompt", "name": "search"}, "argument": {"name": "query", "value": "x"}},
        })

        def callback_error_summary(response):
            error = response["error"]
            return {"code": error["code"], "message": error["message"], "exceptional": False}

        protocol_results["callback_result_validation"] = {
            "resource": callback_error_summary(resource_validation),
            "prompt": callback_error_summary(prompt_validation),
            "completion": callback_error_summary(completion_validation),
            "callbacks_invoked": {
                "resource": "resource" in callback_validation_calls,
                "prompt": "prompt" in callback_validation_calls,
                "completion": "completion" in callback_validation_calls,
            },
        }
        transport_command = json.loads(os.environ["ISH_CONFORMANCE_MCP_SERVER_COMMAND"])
        transport_client = MCPClient(command=transport_command, timeout=5)
        await transport_client.start()
        generic_request = await transport_client.request("ping")
        transport_tools = await transport_client.list_tools()
        transport_result = await transport_client.call_tool("echo", {"value": 7})
        await transport_client.notify(
            "notifications/progress", {"token": "step-1"}
        )
        notification_marker = Path(os.environ["ISH_CONFORMANCE_MCP_NOTIFY_MARKER"])
        for _ in range(100):
            if notification_marker.exists():
                break
            await asyncio.sleep(0.01)
        notification = json.loads(notification_marker.read_text()) if notification_marker.exists() else None
        await transport_client.close()
        await transport_client.close()
        try:
            await transport_client.list_tools()
            closed_operation_rejected = False
        except RuntimeError:
            closed_operation_rejected = True
        protocol_results["mcp_transport"] = {
            "generic_request_pong": generic_request.get("pong") is True,
            "tool_names": [item.name for item in transport_tools],
            "tool_result": transport_result,
            "notification_received": notification,
            "closed_operation_rejected": closed_operation_rejected,
        }
        http_client = RemoteMCPClient(
            url=os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/mcp",
            headers={"X-ISH-Conformance": "mcp-http"},
            timeout=5,
        )
        await http_client.start()
        http_pong = await http_client.request("ping")
        http_tools = await http_client.list_tools()
        http_tool_result = await http_client.call_tool("echo", {"value": 9})
        await http_client.notify("notifications/progress", {"token": "http-step-1"})
        http_after_notify = await http_client.request("ping")
        await http_client.close()
        await http_client.close()
        try:
            await http_client.request("ping")
            http_closed_operation_rejected = False
        except RuntimeError:
            http_closed_operation_rejected = True
        protocol_results["mcp_http_transport"] = {
            "generic_request_pong": http_pong.get("pong") is True,
            "custom_header_forwarded": http_pong.get("customHeaderReceived") is True,
            "tool_names": [item.name for item in http_tools],
            "tool_result": http_tool_result,
            "notification_received": http_after_notify.get("notifications", [])[-1]
            if http_after_notify.get("notifications")
            else None,
            "closed_operation_rejected": http_closed_operation_rejected,
        }
    skill_results = None
    if CASE.get("skill_catalog"):
        skills = SkillRegistry()
        skills.register("incident-review", "Check the timeline and preserve supporting evidence.", description="Review incident evidence")
        skills.register("deployment", "Confirm rollback steps before deployment.", description="Deploy changes safely")
        catalog_prompt = skills.get_catalog_prompt(max_items=10)
        catalog_compact_prompt = skills.get_catalog_prompt(max_items=10, catalog_format="compact")
        try:
            skills.get_catalog_prompt(max_items=10, catalog_format="unsupported")
            invalid_catalog_format_rejected = False
        except (TypeError, ValueError, RuntimeError):
            invalid_catalog_format_rejected = True
        search_names = [skill.name for skill in skills.search("incident", limit=5)]
        activation = skills.activate_current("incident-review", max_active=1)
        second_activation = skills.activate_current("deployment", max_active=1)
        with tempfile.TemporaryDirectory(prefix="ish-conformance-skill-") as directory:
            skill_dir = os.path.join(directory, "field-guide")
            references_dir = os.path.join(skill_dir, "references")
            os.makedirs(references_dir)
            with open(os.path.join(skill_dir, "SKILL.md"), "w", encoding="utf-8") as handle:
                handle.write("---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n")
            with open(os.path.join(references_dir, "trace.md"), "w", encoding="utf-8") as handle:
                handle.write("trace-id: span-7\n")
            load_result = skills.add_search_path(directory)
            duplicate_load_result = skills.add_search_path(directory)
            reference_files = skills.list_files(skill_dir)
            reference_text = skills.read_reference(skill_dir, "field-guide", "references/trace.md")
            reference_markdown = skills.parse_markdown("---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n")
            reference_frontmatter, reference_body = reference_markdown["frontmatter"], reference_markdown["body"]
            skills.register("retire-me", "Temporary", "Remove this skill")
            removed = skills.remove("retire-me")
            removed_again = skills.remove("retire-me")
        skill_results = {
            "catalog_prompt": catalog_prompt,
            "catalog_compact_prompt": catalog_compact_prompt,
            "invalid_catalog_format_rejected": invalid_catalog_format_rejected,
            "search_names": search_names,
            "activation_content": activation.content,
            "second_activation_content": second_activation.content,
            "active_skills": skills.active_skills,
            "evicted": second_activation.evicted,
            "reference_files": reference_files,
            "reference_text": reference_text,
            "reference_frontmatter": reference_frontmatter,
            "reference_body": reference_body,
            "loaded_skills": load_result.loaded,
            "load_diagnostic_count": len(load_result.diagnostics),
            "duplicate_loaded_skills": duplicate_load_result.loaded,
            "removed": removed,
            "removed_again": removed_again,
            "removed_skill_is_missing": skills.get("retire-me") is None,
        }
    skill_limit_results = None
    if CASE.get("skill_catalog_limits"):
        skills = SkillCatalog()
        for index in range(41):
            name = f"limit-probe-{index:02d}"
            skills.register(name, f"Skill content {index}", description=f"Description {index}")
        default_search_names = [skill.name for skill in skills.search("limit-probe")]
        zero_search_names = [skill.name for skill in skills.search("limit-probe", limit=0)]
        try:
            skills.search("limit-probe", limit=-1)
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
    prompt_results = None
    if CASE.get("prompt_helpers"):
        prompt_results = {
            "assembled_prompt": assemble_system_prompt(
                "Base rules", [("researcher", "Find sources")], [("ticket", "T-42")], "Context tools available",
            ),
            "cacheable_block": mark_prompt_cacheable("stable instructions"),
        }
    data_plane_results = None
    portable_helper_results = None
    abi_validation_probe_results = None
    host_object_table_results = None
    security_results = None
    if CASE.get("security_policy"):
        default_permissions = PermissionsManager()
        permissions = PermissionsManager(
            rules=[PermissionRule(paths=["/safe/*"], operations=["read"], mode="allow")],
            default_mode="deny",
        )
        policy = DataPlanePolicy(
            rules=[RegisterAccessRule(agent_pattern="worker", source_tool_pattern="fetch",
                                      target_tool_pattern="summarize", mode="allow")],
            default_mode="deny", mask_secrets=True, mask_pii=True,
        )
        default_policy = DataPlanePolicy()
        sanitizer_context_was_null = False
        callback_payload_length = None
        def policy_callback(request):
            nonlocal sanitizer_context_was_null, callback_payload_length
            if request.get("action") == "sanitize":
                sanitizer_context_was_null = all(request.get(key) is None for key in ("calling_agent", "source_tool", "target_tool"))
                return {"allowed": True, "sanitized_payload": "sanitized"}
            current_payload_length = request.get("payload_length")
            if callback_payload_length is None:
                callback_payload_length = current_payload_length
            return {"allowed": current_payload_length == 6}
        callback_policy = DataPlanePolicy(policy_engine=policy_callback)
        permission_decision = permissions.explain("read", "/safe/config")
        masker = SecretMasker(session_id="session-a", tenant_id="tenant-a", default_ttl_secs=60)
        secret_reference = masker.register("secret-value", "conformance")
        security_results = {
            "permissions_default_allow": default_permissions.check("read", "/unmatched"),
            "permissions_explicit_allow": permissions.check("read", "/safe/config"),
            "permissions_default_deny": permissions.check("write", "/unmatched"),
            "permissions_explain_source": permission_decision["source"],
            "permissions_matched_pattern": permission_decision["matched_pattern"],
            "policy_explicit_allow": policy.check_access("worker", "fetch", target_tool="summarize"),
            "policy_default_deny": policy.check_access("worker", "other", target_tool="summarize"),
            "policy_omitted_default_allow": default_policy.check_access("worker", "source", target_tool="target"),
            "policy_callback_payload_allowed": callback_policy.check_access(
                "worker", "source", payload="é🙂", target_tool="target"
            ),
            "policy_callback_payload_denied": callback_policy.check_access(
                "worker", "source", payload="123", target_tool="target"
            ),
            "policy_callback_payload_length_utf8": callback_payload_length,
            "policy_callback_sanitized": callback_policy.sanitize("input"),
            "policy_callback_missing_context_is_null": sanitizer_context_was_null,
            "sanitized": policy.sanitize("password=hunter2 alice@example.com"),
            "masker_session_id": masker.session_id,
            "masker_tenant_id": masker.tenant_id,
            "masker_default_ttl_secs": masker.default_ttl_secs,
            "masker_token_present": masker.has_token(secret_reference),
            "masker_token_valid": masker.is_valid_token(secret_reference),
            "masker_resolved_secret": masker.resolve_secret_reference(secret_reference),
        }
    if CASE.get("data_plane_tables"):
        objects = NativeObjectTable()
        object_reference = objects.store(b"portable object payload")
        object_text = objects.get_str(object_reference)
        object_missing_is_null = objects.get("missing-object-reference") is None
        object_contains = objects.contains(object_reference)
        object_count_before_delete = objects.len()
        binary_object_reference = objects.store(b"\xff\x00")
        binary_object_is_not_text = objects.get_str(binary_object_reference) is None
        object_binary_deleted = objects.delete(binary_object_reference)
        object_count_after_delete = objects.len()
        objects.clear()
        object_count_after_clear = objects.len()
        with tempfile.TemporaryDirectory(prefix="ish-conformance-blob-") as directory:
            blobs = BlobTable(storage_dir=directory)
            blob_reference = blobs.store("portable blob payload", mime_type="text/plain", filename="conformance.txt")
            metadata = blobs.get_metadata(blob_reference)
            cache_before = blobs.cached_bytes
            default_mime_reference = blobs.store("default mime payload")
            default_mime_type = blobs.get_metadata(default_mime_reference)["mime_type"]
            blob_text = blobs.resolve(blob_reference).decode("utf-8")
            path_matches = str(blobs.get_path(blob_reference)) == metadata["path"] and os.path.isfile(metadata["path"])
            blob_contains = blobs.contains(blob_reference)
            blob_handle = BlobTable.is_blob_handle(blob_reference)
            blobs.clear()
            cached_after_clear = blobs.cached_bytes
            contains_after_clear = blobs.contains(blob_reference)
            override = BlobTable(storage_dir=os.path.join(directory, "zero-cache"), cache_capacity_bytes=0)
            uncached_reference = override.store("uncached blob", mime_type="text/plain")
            override_cached = override.cached_bytes
            override_capacity = override.cache_capacity_bytes
            override_text = override.get(uncached_reference).decode("utf-8")
            max_capacity_table = BlobTable(
                storage_dir=os.path.join(directory, "max-cache"),
                cache_capacity_bytes=9_007_199_254_740_991,
            )
            max_capacity = max_capacity_table.cache_capacity_bytes
            try:
                BlobTable(storage_dir=os.path.join(directory, "negative-cache"), cache_capacity_bytes=-1)
                rejects_negative_capacity = False
            except (ValueError, OverflowError):
                rejects_negative_capacity = True
            try:
                BlobTable(storage_dir=os.path.join(directory, "unsafe-cache"), cache_capacity_bytes=9_007_199_254_740_992)
                rejects_unsafe_capacity = False
            except (ValueError, OverflowError):
                rejects_unsafe_capacity = True
            scratchpad = SharedScratchpad("node-a")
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
                "blob_cache_capacity_bytes": blobs.cache_capacity_bytes,
                "blob_cached_bytes_before_clear": cache_before,
                "blob_path_matches_metadata": path_matches,
                "blob_contains": blob_contains,
                "blob_is_handle": blob_handle,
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
            [PermissionRule(paths=["secret/**"], operations=["read"], mode="deny")],
            default_mode="allow",
        )
        try:
            with tempfile.TemporaryDirectory(prefix="ish-conformance-env-") as environment_dir:
                source_path = os.path.join(environment_dir, "source.txt")
                Path(source_path).write_text("environment baseline", encoding="utf-8")
                fingerprint = capture_environment_fingerprint(environment_dir, max_files=1)
                empty_fingerprint = capture_environment_fingerprint(environment_dir, max_files=0)
                max_safe_fingerprint = capture_environment_fingerprint(
                    environment_dir, max_files=9_007_199_254_740_991,
                )
                unchanged_drift = verify_environment_integrity(fingerprint, environment_dir)
                Path(source_path).write_text("environment changed", encoding="utf-8")
                modified_drift = verify_environment_integrity(fingerprint, environment_dir)
                os.unlink(source_path)
                deleted_drift = verify_environment_integrity(fingerprint, environment_dir)
                try:
                    capture_environment_fingerprint(environment_dir, max_files=-1)
                    rejects_negative_max_files = False
                except (TypeError, ValueError):
                    rejects_negative_max_files = True
                try:
                    capture_environment_fingerprint(environment_dir, max_files=9_007_199_254_740_992)
                    rejects_unsafe_max_files = False
                except (TypeError, ValueError):
                    rejects_unsafe_max_files = True
            with tempfile.TemporaryDirectory(prefix="ish-conformance-offload-") as offload_dir:
                at_limit = ContextOffloader.offload("0123456789", max_bytes=10, directory=offload_dir)
                offloaded = ContextOffloader.offload(
                    "0123456789", max_bytes=4, directory=offload_dir,
                    entity_name="parity", span_id="probe", preview_chars=3,
                )
                artifact_path = offloaded.split("file://", 1)[1].split("]", 1)[0]
                artifact_matches = Path(artifact_path).read_text(encoding="utf-8") == "0123456789"
                preview_matches = "10 bytes offloaded" in offloaded and "Preview:\n012..." in offloaded
                try:
                    ContextOffloader.offload("x", max_bytes=-1, directory=offload_dir)
                    rejects_negative_offload_max_bytes = False
                except (TypeError, ValueError, RuntimeError):
                    rejects_negative_offload_max_bytes = True
                try:
                    ContextOffloader.offload("x", max_bytes=0, directory=offload_dir, preview_chars=-1)
                    rejects_negative_preview_chars = False
                except (TypeError, ValueError, RuntimeError):
                    rejects_negative_preview_chars = True
                try:
                    ContextOffloader.offload(3, directory=offload_dir)
                    invalid_output_error = None
                except Exception as error:
                    invalid_output_error = str(error)
            first_id = bm25.add_document("Aster deployment rollback", {"tag": "ops"})
            bm25.add_document("Beta incident")
            decision = permissions.explain_tool("read_file", "secret/api-key")
            try:
                abi_invoke("not.a.real.operation", {})
                abi_generic_unknown_error = None
            except ValueError as error:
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
                "bm25_tokens": BM25Index.tokenize("Aster BETA_2"),
                "bm25_doc_count": bm25.num_docs,
                "bm25_first_id": first_id,
                "bm25_search_ids": [hit[0] for hit in bm25.search("aster")],
                "bm25_search_metadata": bm25.search("aster")[0][2],
                "permission_file_tool_allowed": permissions.check_file_tool("read_file", "secret/api-key"),
                "permission_explanation": decision,
                "permission_write_tool_allowed": permissions.check_file_tool("write_file", "secret/config"),
                "permission_unknown_tool_allowed": permissions.check_file_tool("custom_tool", "secret/api-key"),
                "permission_unknown_tool_explanation": permissions.explain_tool("custom_tool", "secret/api-key"),
                "environment_max_files_one_count": len(fingerprint["file_hashes"]),
                "environment_max_files_zero_count": len(empty_fingerprint["file_hashes"]),
                "environment_max_files_safe_boundary_count": len(max_safe_fingerprint["file_hashes"]),
                "environment_unchanged_empty": unchanged_drift == {},
                "environment_detects_modification": "source.txt" in modified_drift and modified_drift["source.txt"]["current"] != fingerprint["file_hashes"]["source.txt"],
                "environment_detects_deletion": deleted_drift.get("source.txt", {}).get("current") == "DELETED",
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
            if CASE["id"] in {"workflow_spec_validation", "workflow_fanout_conditional_loop_and_replay"}:
                graph_logger = ConnectorPersistence(_ConformanceStorageConnector(), wal_mode="Memory")
                graph = (
                    DurableWorkflow(workflow_id="conformance-graph-run", entry="start", persistence=graph_logger)
                    .add_node("start", "noop")
                    .add_map_node("map", "map_item", "items", "mapped", max_concurrency=2)
                    .add_node("fork", "noop")
                    .add_node("branch_a", "branch_a")
                    .add_node("branch_b", "branch_b")
                    .add_join_node("join", "noop")
                    .add_node("draft", "draft", max_visits=2)
                    .add_node("verify", "noop")
                    .add_edge("start", "map").add_edge("map", "fork")
                    .add_parallel_edges("fork", "branch_a", "branch_b")
                    .add_edge("branch_a", "join").add_edge("branch_b", "join")
                    .add_edge("join", "draft").add_edge("draft", "verify")
                    .add_conditional_edges("verify", [{"when": {"all": [
                        {"op": "lt", "path": "score", "value": 0.8},
                        {"op": "gte", "path": "score", "value": 0.0},
                    ]}, "to": "draft"}], "END")
                    .set_reducer("ordered", "append").set_reducer("sum", "sum")
                    .max_steps(24)
                )
                graph_calls = []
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
                    graph_result = await graph.run(initial_graph_state, handler=graph_step)
                    calls_after_first = len(graph_calls)
                    replay_result = await graph.run(initial_graph_state, handler=graph_step)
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
                            approval_graph = (
                                DurableWorkflow(workflow_id=workflow_id, entry="prepare", persistence=store)
                                .add_node("prepare", "prepare")
                                .add_node("deploy", "deploy", requires_approval=True)
                                .add_edge("prepare", "deploy").add_edge("deploy", "END")
                            )
                            callbacks = []
                            async def approval_step(name, state):
                                callbacks.append(name)
                                return {"prepared": True} if name == "prepare" else {"deployed": True}
                            pending = await approval_graph.run({}, handler=approval_step)
                            snapshot = store._native.get_step_snapshot(pending["snapshot_id"])
                            if snapshot is None:
                                raise AssertionError("approval graph snapshot was not persisted")
                            store._native.save_step_snapshot(
                                snapshot[0], snapshot[1], snapshot[2], snapshot[3], "approved",
                                snapshot[5], snapshot[6], snapshot[7], snapshot[8],
                            )
                            resumed = await approval_graph.run({}, handler=approval_step)
                            after_resume = len(callbacks)
                            replayed = await approval_graph.run({}, handler=approval_step)
                            return {
                                "pause_status": pending["status"], "approval_node": pending["node_id"],
                                "pre_approval_callback_count": 1,
                                "resume_status": resumed["status"],
                                "post_resume_callback_count": after_resume,
                                "replay_status": replayed["status"],
                                "replay_added_calls": len(callbacks) - after_resume,
                            }
                        sqlite_logger = SQLiteLogger(db_path=":memory:", wal_mode="Memory")
                        try:
                            portable_helper_results["workflow_approval_replay"] = {
                                "connector": await approval_trial(graph_logger, "conformance-graph-approval-connector"),
                                "sqlite": await approval_trial(sqlite_logger, "conformance-graph-approval-sqlite"),
                            }
                        finally:
                            await sqlite_logger.close()
                finally:
                    await graph_logger.close()
        finally:
            bm25.close()
            permissions.close()
    if CASE["kind"] == "host_object_table":
        table = HostObjectTable()
        value = {"value": "identity"}
        reference = table.store(value)
        default = object()
        table.store(value, "$REF:fixed")
        table.store(None, "$REF:null-value")
        null_delete = table.delete("$REF:null-value")
        host_object_table_results = {
            "reference_prefix": reference.startswith("$REF:"),
            "identity_preserved": table.get(reference) is value,
            "bare_reference_resolves": table.get("fixed") is value,
            "contains_prefixed": table.contains("$REF:fixed"),
            "missing_returns_default": table.get("missing", default) is default,
            "null_value_deletes": null_delete,
            "count_before_clear": len(table),
        }
        table.clear()
        host_object_table_results["count_after_clear"] = len(table)
    plan_results = None
    if planning_interceptor is not None:
        plan = planning_interceptor.current_plan
        plan_results = {
            "steps": [step.model_dump() for step in plan.steps],
            "markdown": plan.to_markdown(),
        }
    if CASE.get("plan_state"):
        plan = Plan()
        plan.update_steps([
            {"title": "Inspect", "status": "completed", "notes": "evidence collected"},
            {"id": "custom", "title": "Implement", "status": "in_progress", "notes": "patch pending"},
        ])
        plan_results = {
            "steps": [step.model_dump() for step in plan.steps],
            "markdown": plan.to_markdown(),
        }
    memory_results = None
    if CASE.get("agents_md_memory"):
        with tempfile.TemporaryDirectory(prefix="ish-conformance-agents-md-") as directory:
            path = os.path.join(directory, "AGENTS.md")
            with open(path, "w", encoding="utf-8") as handle:
                handle.write("# Project Notes\nExisting guidance.\n")
            memory = AgentsMdMemory(path=path)
            initial = memory.load()
            memory.append("Use the shared API.")
            memory.append_pitfall("Avoid stale state", "cross-SDK")
            memory_results = {"initial": initial, "final": memory.load()}
    if CASE.get("memory_store"):
        default_scope_probe = MemoryStore()
        default_scope_probe.store("default-scope-probe", "Default scope is Rust-owned.")
        factory_scope_entry = default_scope_probe.search("Default scope is Rust-owned.")[0]
        empty_default_scope_probe = MemoryStore(scope="")
        empty_default_scope_probe.store("empty-default-scope-probe", "Empty default scope is Rust-owned.")
        empty_default_scope_entry = empty_default_scope_probe.search("Empty default scope is Rust-owned.")[0]
        scoped = portable_memory.search("quartz ledger invoice", scope="project")
        default_scope_entry = portable_memory.search("Remember the shared API.")[0]
        empty_scope_entry = portable_memory.search("A deliberate empty scope.")[0]
        memory_results = {
            "default_scope_name": default_scope_entry.scope,
            "factory_default_scope_name": factory_scope_entry.scope,
            "empty_default_scope_name": empty_default_scope_entry.scope,
            "empty_scope_name": empty_scope_entry.scope,
            "default_scope_value": portable_memory.get("default-note"),
            "override_scope_value": portable_memory.get("invoice", scope="project"),
            "search_entries": [
                {"scope": entry.scope, "key": entry.key, "content": entry.content}
                for entry in scoped
            ],
            "recall_contains": portable_memory.recall_formatted("quartz ledger invoice", scope="project"),
            "prompt_contains": portable_memory.get_system_prompt_block(),
            "tool_names": [item.name for item in portable_memory.get_tools()],
            "persisted_value": portable_memory.get("model-note"),
        }
        default_scope_probe.close()
        empty_default_scope_probe.close()
        if CASE.get("durable_memory"):
            portable_memory.store("durable-pref", "reusable preference", scope="user")
            reopened_memory = MemoryStore(
                scope="team", persistence=durable_memory_persistence,
                namespace="conformance-memory-user-a",
            )
            isolated_memory = MemoryStore(
                scope="team", persistence=durable_memory_persistence,
                namespace="conformance-memory-user-b",
            )
            memory_results["durable_reopened_value"] = reopened_memory.get("durable-pref", scope="user")
            memory_results["durable_search_count"] = len(reopened_memory.search("reusable preference", scope="user"))
            memory_results["durable_namespace_isolated"] = isolated_memory.get("durable-pref", scope="user") is None
            reopened_memory.close()
            isolated_memory.close()
        await portable_memory.store_async("async-adapter-probe", "Stored through async API", scope="async")
        async_value = await portable_memory.get_async("async-adapter-probe", scope="async")
        async_matches = await portable_memory.search_async("Stored through async API", scope="async")
        memory_results["store_get_search_roundtrip"] = async_value == "Stored through async API" and async_matches == [{"scope": "async", "key": "async-adapter-probe", "content": "Stored through async API", "value": "Stored through async API"}]
        portable_memory.store("shared-config", "Alpha deployment target", scope="team")
        portable_memory.store("shared-config", "Beta deployment target", scope="project")
        portable_memory.store("shared-config", "Gamma deployment target", scope="team")
        memory_results["duplicate_scope_project_value"] = portable_memory.get("shared-config", scope="project")
        memory_results["duplicate_scope_unscoped_value"] = portable_memory.get("shared-config")
        memory_results["old_terms_removed_after_overwrite"] = not portable_memory.search("Alpha deployment target")
        memory_results["new_terms_searchable_after_overwrite"] = [
            {"scope": entry.scope, "key": entry.key, "content": entry.content}
            for entry in portable_memory.search("Gamma deployment target")
        ] == [{"scope": "team", "key": "shared-config", "content": "Gamma deployment target"}]
        portable_memory.clear()
        memory_results["cleared_value"] = portable_memory.get("invoice", scope="project")
        if durable_memory_persistence is not None:
            durable_memory_persistence.close()
            durable_memory_root.cleanup()
    event_results = None
    if CASE.get("event_bus"):
        bus = EventBus()
        mailbox = BoundedMailbox()
        subscription = bus.subscribe("tasks.ready")
        bus.publish_sync("tasks.ready", {"task": "inspect", "attempt": 2}, source="conformance")
        poll = bus.poll(subscription)
        payload = json.loads(poll["messages"][0])
        event = bus._events[0]
        default_limit_subscription = bus.subscribe("limit.default")
        for index in range(102):
            bus.publish_sync("limit.default", {"sequence": index}, source="conformance")
        default_limit_poll = bus.poll(default_limit_subscription)
        zero_limit_subscription = bus.subscribe("limit.zero")
        for index in range(2):
            bus.publish_sync("limit.zero", {"sequence": index}, source="conformance")
        zero_limit_poll = bus.poll(zero_limit_subscription, 0)
        try:
            bus.poll(zero_limit_subscription, -1)
            negative_limit_error = None
        except (ValueError, RuntimeError, OverflowError) as exc:
            negative_limit_error = str(exc)
        bus.publish_sync("inbox.worker", {"message": "timestamp probe"}, source="conformance")
        inbox_since_zero = bus.get_inbox_messages("worker", since_timestamp=0.0)
        inbox_since_future = bus.get_inbox_messages("worker", since_timestamp=4102444800.0)
        mailbox.send("stats.probe", {"sequence": 1})
        mailbox_stats = mailbox.stats()
        override_mailbox = BoundedMailbox(max_messages=1)
        override_mailbox.send("override.probe", {"sequence": 1})
        override_mailbox.send("override.probe", {"sequence": 2})
        override_stats = override_mailbox.stats()
        event_results = {
            "topic": event.topic,
            "source": event.source,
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
    event_callback_results = None
    if CASE["kind"] == "host_event_bus_callbacks":
        bus = EventBus(diagnostic_capacity=1)
        received = []
        removed_received = []
        batch_received = []

        def to_observation(event):
            return {"topic": event.topic, "source": event.source, "payload": event.payload}

        remove_good = bus.subscribe("callbacks.ok", lambda event: received.append(to_observation(event)))
        bus.subscribe("callbacks.unmatched", lambda event: removed_received.append(to_observation(event)))
        bus.publish_sync("callbacks.ok", {"value": 1}, source="conformance")
        remove_good()
        bus.publish_sync("callbacks.ok", {"value": 2}, source="conformance")
        bus.subscribe("callbacks.batch", lambda event: batch_received.append(event.payload))
        bus.publish_batch([
            ("callbacks.batch", {"sequence": 1}),
            ("callbacks.batch", {"sequence": 2}),
        ], source="conformance")
        dedup_received = []

        def dedup_handler(event):
            dedup_received.append(event.payload)

        bus.subscribe("callbacks.dedup.*", dedup_handler)
        bus.subscribe("callbacks.dedup.p0", dedup_handler)
        bus.subscribe("callbacks.dedup*", dedup_handler)
        bus.publish_sync("callbacks.dedup.p0", {"sequence": 1}, source="conformance")

        def fail_sync(_event):
            raise RuntimeError("callback failure")

        async def fail_async(_event):
            raise RuntimeError("async callback failure")

        bus.subscribe("callbacks.fail.sync", fail_sync)
        bus.publish_sync("callbacks.fail.sync", {"sequence": 1}, source="conformance")
        bus.subscribe("callbacks.fail.async", fail_async)
        bus.publish_sync("callbacks.fail.async", {"sequence": 2}, source="conformance")
        await asyncio.sleep(0)
        await asyncio.sleep(0)
        failures = bus.delivery_failures
        event_callback_results = {
            "received": received,
            "unmatched_count": len(removed_received),
            "batch_payloads": batch_received,
            "dedup_callback_count": len(dedup_received),
            "failure_count_before_clear": len(failures),
            "last_failure_topic": failures[-1].topic if failures else None,
            "last_failure_type": failures[-1].error_type if failures else None,
            "failure_timestamp_present": bool(failures and failures[-1].timestamp > 0),
            "failure_count_after_clear": 0,
        }
        bus.clear_delivery_failures()
        event_callback_results["failure_count_after_clear"] = len(bus.delivery_failures)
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
        zero_mailbox = BoundedMailbox(max_messages=0)
        mailbox_a2a_limit_results = {
            "mailbox_default_len": len(default_mailbox),
            "mailbox_zero_len": len(zero_mailbox),
            "mailbox_negative_errors": {
                "max_queue_messages": capture_error(lambda: BoundedMailbox(max_messages=-1)),
                "max_queue_bytes": capture_error(lambda: BoundedMailbox(max_bytes=-1)),
                "max_message_bytes": capture_error(lambda: BoundedMailbox(max_msg_bytes=-1)),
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
            "a2a_default_history_count": len(default_router.get_history()),
            "a2a_zero_capacity_history_count": len(zero_capacity_router.get_history()),
            "a2a_zero_history_limit_count": len(zero_history_router.get_history(limit=0)),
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
        })
        if hasattr(default_router, "close"):
            default_router.close()
        if hasattr(zero_capacity_router, "close"):
            zero_capacity_router.close()
        if hasattr(zero_history_router, "close"):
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
        agui_default_timestamp = AGUIEvent(event_type="token", data="default timestamp").timestamp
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
    if CASE["kind"] == "workflow_adapter":
        class StepRows:
            def __init__(self):
                self.rows = {}
            async def get_step_result(self, workflow_id, step_name, step_key=None):
                return self.rows.get((workflow_id, step_name, step_key))
            async def claim_workflow_step(self, **request):
                key = (request["workflow_id"], request["step_name"], request["step_key"])
                if key in self.rows:
                    return False
                await self.save_step_result(**request, status="running")
                return True
            async def save_step_result(self, **request):
                key = (request["workflow_id"], request["step_name"], request["step_key"])
                self.rows[key] = {**request, "input": request.get("input_payload"), "output": request.get("output_payload")}
        store = WorkflowAdapterPersistence(StepRows())
        calls = 0
        @ish_step(name="work")
        async def work(value):
            nonlocal calls
            calls += 1
            return {"answer": 42}
        wf = DurableWorkflow(lambda value: work(value), name="adapter", persistence=store)
        try:
            first = await wf.run(1, workflow_id="adapter-workflow")
            replay = await wf.run(1, workflow_id="adapter-workflow")
            workflow_results = {"first": first, "replay": replay, "callback_count": calls}
        finally:
            await store.close()
    if CASE["kind"] == "workflow_callback_step_lifecycle":
        store = SQLiteLogger()
        callback_state = {"count": 0}
        @ish_step(name="callback_lifecycle", requires_approval=True, retries=1, backoff_seconds=0)
        def callback_lifecycle(state):
            callback_state["count"] += 1
            if callback_state["count"] == 1:
                raise RuntimeError("retry once")
            return {"answer": 42}
        workflow = DurableWorkflow([callback_lifecycle], name="callback-lifecycle", persistence=store)
        workflow_id = "conformance-callback-lifecycle"
        try:
            try:
                await workflow.run({"value": 1}, workflow_id=workflow_id)
                raise AssertionError("callback step did not pause for approval")
            except ApprovalRequired as approval:
                pending = await store.get_step_snapshot(approval.snapshot_id)
                paused_count = callback_state["count"]
                resumed = await workflow.resume(approval.snapshot_id, {"value": 1})
                replayed = await workflow.run({"value": 1}, workflow_id=workflow_id)
                final = await store.get_step_result(workflow_id, "callback_lifecycle")
                workflow_results = {
                    "pending_status": pending["status"],
                    "callback_count_at_pause": paused_count,
                    "resumed_output": resumed,
                    "replay_output": replayed,
                    "callback_count_after_replay": callback_state["count"],
                    "final_status": final["status"],
                }
        finally:
            await store.close()
    if CASE["kind"] == "workflow_approval_resume":
        store = SQLiteLogger()
        calls = {"count": 0}

        @ish_step(name="approve_invoice", requires_approval=True)
        def approve_invoice(state):
            calls["count"] += 1
            return {"invoice": state["invoice"], "decision": "approved"}

        workflow = DurableWorkflow([approve_invoice], name="conformance-workflow", persistence=store)
        workflow_id = "conformance-approval-workflow"
        try:
            try:
                await workflow.run({"invoice": "INV-42"}, workflow_id=workflow_id)
                raise AssertionError("workflow step did not pause for approval")
            except ApprovalRequired as approval:
                pending = await store.get_step_snapshot(approval.snapshot_id)
                paused_count = calls["count"]
                resumed = await workflow.resume(approval.snapshot_id, {"invoice": "INV-42"})
                replayed = await workflow.run({"invoice": "INV-42"}, workflow_id=workflow_id)
                final = await store.get_step_result(workflow_id, "approve_invoice")
                workflow_results = {
                    "pending_status": pending["status"],
                    "callback_count_at_pause": paused_count,
                    "resumed_output": resumed,
                    "replay_output": replayed,
                    "callback_count_after_replay": calls["count"],
                    "final_status": final["status"],
                }
        finally:
            await store.close()
    if CASE["kind"] == "workflow_implicit_positions":
        store = SQLiteLogger(db_path=":memory:")
        calls = 0
        workflow_id = "implicit-position-workflow"

        @ish_step(name="repeat_same")
        async def repeat_same(state):
            nonlocal calls
            calls += 1
            return state

        async def run_steps(state):
            await repeat_same(state)
            await repeat_same(state, _key="explicit-key")
            return await repeat_same(state)

        try:
            for _ in range(2):
                workflow = DurableWorkflow(run_steps, persistence=store)
                await workflow.run({"value": "same"}, workflow_id=workflow_id)
            steps = await store.get_workflow_steps(workflow_id)
            workflow_results = {
                "step_keys": sorted({step["step_key"] for step in steps}),
                "callback_count": calls,
            }
        finally:
            await store.close()
    if CASE["kind"] == "workflow_approval_reject":
        store = SQLiteLogger()
        calls = {"count": 0}

        @ish_step(name="reject_publish", requires_approval=True)
        def reject_publish(state):
            calls["count"] += 1
            return state

        workflow = DurableWorkflow([reject_publish], name="conformance-reject-workflow", persistence=store)
        try:
            try:
                await workflow.run({"draft": "hello"}, workflow_id="conformance-reject-workflow")
                raise AssertionError("workflow step did not pause for approval")
            except ApprovalRequired as approval:
                snapshot_id = approval.snapshot_id
            await workflow.reject(snapshot_id, "policy denied")
            final = await store.get_step_snapshot(snapshot_id)
            workflow_results = {
                "pending_status": "pending_approval",
                "final_status": final["status"],
                "feedback": final["error"],
                "callback_count": calls["count"],
            }
        finally:
            await store.close()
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
        artifact = build_eval_artifact([
            {"id": "good", "input": "q1", "tags": ["quality", "answer"],
             "observed": {"content": "Answer 42", "history": [], "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0},
             "expected": {"expected_output_contains": "42"}},
            {"id": "bad", "input": "q2", "tags": ["quality"],
             "observed": {"content": "No answer", "history": [], "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0},
             "expected": {"expected_output_contains": "42"}},
        ])
        by_tag = aggregate_eval_artifact_by_tag(artifact)
        gate = evaluate_eval_quality_gate(artifact, {
            "min_pass_rate_pct": 50.0, "max_total_tokens": 20,
        })
        replayed = replay_eval_artifact(artifact)
        parsed_jsonl = abi_invoke("eval.parse_jsonl", {"text": '# case\n{"id":"jsonl","input":"probe"}\n'})["cases"]
        scoreboard = abi_invoke("eval.format_scoreboard", {"suite": {"passed": 1, "total": 1, "accuracy_pct": 100.0, "avg_duration_ms": 2.5, "total_tokens": 5, "results": [{"case_id": "jsonl", "passed": True, "turns": 1, "duration_ms": 2.5, "tokens": 5, "tools_called": [], "failure_reasons": []}]}})["scoreboard"]
        diff = diff_eval_artifacts(artifact, artifact)
        tampered_artifact = json.loads(json.dumps(artifact))
        tampered_artifact["source_cases"][0]["observed"]["content"] = "tampered without updating digest"
        try:
            diff_eval_artifacts(artifact, tampered_artifact)
            tampered_diff_rejected = False
        except Exception:
            tampered_diff_rejected = True
        eval_store = SQLiteLogger()
        eval_store.save_eval_run("conformance-eval-run", artifact)
        saved_run = eval_store.get_eval_run("conformance-eval-run")
        saved_runs = eval_store.list_eval_runs()
        try:
            eval_store.save_eval_run("conformance-tampered-eval-run", tampered_artifact)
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
        await eval_store.close()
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
        first_claim = await irreversible_claim_store.claim_irreversible_intent(intent)
        completed_result = '{"receipt":"RCPT-51"}'
        await irreversible_claim_store.update_intent_status(
            intent["intent_id"], "Completed", result_json=completed_result
        )
        replay = await irreversible_claim_store.claim_irreversible_intent({
            **intent, "status": "Completed", "updated_at": 2.0, "result_json": completed_result,
        })
        await irreversible_claim_store.start_trace("default-trace")
        await irreversible_claim_store.finish_trace("default-trace")
        trace_defaults = (await irreversible_claim_store.list_traces())[0]
        await irreversible_claim_store.log_span(SimpleNamespace(
            trace_id="default-trace", span_id="child-span", parent_span_id="parent-span",
            entity_name="child", entity_type="tool", output_payload={"ok": True}, duration_ms=1.0,
        ))
        span_parent_id = (await irreversible_claim_store.list_spans("default-trace"))[0]["parent_span_id"]
        shared_snapshot = {
            "value": [1, True],
            "nested": {"format": "json"},
        }
        await irreversible_claim_store.save_snapshot(
            "shared-snapshot", shared_snapshot
        )
        restored_snapshot = await irreversible_claim_store.get_snapshot(
            "shared-snapshot"
        )
        snapshot_round_trip = restored_snapshot == shared_snapshot
        await irreversible_claim_store.save_session_message(
            "shared-session", "assistant", "session-value", name="session-agent"
        )
        restored_messages = await irreversible_claim_store.get_session_history(
            "shared-session"
        )
        session_round_trip = (
            len(restored_messages) == 1
            and restored_messages[0].role == "assistant"
            and restored_messages[0].content == "session-value"
            and restored_messages[0].name == "session-agent"
        )
        await irreversible_claim_store.save_step_result(
            snapshot_id="shared-step",
            workflow_id="shared-workflow",
            step_name="persist",
            step_key="key",
            input_payload={"source": "test"},
            output_payload={"ok": True},
            duration_ms=7.0,
        )
        restored_step = await irreversible_claim_store.get_step_snapshot(
            "shared-step"
        )
        workflow_step_round_trip = (
            restored_step is not None
            and restored_step["workflow_id"] == "shared-workflow"
            and restored_step["step_name"] == "persist"
            and restored_step["step_key"] == "key"
            and restored_step["input"] == {"source": "test"}
            and restored_step["output"] == {"ok": True}
            and restored_step["status"] == "completed"
        )
        await irreversible_claim_store.save_snapshot(
            "claimed-snapshot", {"snapshot_id": "claimed-snapshot", "value": 1}
        )
        _, claimed_revision = await irreversible_claim_store.get_snapshot_with_revision(
            "claimed-snapshot"
        )
        claimed_snapshot_owned = await irreversible_claim_store.claim_approval_resume(
            "claimed-snapshot", claimed_revision, "conformance-claim"
        )
        if not claimed_snapshot_owned:
            raise AssertionError("could not claim snapshot for conformance write")
        snapshot_claim_success = await irreversible_claim_store.save_snapshot_claimed(
            "claimed-snapshot",
            claimed_revision,
            "conformance-claim",
            updated_at=1_700_000_001.0,
            snapshot_data={"snapshot_id": "claimed-snapshot", "value": 2},
        )
        snapshot_claim_conflict = await irreversible_claim_store.save_snapshot_claimed(
            "claimed-snapshot",
            claimed_revision,
            "conformance-claim",
            updated_at=1_700_000_002.0,
            snapshot_data={"snapshot_id": "claimed-snapshot", "value": 3},
        )
        for index in range(25):
            await irreversible_claim_store.save_step_result(
                snapshot_id=f"default-workflow-{index}", workflow_id=f"default-workflow-{index}",
                step_name="step", input_payload={}, output_payload={},
            )
        workflow_defaults = await irreversible_claim_store.list_workflows()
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
        await irreversible_claim_store.close()
        await irreversible_claim_store.close()
        try:
            await irreversible_claim_store.list_traces()
            persistence_results["closed_rejects_operations"] = False
        except RuntimeError:
            persistence_results["closed_rejects_operations"] = True
    persistence_limit_results = None
    if CASE.get("persistence_limits"):
        default_store = SQLiteLogger(db_path=":memory:")
        zero_store = SQLiteLogger(db_path=":memory:", capacity=0)
        default_stats = default_store.ring_buffer_stats()
        zero_stats = zero_store.ring_buffer_stats()
        await default_store.start_trace("limit-trace")
        await default_store.finish_trace("limit-trace")
        await default_store.save_step_result(
            snapshot_id="limit-snapshot", workflow_id="limit-workflow", step_name="step",
            input_payload={}, output_payload={},
        )
        default_trace_count = len(await default_store.list_traces())
        zero_trace_count = len(await default_store.list_traces(0))
        default_workflow_count = len(await default_store.list_workflows())
        zero_workflow_count = len(await default_store.list_workflows(0))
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
            SQLiteLogger(db_path=":memory:", capacity=-1)
        except ValueError as exc:
            if str(exc) != expected_errors["capacity_negative"]:
                raise AssertionError(f"Python persistence capacity error differs: {exc}") from exc
        else:
            raise AssertionError("Python PersistenceStore accepted a negative capacity")
        for method_name, method in (
            ("trace_limit_negative", default_store.list_traces),
            ("workflow_limit_negative", default_store.list_workflows),
        ):
            try:
                await method(-1)
            except ValueError as exc:
                if str(exc) != expected_errors[method_name]:
                    raise AssertionError(f"Python persistence limit error differs: {exc}") from exc
            else:
                raise AssertionError(f"Python PersistenceStore accepted {method_name}")
        if invalid_errors != expected_errors:
            raise AssertionError(f"Rust persistence FFI errors differ: {invalid_errors!r}")
        telemetry_store = SQLiteLogger(db_path=":memory:")
        telemetry_store.set_diagnostic_capacity(2)
        for index in range(1, 4):
            telemetry_store.record_diagnostic("write", "IOError", f"failure-{index}", float(index))
            telemetry_store.record_commit_latency(float(index * 10))
        telemetry_fifo = [item["message"] for item in telemetry_store.diagnostics]
        telemetry_latency = telemetry_store.get_commit_latency_percentiles()
        telemetry_store.clear_diagnostics()
        telemetry_cleared = not telemetry_store.diagnostics
        try:
            telemetry_store.set_diagnostic_capacity(0)
            telemetry_rejected = False
        except ValueError:
            telemetry_rejected = True
        await default_store.close()
        await zero_store.close()
        await telemetry_store.close()
        raw_persistence_call("handle.close", {"handle": handle})
        persistence_limit_results = {
            "default_capacity": default_stats[3],
            "zero_capacity": zero_stats[3],
            "default_trace_limit_count": default_trace_count,
            "zero_trace_limit_count": zero_trace_count,
            "default_workflow_limit_count": default_workflow_count,
            "zero_workflow_limit_count": zero_workflow_count,
            "invalid_errors": invalid_errors,
            "telemetry": {"fifo_messages":telemetry_fifo,"latency":telemetry_latency,"cleared":telemetry_cleared,"invalid_capacity_rejected":telemetry_rejected},
        }
    http_server_policy_results = None
    if CASE["kind"] == "http_server_policy":
        policy = HTTPServerPolicy()

        def normalized_validation(value):
            return {"allowed": value[0], "status": value[1], "error": value[2]}

        def normalized_route(method, target, body=b"", accept=""):
            value = policy.plan_route(method, target, body, accept)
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
            policy.validate_bind("0.0.0.0", True)
            bind_remote_with_auth_allowed = True
        except Exception:
            bind_remote_with_auth_allowed = False
        try:
            policy.validate_bind("0.0.0.0", False)
            bind_remote_without_auth_rejected = False
        except Exception:
            bind_remote_without_auth_rejected = True
        http_server_policy_results = {
            "bind_default_allowed": bind_default_allowed,
            "bind_remote_with_auth_allowed": bind_remote_with_auth_allowed,
            "bind_remote_without_auth_rejected": bind_remote_without_auth_rejected,
            "timeout_normalization": {
                key: policy._invoke("server.validate_bind", payload)["request_timeout_seconds"]
                for key, payload in {
                    "default": {},
                    "negative": {"request_timeout_seconds": -5.0},
                    "below_minimum": {"request_timeout_seconds": 0.05},
                    "normal": {"request_timeout_seconds": 1.25},
                }.items()
            },
            "request_default": normalized_validation(policy.validate_request()),
            "request_authenticated": normalized_validation(
                policy.validate_request("Bearer token", "token", 10, 10)
            ),
            "request_rejected_auth": normalized_validation(
                policy.validate_request("Bearer wrong", "token", 1, 10)
            ),
            "request_rejected_size": normalized_validation(
                policy.validate_request("", None, 11, 10)
            ),
            "request_rejected_framing": normalized_validation(
                policy.validate_request("", None, 0, 10, "gzip, chunked", False)
            ),
            "request_chunked": normalized_validation(
                policy.validate_request("", None, 0, 10, "chunked", False)
            ),
            "request_conflicting_framing": normalized_validation(
                policy.validate_request("", None, 0, 10, "chunked", True)
            ),
            "route_health": normalized_route("GET", "/health"),
            "route_run": normalized_route("POST", "/run", b'{"prompt":"hello"}'),
            "route_stream": normalized_route(
                "GET", "/stream?prompt=hello+world&format=ndjson"
            ),
            "route_events": normalized_route("GET", "/events?topic=agent%2Fdone"),
            "route_lookup": normalized_route("GET", "/v1/approvals/snap-1"),
            "route_resume": normalized_route(
                "POST", "/resume/snap-2", b'{"approved":false,"feedback":"retry"}'
            ),
            "route_not_found": normalized_route("GET", "/missing"),
            "response_outcome_statuses": [
                policy._invoke("server.response_plan", {"outcome": outcome, **payload})["status"]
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
            "response_ok_body": policy._invoke(
                "server.response_plan", {"outcome": "ok", "data": {"ok": True}}
            )["body"],
            "response_plan_headers": {
                key: policy._invoke("server.response_plan", {"outcome": "ok", "data": {"ok": True}})[key]
                for key in ("status", "reason_phrase", "content_type", "connection")
            },
            "approval_response_body": policy._invoke(
                "server.response_plan",
                {"outcome": "approval_required", "snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}},
            )["body"],
            "stream_sse_agent": policy._encode_stream_record(
                "sse", {"event_type": "delta", "text": "λ"}, event_source="agent"
            ),
            "stream_sse_bus": policy._encode_stream_record(
                "sse", {"topic": "inventory.updated"}, event_source="bus"
            ),
            "stream_plan_sse": policy._invoke("server.stream_plan", {"format": "sse"}),
            "stream_plan_ndjson": policy._invoke("server.stream_plan", {"format": "ndjson"}),
            "not_found_status_path_body": policy._invoke(
                "server.response_plan", {"status": 404, "data": {"path": "/missing"}}
            )["body"],
            "stream_ndjson": policy._encode_stream_record("ndjson", {"text": "λ"}),
            "stream_keepalive": policy._encode_stream_record("sse", None, comment="keepalive"),
            "stream_sse_error": policy._encode_stream_record(
                "sse", {"error": "failed"}, event_source="error"
            ),
            "stream_ndjson_error": policy._encode_stream_record(
                "ndjson", {"error": "failed"}, event_source="error"
            ),
            "response_status_path_statuses": [
                result["status"]
                for status, payload in [
                    (200, {"ok": True}),
                    (202, {"snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}, "resume_url": "/resume/s1"}),
                    (401, {"error": "ignored"}), (400, {"error": "bad"}),
                    (408, {}), (413, {}), (404, {"error": "snapshot missing"}),
                    (500, {"error": "failed"}), (501, {"error": "Not configured"}),
                ]
                for result in [policy._invoke("server.response_plan", {"status": status, "data": payload})]
            ],
            "response_status_path_bodies": [
                policy._invoke("server.response_plan", {"status": status, "data": payload})["body"]
                for status, payload in [
                    (200, {"ok": True}),
                    (202, {"snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}, "resume_url": "/resume/s1"}),
                    (401, {"error": "ignored"}), (400, {"error": "bad"}),
                    (408, {}), (413, {}), (404, {"error": "snapshot missing"}),
                    (500, {"error": "failed"}), (501, {"error": "Not configured"}),
                ]
            ],
        }
        try:
            policy.plan_route("POST", "/run", b"not-json")
            http_server_policy_results["invalid_route_body_rejected"] = False
        except Exception:
            http_server_policy_results["invalid_route_body_rejected"] = True

    print(json.dumps({
        "content": content,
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
        "prompt_tokens": (stream_metrics.get("prompt_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("prompt_tokens", 0) if isinstance(result, dict) else getattr(result, "prompt_tokens", 0))) if not failed else 0,
        "completion_tokens": (stream_metrics.get("completion_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("completion_tokens", 0) if isinstance(result, dict) else getattr(result, "completion_tokens", 0))) if not failed else 0,
        "total_tokens": (stream_metrics.get("total_tokens", 0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("total_tokens", 0) if isinstance(result, dict) else getattr(result, "total_tokens", 0))) if not failed else 0,
        "total_cost_usd": (stream_metrics.get("total_cost_usd", 0.0) if CASE["kind"] in ("provider_streaming", "provider_model_name_default", "provider_inference") else (result.get("total_cost_usd", 0.0) if isinstance(result, dict) else getattr(result, "total_cost_usd", 0.0))) if not failed else 0.0,
        "state": state,
        "durable_state_results": durable_state_results,
        "host_context_results": host_context_results,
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
        "abi_validation_probe_results": abi_validation_probe_results,
        "host_object_table_results": host_object_table_results,
        "security_results": security_results,
        "plan_results": plan_results,
        "memory_results": memory_results,
        "event_results": event_results,
        "event_callback_results": event_callback_results,
        "mailbox_a2a_limit_results": mailbox_a2a_limit_results,
        "protocol_event_probes": protocol_event_probes,
        "async_delegation_results": async_delegation_results,
        "workflow_results": workflow_results,
        "evaluation_results": evaluation_results,
        "persistence_results": persistence_results,
        "persistence_limit_results": persistence_limit_results,
        "http_server_policy_results": http_server_policy_results,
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
            "active_skills": skill_catalog.active_skills if skill_catalog is not None else [],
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
    agent.runner.close()
    if async_fleet is not None:
        await async_fleet.close()


asyncio.run(main())
