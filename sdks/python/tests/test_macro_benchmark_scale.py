import asyncio
import os
import time
from pathlib import Path
from types import MappingProxyType
import pytest

from ish import (
    Agent,
    ChatMessage,
    ContextOffloadInterceptor,
    LifecycleContext,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
    tool,
)
from ish.integrations.models import ModelProvider
from ish.primitives.types import EntityType


# ---------------------------------------------------------------------------
# Synthetic Macro-Benchmark Corpus Generator (>50,000 tokens / 200,000 chars)
# ---------------------------------------------------------------------------
def generate_macro_sdlc_corpus() -> dict[str, str]:
    """Generate a synthetic multi-repository SDLC codebase corpus exceeding 50,000 tokens."""
    corpus = {}
    services = [
        "auth_service",
        "billing_gateway",
        "data_pipeline",
        "order_routing",
        "identity_provider",
    ]
    base_template = """
# Service Module: {service} - Package Slice {slice_idx}
import os, sys, json, hashlib

class {service_class}Handler_{slice_idx}:
    '''Automated microservice core handler for high-throughput enterprise pipelines.'''
    def __init__(self, cluster_id: str = "us-east-{slice_idx}"):
        self.cluster_id = cluster_id
        self.routes = {{
            "v1/verify": self.handle_verification,
            "v1/stream": self.handle_streaming,
            "v1/audit": self.handle_security_audit,
        }}

    def handle_verification(self, token_payload: dict) -> bool:
        signature = hashlib.sha256(json.dumps(token_payload).encode()).hexdigest()
        return len(signature) == 64

    def handle_streaming(self, stream_id: str, chunk_size: int = 4096) -> list[str]:
        return [f"chunk_{{stream_id}}_{{i}}" for i in range(16)]

    def handle_security_audit(self, audit_event: dict) -> dict:
        return {{"audit_status": "APPROVED", "policy_eval": "PASS", "cluster": self.cluster_id}}
"""
    for s in services:
        for idx in range(12):  # 5 services * 12 slices = 60 modules
            s_class = s.replace("_", "").capitalize()
            corpus[f"{s}_slice_{idx}.py"] = (
                base_template.format(service=s, slice_idx=idx, service_class=s_class)
                * 5
            )  # amplify content

    return corpus


# ---------------------------------------------------------------------------
# 1. Parallel Fan-Out Test Harness (M=32 Workers, L > 50,000 Tokens)
# ---------------------------------------------------------------------------
@pytest.mark.asyncio
async def test_parallel_fanout_macro_benchmark_32_workers():
    """Dynamically spawn M=32 worker tasks via asyncio.gather against massive L>50k token corpus.

    Verifies zero-copy data-plane handles ($SOURCE_DATA) transfer references
    without copying massive payloads into prompt decoders, eliminating decode bottlenecks.
    """
    corpus = generate_macro_sdlc_corpus()
    full_manifest = "\n---FILE_BOUNDARY---\n".join(
        f"PATH: {k}\n{v}" for k, v in corpus.items()
    )
    total_chars = len(full_manifest)
    assert total_chars > 200_000  # >50,000 equivalent LLM tokens

    num_workers = 32
    processed_modules: dict[int, str] = {}

    @tool
    async def ast_security_analyzer(worker_id: int, manifest_ref: str) -> str:
        """Analyze a slice of the codebase referenced via zero-copy data plane."""
        # Confirm that the reference was dereferenced at the tool boundary
        assert len(manifest_ref) == total_chars
        # Interleave async execution
        await asyncio.sleep(0.005)
        assigned_service = list(corpus.keys())[worker_id % len(corpus)]
        processed_modules[worker_id] = assigned_service
        return f"AUDIT_CLEAN: worker {worker_id} analyzed {assigned_service}"

    class FanoutSpecialistModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None) -> ModelResponse:
            user_text = next((m.content for m in messages if m.role == "user"), "")
            wid = int(user_text.split("WORKER_ID=")[1].split()[0])
            tool_msgs = [m for m in messages if m.role == "tool"]
            if not tool_msgs:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="ast_security_analyzer",
                            arguments={
                                "worker_id": wid,
                                "manifest_ref": "$SOURCE_DATA:code_manifest",
                            },
                        )
                    ],
                )
            return ModelResponse(content=f"specialist_finished_{wid}", tool_calls=[])

    specialist = Agent(
        name="code_security_specialist",
        instructions="Analyze codebase slices for architecture and security compliance.",
        tools=[ast_security_analyzer],
        model=FanoutSpecialistModel(),
    )

    # Provide the massive manifest into the specialist's inherited register
    specialist.runner.inherited_source_data = {"code_manifest": full_manifest}

    t0 = time.perf_counter()
    results = await asyncio.gather(
        *(
            specialist.run(f"WORKER_ID={i} scan repository", worker_id=i)
            for i in range(num_workers)
        )
    )
    duration_s = time.perf_counter() - t0

    assert len(results) == num_workers
    assert len(processed_modules) == num_workers
    for i in range(num_workers):
        assert results[i].content == f"specialist_finished_{i}"

    # Verify execution finished swiftly without payload replication overhead
    assert duration_s < 10.0


# ---------------------------------------------------------------------------
# 2. Stress-Test SQLite WAL Under Heavy Contention (M=32 Concurrent Writers)
# ---------------------------------------------------------------------------
@pytest.mark.asyncio
async def test_sqlite_wal_heavy_contention_32_concurrent_writers(tmp_path: Path):
    """Stress-test SQLiteLogger with warm connection pooling under heavy burst contention.

    Spawns 32 concurrent agent tasks simultaneously writing traces, spans, and snapshots.
    Measures commit latency percentiles (p50, p95, p99) and verifies zero lock errors.
    """
    db_file = str(tmp_path / "macro_bench_wal.db")
    logger = SQLiteLogger(
        db_path=db_file,
        pooled=True,
        pool_size=10,
        max_retries=5,
        retry_backoff=0.01,
    )

    num_writers = 32
    spans_per_writer = 5

    async def writer_task(writer_id: int):
        trace_id = f"trace_burst_{writer_id:03d}"
        t_start = time.time()
        await logger.start_trace(
            trace_id=trace_id,
            agent_name=f"burst_agent_{writer_id}",
            input_prompt=f"Execute burst transaction {writer_id}",
            start_time=t_start,
            metadata={"writer_id": writer_id},
        )

        for s_idx in range(spans_per_writer):
            span_ctx = LifecycleContext(
                trace_id=trace_id,
                span_id=f"span_{writer_id}_{s_idx}",
                entity_type=EntityType.TOOL,
                entity_name="compliance_inspector",
                start_time=time.time(),
                end_time=time.time() + 0.001,
                duration_ms=1.0,
                input_payload={"writer": writer_id, "step": s_idx},
                output_payload={"status": "COMPLIANT"},
            )
            await logger.log_span(span_ctx)

        # Save state snapshot
        await logger.save_snapshot(
            snapshot_id=f"snap_{writer_id}",
            trace_id=trace_id,
            step_index=spans_per_writer,
            status="paused",
            history=[ChatMessage(role="user", content=f"Burst prompt {writer_id}")],
            environment_state={"writer": writer_id},
        )

        await logger.end_trace(
            trace_id=trace_id,
            output_response=f"Success writer {writer_id}",
            end_time=time.time(),
            duration_ms=10.0,
        )

    # Burst all 32 writers simultaneously
    await asyncio.gather(*(writer_task(i) for i in range(num_writers)))

    # Compute commit latency percentiles
    percentiles = logger.get_commit_latency_percentiles()
    assert percentiles["count"] >= num_writers * (2 + spans_per_writer)
    assert percentiles["p50"] > 0
    assert percentiles["p95"] > 0
    assert percentiles["p99"] >= percentiles["p95"]

    # Verify all records persisted in database
    traces = await logger.list_traces(limit=100)
    assert len(traces) == num_writers

    await logger.close()


# ---------------------------------------------------------------------------
# 3. Benchmark Context Bloat Guardrails (15+ Turn Horizon)
# ---------------------------------------------------------------------------
@pytest.mark.asyncio
async def test_context_bloat_guardrail_suppresses_quadratic_prefill(tmp_path: Path):
    """Monitor token and character growth across 16 turns with and without ContextOffloadInterceptor.

    Proves that ContextOffloadInterceptor suppresses quadratic context accumulation
    by offloading oversized tool outputs (>10 KB) to disk files and substituting file URIs.
    """
    turns = 16
    large_tool_payload = "METRIC_SAMPLE_RECORD_BLOCK:\n" + (
        "ABCDEF0123456789\n" * 1000
    )  # ~17 KB per turn

    # Case A: Without offloading (standard unbounded accumulation)
    unbounded_history: list[ChatMessage] = [
        ChatMessage(role="user", content="Begin multi-step data audit pipeline.")
    ]
    for turn in range(turns):
        unbounded_history.append(
            ChatMessage(
                role="assistant", content=f"Calling extraction tool for batch {turn}"
            )
        )
        unbounded_history.append(
            ChatMessage(
                role="tool", content=f"Batch {turn} data:\n{large_tool_payload}"
            )
        )

    total_unbounded_bytes = sum(len(m.content or "") for m in unbounded_history)
    assert (
        total_unbounded_bytes > 250_000
    )  # Demonstrates quadratic token bloat > 60k tokens

    # Case B: With ContextOffloadInterceptor active
    offload_dir = str(tmp_path / "bench_offload")
    interceptor = ContextOffloadInterceptor(
        max_bytes=10240,  # 10 KB threshold
        offload_dir=offload_dir,
        preview_chars=300,
    )

    bounded_history: list[ChatMessage] = [
        ChatMessage(role="user", content="Begin multi-step data audit pipeline.")
    ]
    for turn in range(turns):
        bounded_history.append(
            ChatMessage(
                role="assistant", content=f"Calling extraction tool for batch {turn}"
            )
        )
        # Simulate tool execution through interceptor
        ctx = LifecycleContext(
            trace_id="bloat_bench_trace",
            span_id=f"span_{turn}",
            entity_type=EntityType.TOOL,
            entity_name="data_extractor",
            output_payload=f"Batch {turn} data:\n{large_tool_payload}",
        )
        await interceptor.after_tool(ctx)
        # Context received by LLM observation
        bounded_history.append(ChatMessage(role="tool", content=ctx.output))

    total_bounded_bytes = sum(len(m.content or "") for m in bounded_history)

    # Verify that offloading suppressed context volume by > 90%
    assert total_bounded_bytes < 25_000
    suppression_ratio = (
        total_unbounded_bytes - total_bounded_bytes
    ) / total_unbounded_bytes
    assert suppression_ratio > 0.90

    # Verify all offloaded files exist on disk
    offloaded_files = list(Path(offload_dir).glob("offload_*.txt"))
    assert len(offloaded_files) == turns


# ---------------------------------------------------------------------------
# 4. Validate Concurrency Boundaries with Macro Tool Payloads (50 Workers)
# ---------------------------------------------------------------------------
@pytest.mark.asyncio
async def test_50_concurrent_subagents_macro_payload_isolation_and_immutability():
    """Stress-test 50 concurrent subagents with massive L>50k token payloads.

    Verifies MappingProxyType immutability, zero register cross-contamination,
    and thread-safe isolation across 50 concurrent execution tasks.
    """
    corpus = generate_macro_sdlc_corpus()
    full_manifest = "\n---MANIFEST_SLICE---\n".join(
        f"{k}: {v[:300]}" for k, v in corpus.items()
    )
    assert len(full_manifest) > 20_000

    num_workers = 50
    immutability_verified: list[bool] = []
    received_checksums: dict[int, str] = {}

    @tool
    async def process_macro_slice(worker_id: int, manifest_data: str) -> str:
        """Inspect data-plane register immutability and payload integrity under 50-way concurrency."""
        inh_reg = shared_agent.runner.inherited_source_data
        loc_reg = shared_agent.runner.source_data

        # Ensure registers are read-only MappingProxyType
        assert isinstance(inh_reg, MappingProxyType)
        assert isinstance(loc_reg, MappingProxyType)

        # Attempt forbidden write to inherited register
        try:
            inh_reg["macro_manifest"] = "MUTATED_BY_RACE"  # type: ignore[index]
            immutability_verified.append(False)
        except TypeError:
            immutability_verified.append(True)

        # Attempt forbidden write to local register
        try:
            loc_reg["local_key"] = "MUTATED_BY_RACE"  # type: ignore[index]
            immutability_verified.append(False)
        except TypeError:
            immutability_verified.append(True)

        await asyncio.sleep(0.002)
        import hashlib

        h = hashlib.sha256(manifest_data.encode()).hexdigest()
        received_checksums[worker_id] = h
        return f"worker_{worker_id}_verified"

    class MacroConcurrentModel(ModelProvider):
        async def generate(self, messages, tools=None, on_chunk=None) -> ModelResponse:
            user_text = next((m.content for m in messages if m.role == "user"), "")
            wid = int(user_text.split("WORKER_ID=")[1].split()[0])
            tool_msgs = [m for m in messages if m.role == "tool"]
            if not tool_msgs:
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="process_macro_slice",
                            arguments={
                                "worker_id": wid,
                                "manifest_data": "$SOURCE_DATA:macro_manifest",
                            },
                        )
                    ],
                )
            return ModelResponse(content=f"worker_complete_{wid}", tool_calls=[])

    shared_agent = Agent(
        name="shared_macro_agent",
        tools=[process_macro_slice],
        model=MacroConcurrentModel(),
    )
    shared_agent.runner.inherited_source_data = {"macro_manifest": full_manifest}

    results = await asyncio.gather(
        *(
            shared_agent.run(f"WORKER_ID={i} process", worker_id=i)
            for i in range(num_workers)
        )
    )

    assert len(results) == num_workers
    assert len(received_checksums) == num_workers
    assert len(immutability_verified) == num_workers * 2
    assert all(immutability_verified)

    # Ensure every worker received the exact identical checksum
    import hashlib

    expected_hash = hashlib.sha256(full_manifest.encode()).hexdigest()
    for i in range(num_workers):
        assert results[i].content == f"worker_complete_{i}"
        assert received_checksums[i] == expected_hash
