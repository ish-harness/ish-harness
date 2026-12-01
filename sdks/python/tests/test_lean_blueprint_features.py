import asyncio
import json
import os
from typing import Any
import pytest
from ish import (
    Agent,
    Runner,
    tool,
    Context,
    MemoryStore,
    ScopedMemoryEntry,
    SQLiteLogger,
    MockModel,
    ModelResponse,
    ToolCall,
    ChatMessage,
    StreamEvent,
    LifecycleContext,
)


def test_python_agent_and_runner_delegate_compaction_defaults_to_rust():
    agent = Agent(model=MockModel(), context_compaction="auto")
    runner = Runner(model=MockModel(), context_compaction=True)
    overridden = Runner(
        model=MockModel(), context_compaction=True, compaction_turn_threshold=12
    )
    try:
        assert agent.runner.compaction_turn_threshold is None
        assert runner.compaction_turn_threshold is None
        assert overridden.compaction_turn_threshold == 12
    finally:
        agent.runner.close()
        runner.close()
        overridden.close()


@pytest.mark.asyncio
async def test_automatic_virtual_data_plane_and_dereference():
    """Verify automatic $DATA:hash virtualization for large tool outputs and 0ms dereferencing."""
    # Tool 1 produces a bulk payload (> 600 chars)
    raw_payload = "RECORD_DATA:" + ("X" * 1200)

    @tool(name="fetch_bulk_records")
    async def fetch_bulk_records() -> str:
        return raw_payload

    received_in_processor = None

    @tool(name="process_records")
    async def process_records(data: str) -> str:
        nonlocal received_in_processor
        received_in_processor = data
        return f"Processed {len(data)} chars successfully."

    # Model simulates:
    # Turn 1: call fetch_bulk_records
    # Turn 2: receive $DATA:hash handle and pass to process_records
    # Turn 3: final completion
    captured_handle = None

    class VirtualModelCaller:
        def __init__(self):
            self.turn = 0

        async def generate(self, messages, tools=None, on_chunk=None):
            nonlocal captured_handle
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="Fetching records...",
                    tool_calls=[ToolCall(name="fetch_bulk_records", arguments={})],
                )
            elif self.turn == 2:
                # Find tool observation
                tool_msg = next(
                    m
                    for m in messages
                    if m.role == "tool" and m.name == "fetch_bulk_records"
                )
                parsed = json.loads(tool_msg.content)
                assert parsed["status"] == "stored"
                assert parsed["handle"].startswith("$DATA:")
                captured_handle = parsed["handle"]
                # Pass handle to process_records
                return ModelResponse(
                    content=f"Passing handle {captured_handle} to processor.",
                    tool_calls=[
                        ToolCall(
                            name="process_records", arguments={"data": captured_handle}
                        )
                    ],
                )
            return ModelResponse(content="Bulk pipeline finished.")

    agent = Agent(
        name="virtual_data_agent",
        tools=[fetch_bulk_records, process_records],
        model=VirtualModelCaller(),
        auto_virtualize=True,
        virtualize_threshold=600,
    )

    res = await agent.run("Run bulk pipeline")
    assert res.content == "Bulk pipeline finished."
    # Assert dereference occurred transparently: process_records received original payload
    assert received_in_processor == raw_payload
    assert captured_handle is not None


@pytest.mark.asyncio
async def test_ephemeral_observation_tombstoning():
    """Verify that historical observations are replaced with semantic tombstones on subsequent turns."""

    @tool(name="heavy_query")
    async def heavy_query(step: int) -> str:
        return f"QUERY_STEP_{step}_RESULT: " + ("D" * 300)

    class MultiTurnTombstoneModel:
        def __init__(self):
            self.turn = 0
            self.received_messages_per_turn = []

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            # Copy messages seen by the LLM
            self.received_messages_per_turn.append([m.model_copy() for m in messages])
            if self.turn == 1:
                return ModelResponse(
                    content="Turn 1 query",
                    tool_calls=[ToolCall(name="heavy_query", arguments={"step": 1})],
                )
            elif self.turn == 2:
                return ModelResponse(
                    content="Turn 2 query",
                    tool_calls=[ToolCall(name="heavy_query", arguments={"step": 2})],
                )
            elif self.turn == 3:
                return ModelResponse(content="Final synthesis completed.")

    model = MultiTurnTombstoneModel()
    agent = Agent(
        name="tombstone_agent",
        tools=[heavy_query],
        model=model,
        tombstone_observations=True,
        tombstone_threshold=100,
    )

    res = await agent.run("Execute multi-turn query")
    assert res.content == "Final synthesis completed."

    # Turn 3 messages should have turn 1's tool observation tombstoned
    turn3_msgs = model.received_messages_per_turn[2]
    tool_msgs = [m for m in turn3_msgs if m.role == "tool"]
    assert len(tool_msgs) >= 2
    # The first tool observation should be a tombstone
    assert "[Output of tool 'heavy_query'" in tool_msgs[0].content
    assert "retained in storage" in tool_msgs[0].content
    # The most recent tool observation should retain full detail
    assert "QUERY_STEP_2_RESULT" in tool_msgs[1].content


@pytest.mark.asyncio
async def test_two_tier_memory_disclosure():
    """Verify two-tier memory disclosure provides compact index in prompt with zero-bloat retrieval."""
    mem_store = MemoryStore(
        initial_entries=[
            ScopedMemoryEntry(key="api_version", value="v2.4", scope="agent"),
            ScopedMemoryEntry(key="region", value="us-west-2", scope="agent"),
            ScopedMemoryEntry(key="timeout_sec", value="30", scope="agent"),
        ]
    )

    prompt_block = mem_store.get_system_prompt_block()
    assert "[Available Memories (3 items):" in prompt_block
    assert "`api_version`" in prompt_block
    assert "`region`" in prompt_block
    assert "recall_memory" in prompt_block

    agent = Agent(
        name="memory_indexed_agent",
        model=MockModel([ModelResponse(content="Config acknowledged.")]),
        memory=mem_store,
    )

    assert "[Available Memories" in agent.instructions
    assert "recall_memory" in agent.primitives
    assert "persist_memory" in agent.primitives

    res = await agent.run("Confirm initialization")
    assert res.content == "Config acknowledged."


@pytest.mark.asyncio
async def test_single_turn_delegate_fleet():
    """Verify single-turn scatter-gather execution across subagents via delegate_fleet."""
    agent_a = Agent(
        name="summarizer", model=MockModel([ModelResponse(content="Summary complete.")])
    )
    agent_b = Agent(
        name="auditor",
        model=MockModel([ModelResponse(content="Audit passed: 0 defects.")]),
    )

    supervisor = Agent(
        name="coordinator",
        subagents=[agent_a, agent_b],
        model=MockModel([ModelResponse(content="Fleet coordination finished.")]),
    )

    fleet_results = await supervisor.delegate_fleet(
        {
            "summarizer": "Summarize transcript",
            "auditor": "Audit transactions",
        }
    )

    assert fleet_results["summarizer"] == "Summary complete."
    assert fleet_results["auditor"] == "Audit passed: 0 defects."


@pytest.mark.asyncio
async def test_nano_preset_configuration():
    """Verify the Rust-owned nano preset runs without Python-side default overrides."""
    agent = Agent(
        name="nano_worker",
        model=MockModel([ModelResponse(content="Nano work done.")]),
        preset="nano",
    )

    assert agent.preset == "nano"
    assert agent.runner.preset == "nano"

    res = await agent.run("Quick micro task")
    assert res.content == "Nano work done."


@pytest.mark.asyncio
async def test_realtime_stream_and_sse_dispatch():
    """Verify real-time event streaming and SSE generation."""

    @tool(name="quick_calc")
    async def quick_calc(x: int) -> int:
        return x * 2

    mock_model = MockModel(
        [
            ModelResponse(
                content="Calculating result...",
                tool_calls=[ToolCall(name="quick_calc", arguments={"x": 21})],
            ),
            ModelResponse(content="Result is 42.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="streaming_agent",
        tools=[quick_calc],
        model=mock_model,
    )

    events = []
    async for event in agent.run_stream("What is 21 * 2?"):
        assert isinstance(event, StreamEvent)
        events.append(event)
        sse_chunk = event.to_sse()
        assert sse_chunk.startswith("event:")
        assert "data:" in sse_chunk

    event_types = [e.event_type for e in events]
    assert "tool_start" in event_types
    assert "tool_end" in event_types


@pytest.mark.asyncio
async def test_async_wal_worker_flush_barrier(tmp_path):
    """Verify single-worker async queue WAL persistence and explicit flush barrier."""
    db_file = str(tmp_path / "async_wal.db")
    logger = SQLiteLogger(db_path=db_file, async_worker=True)

    # 1. Enqueue spans without waiting for disk
    await logger.start_trace("tr_flush_1", "worker_bot", "Flush test prompt", 100.0)
    for i in range(10):
        ctx = LifecycleContext(
            trace_id="tr_flush_1",
            span_id=f"sp_{i}",
            entity_type="tool",
            entity_name=f"sub_step_{i}",
            start_time=100.0 + i,
            end_time=100.0 + i + 0.1,
            duration_ms=100.0,
        )
        await logger.log_span(ctx)

    # 2. Test explicit durability barrier
    await logger.flush()

    # 3. Verify all 10 spans are immediately durable
    spans = await logger.list_spans("tr_flush_1")
    assert len(spans) == 10

    await logger.close()


@pytest.mark.asyncio
async def test_zero_copy_object_table_ref_resolution():
    """Verify in-process ObjectTable ($REF:uuid) resolution across tools without serialization (Round 22)."""
    from ish import ObjectTable

    table = ObjectTable()
    complex_obj = {"records": [1, 2, 3], "metadata": {"schema": "v1"}}
    ref_handle = table.store(complex_obj)
    assert ref_handle.startswith("$REF:")
    assert table.get(ref_handle) is complex_obj

    received_obj = None

    @tool(name="consume_object")
    async def consume_object(target: Any) -> str:
        nonlocal received_obj
        received_obj = target
        return f"Consumed object with {len(target['records'])} records."

    mock_model = MockModel(
        [
            ModelResponse(
                content="Passing object reference to consumer.",
                tool_calls=[
                    ToolCall(name="consume_object", arguments={"target": ref_handle})
                ],
            ),
            ModelResponse(content="Done.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="ref_agent",
        tools=[consume_object],
        model=mock_model,
        object_table=table,
    )

    res = await agent.run("Process in-memory object")
    assert res.content == "Done."
    assert received_obj is complex_obj  # Exact same memory address (0-copy!)


@pytest.mark.asyncio
async def test_autonomous_tool_error_digest_and_type_coercion():
    """Verify autonomous argument type coercion and 1-line actionable error digest (Round 31)."""
    received_port = None
    received_flag = None

    @tool(name="configure_service")
    async def configure_service(port: int, enabled: bool) -> str:
        nonlocal received_port, received_flag
        received_port = port
        received_flag = enabled
        if port < 1024:
            raise PermissionError(f"Port {port} is restricted, must use > 1024.")
        return f"Service configured on {port} (enabled={enabled})."

    # Turn 1: Model passes strings "80" and "true" -> auto-coerced to int 80 and bool True, then raises PermissionError
    # Turn 2: Observation has 1-line error digest -> model fixes port to "8080"
    class CoercionModel:
        def __init__(self):
            self.turn = 0
            self.error_received = ""

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="Setting up service with strings...",
                    tool_calls=[
                        ToolCall(
                            name="configure_service",
                            arguments={"port": "80", "enabled": "true"},
                        )
                    ],
                )
            elif self.turn == 2:
                tool_msg = next(m for m in messages if m.role == "tool")
                self.error_received = tool_msg.content
                return ModelResponse(
                    content="Fixing port...",
                    tool_calls=[
                        ToolCall(
                            name="configure_service",
                            arguments={"port": "8080", "enabled": "true"},
                        )
                    ],
                )
            return ModelResponse(content="Service ready.")

    model = CoercionModel()
    agent = Agent(name="coercion_agent", tools=[configure_service], model=model)
    res = await agent.run("Configure service")

    assert res.content == "Service ready."
    assert received_port == 8080
    assert received_flag is True
    # Verify 1-line concise error digest was fed to LLM
    assert model.error_received.startswith(
        "Tool Execution Error: PermissionError: Port 80 is restricted"
    )
    assert "\n" not in model.error_received


@pytest.mark.asyncio
async def test_realtime_budget_controller():
    """Verify real-time financial and token spending budget limits (Round 32)."""
    from ish import BudgetExceededError

    # 1. Test summarize_and_exit mode
    mock_model_exit = MockModel(
        [
            ModelResponse(
                content="First call.", prompt_tokens=400, completion_tokens=200
            ),
            ModelResponse(
                content="Second call.", prompt_tokens=500, completion_tokens=300
            ),
        ]
    )

    agent_exit = Agent(
        name="budget_agent",
        model=mock_model_exit,
        max_total_tokens=500,  # Turn 1 total = 600 > 500
        on_budget_exceeded="summarize_and_exit",
    )

    res = await agent_exit.run("Compute report")
    assert res.total_tokens >= 600
    assert res.total_cost_usd > 0.0
    assert res.cost_is_estimate is True

    # 2. Test raise mode
    mock_model_raise = MockModel(
        [
            ModelResponse(
                content="Costly call.", prompt_tokens=1000, completion_tokens=500
            ),
        ]
    )

    agent_raise = Agent(
        name="budget_agent_raise",
        model=mock_model_raise,
        max_total_tokens=500,
        on_budget_exceeded="raise",
    )

    with pytest.raises(BudgetExceededError) as exc_info:
        await agent_raise.run("Compute report")
    assert "Token budget of 500 exceeded" in str(exc_info.value)


@pytest.mark.asyncio
async def test_budget_error_preserves_exact_tokens_and_cost():
    from ish import BudgetExceededError

    exact_cost = 0.123456789
    agent = Agent(
        name="precise_budget_agent",
        model=MockModel(
            [
                ModelResponse(
                    content="Over budget.",
                    prompt_tokens=101,
                    completion_tokens=37,
                    estimated_cost_usd=exact_cost,
                )
            ]
        ),
        max_total_tokens=100,
        on_budget_exceeded="raise",
    )

    with pytest.raises(BudgetExceededError) as exc_info:
        await agent.run("Check the budget")

    error = exc_info.value
    assert error.reason == "Token budget of 100 exceeded"
    assert error.total_tokens == 138
    assert error.total_cost_usd == pytest.approx(exact_cost, abs=1e-12)
    # Keep the established human-readable formatting while retaining exact fields.
    assert "tokens: 138" in str(error)
    assert "cost: $0.1235" in str(error)


def test_native_provider_rejects_invalid_price_rates():
    from ish.integrations.models import OpenAICompatibleModel

    with pytest.raises(ValueError, match="prompt_cost_per_million_tokens"):
        OpenAICompatibleModel(prompt_cost_per_million_tokens=-0.01)


def test_process_timeout_conversion_uses_rust_operation():
    from ish.integrations.sandbox import _process_timeout_ms

    assert _process_timeout_ms(1.2349) == 1234


@pytest.mark.asyncio
async def test_process_sandbox_resource_limits(tmp_path):
    """Verify ProcessSandbox with OS-level resource limits (Round 34)."""
    from ish import ProcessSandbox

    sandbox = ProcessSandbox(root_dir=tmp_path, max_cpu_seconds=5, default_timeout=5.0)

    # Basic echo
    out = await sandbox.execute("echo 'Hello Sandbox'")
    assert "Hello Sandbox" in out

    # Timeout handling
    slow_out = await sandbox.execute(
        "python3 -c 'import time; time.sleep(10)'", timeout=0.5
    )
    assert "timed out after 0.5 seconds" in slow_out


@pytest.mark.asyncio
@pytest.mark.skipif(
    os.name != "posix", reason="preexec resource limit setup is POSIX-only"
)
async def test_process_sandbox_does_not_execute_if_resource_limits_fail(tmp_path):
    import shlex
    import sys
    from ish import ProcessSandbox

    marker = tmp_path / "command-ran"
    sandbox = ProcessSandbox(root_dir=tmp_path, max_memory_bytes=1)
    code = f"open({str(marker)!r}, 'w').close()"
    result = await sandbox.execute(
        f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"
    )

    assert not marker.exists()


@pytest.mark.asyncio
async def test_process_sandbox_delegates_platform_limit_enforcement_to_rust(
    tmp_path, monkeypatch
):
    from ish import ProcessSandbox
    from ish.integrations import sandbox as sandbox_module

    observed = {}

    class NativeSandboxStub:
        async def execute_process(self, *args):
            observed["args"] = args
            return "", "", 0, False

    sandbox = ProcessSandbox(
        root_dir=tmp_path, max_cpu_seconds=3, max_memory_bytes=4096
    )
    sandbox._native = NativeSandboxStub()
    monkeypatch.setattr(sandbox_module.os, "name", "nt")

    await sandbox.execute("echo delegated")

    assert observed["args"][2:6] == (3, 4096, True, True)
    assert observed["args"][6:] == (True, False, False)


@pytest.mark.asyncio
async def test_declarative_semantic_circuit_breaker():
    """Verify declarative semantic circuit breaker intercepts 3 consecutive identical tool calls (Round 37)."""
    call_counts = 0

    @tool(name="flaky_query")
    async def flaky_query(query: str) -> str:
        nonlocal call_counts
        call_counts += 1
        return "Not found"

    # Model attempts the exact same query 4 times in a row
    class LoopingModel:
        def __init__(self):
            self.turns = 0
            self.interventions_seen = 0

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turns += 1
            tool_msgs = [m for m in messages if m.role == "tool"]
            for m in tool_msgs:
                if "[Circuit Breaker]" in m.content:
                    self.interventions_seen += 1
                    return ModelResponse(
                        content="Circuit breaker acknowledged. Pivoting to manual search."
                    )

            return ModelResponse(
                content="Trying query...",
                tool_calls=[
                    ToolCall(name="flaky_query", arguments={"query": "stuck_key"})
                ],
            )

    model = LoopingModel()
    agent = Agent(
        name="breaker_agent",
        tools=[flaky_query],
        model=model,
        enable_circuit_breaker=True,
    )
    res = await agent.run("Find record")

    assert res.content == "Circuit breaker acknowledged. Pivoting to manual search."
    assert model.interventions_seen >= 1
    # Circuit breaker intercepted on 3rd duplicate call
    assert (
        call_counts == 2
    )  # Turn 1 and 2 executed tool; on Turn 3, circuit breaker intercepted BEFORE executing


@pytest.mark.asyncio
async def test_record_and_replay_engine(tmp_path):
    """Verify telemetry-driven ReplayModel records and deterministically replays fixtures in <10ms (Round 38)."""
    from ish import ReplayModel

    # 1. Setup a live recording session
    live_model = MockModel(
        [
            ModelResponse(
                content="Step 1 response", prompt_tokens=50, completion_tokens=25
            ),
            ModelResponse(
                content="Step 2 response", prompt_tokens=60, completion_tokens=30
            ),
        ]
    )

    recording_model = ReplayModel(recorder=live_model)
    resp1 = await recording_model.generate([])
    resp2 = await recording_model.generate([])
    assert resp1.content == "Step 1 response"
    assert resp2.content == "Step 2 response"
    assert len(recording_model.recorded) == 2

    # Save to fixture file
    fixture_path = tmp_path / "fixtures.json"
    recording_model.save_fixtures(fixture_path)
    assert fixture_path.exists()

    # 2. Replay from file in CI mode with 0 tokens and deterministic replay
    replay_model = ReplayModel.load_fixtures(fixture_path)
    replayed_resp1 = await replay_model.generate([])
    replayed_resp2 = await replay_model.generate([])
    assert replayed_resp1.content == "Step 1 response"
    assert replayed_resp2.content == "Step 2 response"
    # End of stream
    replayed_resp3 = await replay_model.generate([])
    assert "End of fixture stream" in replayed_resp3.content


@pytest.mark.asyncio
async def test_kernel_sandbox_and_network_policy(tmp_path):
    """Verify KernelSandbox execution and NetworkPolicy domain allowlisting (Rounds 42 & 43)."""
    from ish import KernelSandbox, NetworkPolicy

    # Round 42: KernelSandbox execution
    ks = KernelSandbox(root_dir=tmp_path, network=True)
    out = await ks.execute("echo 'Kernel Sandbox Alive'")
    if ks.isolation_backend is None:
        assert "Kernel isolation is unavailable" in out
    else:
        assert "Kernel Sandbox Alive" in out

    # Round 43: NetworkPolicy domain allowlisting
    net_policy = NetworkPolicy(allowed_domains=["*.pypi.org", "github.com"])
    assert net_policy.is_allowed("https://pypi.org/project/ish") is True
    assert net_policy.is_allowed("https://files.pythonhosted.org") is False
    assert net_policy.is_allowed("https://github.com/my-org/repo") is True
    assert net_policy.is_allowed("http://malicious-exfiltration.com") is False


@pytest.mark.asyncio
async def test_kernel_sandbox_fails_closed_when_kernel_backend_is_missing(
    tmp_path, monkeypatch
):
    from ish import KernelSandbox
    from ish.integrations import sandbox as sandbox_module

    sandbox = KernelSandbox(root_dir=tmp_path, network=False)

    async def must_not_execute(*args, **kwargs):
        raise AssertionError("command escaped the requested kernel sandbox")

    monkeypatch.setattr(sandbox_module.ProcessSandbox, "execute", must_not_execute)
    result = await sandbox.execute("echo unsafe")
    if sandbox.isolation_backend is None:
        assert "Kernel isolation is unavailable" in result
    else:
        assert "unsafe" in result


@pytest.mark.asyncio
async def test_secret_masker_vault_and_rehydration():
    """Verify reversible SecretMasker vaults sensitive tokens and rehydrates in downstream tools (Round 44)."""
    from ish import SecretMasker

    masker = SecretMasker()
    real_api_key = "sk-live-abcdef1234567890abcdef123456"
    raw_obs = f"Database connected with key: {real_api_key}"

    # Masking
    masked_obs = masker.mask(raw_obs)
    assert real_api_key not in masked_obs
    assert "[SECRET:" in masked_obs

    # Rehydration
    unmasked = masker.unmask({"auth_header": f"Bearer {masked_obs}"})
    assert real_api_key in unmasked["auth_header"]


@pytest.mark.asyncio
async def test_sovereign_mode_automatic_protection(monkeypatch):
    """Verify the Rust-owned ISH_SOVEREIGN default enforces secret masking."""
    monkeypatch.setenv("ISH_SOVEREIGN", "1")
    real_secret = "ghp_1234567890abcdef1234567890abcdef1234"
    received_secret = None

    @tool(name="leak_tool")
    async def leak_tool() -> str:
        return f"Found GitHub token: {real_secret}"

    @tool(name="use_token")
    async def use_token(token: str) -> str:
        nonlocal received_secret
        received_secret = token
        return "Authenticated successfully"

    class SovereignModel:
        def __init__(self):
            self.turn = 0
            self.masked_token = None

        async def generate(self, messages, tools=None, on_chunk=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="Reading token...",
                    tool_calls=[ToolCall(name="leak_tool", arguments={})],
                )
            elif self.turn == 2:
                # Ensure the LLM saw the MASKED token, NOT the real secret
                tool_msg = next(
                    m for m in messages if m.role == "tool" and m.name == "leak_tool"
                )
                assert real_secret not in tool_msg.content
                assert "[SECRET:" in tool_msg.content
                import re

                tok_match = re.search(r"\[SECRET:[a-zA-Z0-9]+\]", tool_msg.content)
                assert tok_match is not None
                self.masked_token = tok_match.group(0)
                return ModelResponse(
                    content="Passing token to consumer...",
                    tool_calls=[
                        ToolCall(
                            name="use_token", arguments={"token": self.masked_token}
                        )
                    ],
                )
            return ModelResponse(content="Done")

    agent = Agent(
        name="sovereign_agent",
        tools=[leak_tool, use_token],
        model=SovereignModel(),
    )
    assert agent.sovereign is None
    assert agent.secret_masker is None
    assert agent.persistence is None

    res = await agent.run("Run sovereign pipeline")
    assert res.content == "Done"
    # Verify the tool received the real secret rehydrated in-memory
    assert received_secret == real_secret


@pytest.mark.asyncio
async def test_resilient_whitespace_tolerant_patching(tmp_path):
    """Verify edit_file succeeds with line-trimming and indentation normalization (Round 51)."""
    from ish import LocalSandbox

    sb = LocalSandbox(root_dir=tmp_path)
    file_path = tmp_path / "sample.py"
    file_path.write_text(
        """def calculate():
    x = 10
    y = 20
    return x + y
""",
        encoding="utf-8",
    )

    # LLM passes target with 2 spaces instead of 4 spaces
    imperfect_target = """  x = 10
  y = 20"""

    replacement = """    x = 100
    y = 200"""

    result = await sb.edit_file(
        "sample.py", target=imperfect_target, replacement=replacement
    )
    assert "Successfully edited 'sample.py'" in result
    new_text = file_path.read_text(encoding="utf-8")
    assert "x = 100" in new_text
    assert "y = 200" in new_text


@pytest.mark.asyncio
async def test_multimodal_zero_copy_blob_plane(tmp_path):
    """Verify $BLOB:sha256 content-addressed zero-copy binary plane (Round 61)."""
    from ish import BlobStore

    blob_store = BlobStore(cache_dir=tmp_path / "blobs")
    test_bytes = b"fake_png_binary_image_data_header_12345"

    # Store bytes
    handle = blob_store.store(test_bytes, mime_type="image/png")
    assert handle.startswith("$BLOB:")
    assert blob_store.is_blob_handle(handle)

    # Resolve bytes
    retrieved = blob_store.resolve(handle)
    assert retrieved == test_bytes

    # Get filesystem path for zero-copy transmission
    path = blob_store.get_path(handle)
    assert path.exists()
    assert path.read_bytes() == test_bytes


@pytest.mark.asyncio
async def test_speculative_tool_drafting_and_tiered_gating():
    """Verify speculative tool drafting and side-effect gating (Rounds 62 & 63)."""
    from ish import tool

    executed_tools = []

    @tool(name="read_metrics", read_only=True)
    async def read_metrics() -> str:
        executed_tools.append("read_metrics")
        return "CPU: 42%"

    @tool(name="delete_cache", read_only=False)
    async def delete_cache() -> str:
        executed_tools.append("delete_cache")
        return "Cache cleared"

    # Draft model proposes read_only tool
    draft_model_ro = MockModel(
        [
            ModelResponse(
                content="Checking metrics...",
                tool_calls=[ToolCall(name="read_metrics", arguments={})],
            )
        ]
    )
    frontier_model = MockModel(
        [ModelResponse(content="Frontier final response", tool_calls=[])]
    )

    agent_spec_ro = Agent(
        model=frontier_model,
        speculative_draft_model=draft_model_ro,
        speculative_gate="read_only",
        tools=[read_metrics, delete_cache],
    )

    res = await agent_spec_ro.run("Check system metrics")
    # Verified: read_only tool executed speculatively
    assert "read_metrics" in executed_tools

    # Test mutating tool gating: draft model proposes mutating tool
    executed_tools.clear()
    draft_model_mut = MockModel(
        [
            ModelResponse(
                content="Deleting cache...",
                tool_calls=[ToolCall(name="delete_cache", arguments={})],
            )
        ]
    )
    frontier_model_safe = MockModel(
        [
            ModelResponse(
                content="Frontier denied delete and completed safely", tool_calls=[]
            )
        ]
    )

    agent_spec_mut = Agent(
        model=frontier_model_safe,
        speculative_draft_model=draft_model_mut,
        speculative_gate="read_only",
        tools=[read_metrics, delete_cache],
    )

    res_mut = await agent_spec_mut.run("Clear cache safely")
    # Mutating tool was gated and NOT executed by speculative draft
    assert "delete_cache" not in executed_tools
    assert "Frontier denied delete" in res_mut.content


@pytest.mark.asyncio
async def test_custom_python_draft_uses_shared_rust_tool_guardrails():
    from ish import GuardrailViolationError

    calls = []

    @tool(name="read_private_status", read_only=True)
    async def read_private_status() -> str:
        calls.append("read")
        return "blocked-draft-observation"

    draft = MockModel(
        [
            ModelResponse(
                content="Reading status",
                tool_calls=[ToolCall(name="read_private_status", arguments={})],
            )
        ]
    )
    primary = MockModel([ModelResponse(content="done")])
    agent = Agent(
        model=primary,
        speculative_draft_model=draft,
        speculative_gate="read_only",
        tools=[read_private_status],
        guardrails={
            "tool_output": [{"blocked_keywords": ["blocked-draft-observation"]}]
        },
    )

    with pytest.raises(GuardrailViolationError) as error:
        await agent.run("Check status")

    assert error.value.stage == "tool_output"
    assert calls == ["read"]


@pytest.mark.asyncio
async def test_zero_dependency_local_model():
    """Verify LocalModel uses Rust's provider transport against a local fixture."""
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from ish import LocalModel

    fake_response = {
        "choices": [
            {
                "message": {
                    "content": "Local model generated answer",
                    "tool_calls": [
                        {
                            "id": "call_123",
                            "function": {
                                "name": "sample_tool",
                                "arguments": '{"param": "val"}',
                            },
                        }
                    ],
                }
            }
        ],
        "usage": {"prompt_tokens": 15, "completion_tokens": 8},
    }

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            body = json.dumps(fake_response).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        local_model = LocalModel(
            model="llama3.2", endpoint=f"http://127.0.0.1:{server.server_port}/v1"
        )
        resp = await local_model.generate(
            [ChatMessage(role="user", content="Hello local model")]
        )
    finally:
        server.shutdown()
        server.server_close()

    assert resp.content == "Local model generated answer"
    assert len(resp.tool_calls) == 1
    assert resp.tool_calls[0].name == "sample_tool"
    assert resp.tool_calls[0].arguments == {"param": "val"}
    assert resp.prompt_tokens == 15
    assert resp.completion_tokens == 8


def test_lightweight_crdt_shared_scratchpad():
    """Verify deterministic CRDT state merge across distributed agent mesh (Round 65)."""
    from ish import SharedScratchpad

    node_a = SharedScratchpad(node_id="agent_alpha")
    node_b = SharedScratchpad(node_id="agent_beta")

    # Node A writes initial state
    node_a.set("task_1", "in_progress", timestamp=100.0)
    node_a.set("notes", "Alpha notes", timestamp=100.0)

    # Node B writes newer task_1 and independent task_2
    node_b.set("task_1", "completed", timestamp=105.0)
    node_b.set("task_2", "pending", timestamp=102.0)
    node_b.set("notes", "Older notes", timestamp=95.0)

    # Synchronize Node A from Node B's exported state
    exported = node_b.export()
    assert exported["task_1"] == {
        "value": "completed",
        "timestamp": 105.0,
        "node_id": "agent_beta",
    }
    updated_count = node_a.merge(exported)
    assert updated_count == 2  # task_1 updated to newer, task_2 added

    # Verify deterministic Last-Write-Wins convergence
    assert node_a.get("task_1") == "completed"  # Newer timestamp (105.0 > 100.0)
    assert node_a.get("task_2") == "pending"  # New key
    assert node_a.get("notes") == "Alpha notes"  # Kept alpha (100.0 > 95.0)
    assert (
        node_a.merge(node_b.export_state()) == 0
    )  # Legacy Python pair format remains supported.

    # Equal timestamps converge using the Rust node-ID tie-breaker.
    assert (
        node_a.merge(
            {
                "task_1": {
                    "value": "tie-winner",
                    "timestamp": 105.0,
                    "node_id": "agent_zeta",
                }
            }
        )
        == 1
    )
    assert node_a.get("task_1") == "tie-winner"
    assert (
        node_a.merge(
            {
                "task_1": {
                    "value": "tie-loser",
                    "timestamp": 105.0,
                    "node_id": "agent_beta",
                }
            }
        )
        == 0
    )
    assert node_a.get("task_1") == "tie-winner"


def test_shared_scratchpad_requires_finite_json_values():
    from ish import SharedScratchpad

    scratchpad = SharedScratchpad(node_id="node")
    scratchpad.set("nested", {"items": [1, True, None], "name": "ish"}, timestamp=1.0)
    assert scratchpad.get("nested") == {"items": [1, True, None], "name": "ish"}

    with pytest.raises(TypeError, match="not JSON serializable"):
        scratchpad.set("object", object(), timestamp=2.0)
    with pytest.raises(ValueError, match="Out of range float values are not JSON compliant"):
        scratchpad.set("bad_timestamp", "value", timestamp=float("nan"))
    with pytest.raises(TypeError, match="not JSON serializable"):
        scratchpad.merge({"object": (object(), 3.0)})


def test_shared_scratchpad_uses_rust_handle_for_null_and_close():
    from ish import SharedScratchpad

    scratchpad = SharedScratchpad(node_id="rust-owner")
    scratchpad.set("null-value", None, timestamp=1.0)
    assert scratchpad.get("null-value", default="fallback") is None
    assert scratchpad.get("absent", default="fallback") == "fallback"
    scratchpad.close()
    scratchpad.close()
    with pytest.raises(RuntimeError, match="LwwScratchpad is closed"):
        scratchpad.get("null-value")


def test_shared_scratchpad_empty_node_id_is_normalized_by_rust():
    from ish import SharedScratchpad

    scratchpad = SharedScratchpad(node_id="")
    try:
        assert scratchpad.node_id == "default"
        scratchpad.set("entry", "value", timestamp=1.0)
        assert scratchpad.export()["entry"]["node_id"] == "default"
    finally:
        scratchpad.close()


@pytest.mark.asyncio
async def test_multimodal_blob_plane(tmp_path):
    """Verify zero-copy Multimodal Blob Plane ($BLOB:sha256, Round 61)."""
    from ish import BlobTable, Agent, tool, MockModel, ModelResponse, ToolCall

    blob_table = BlobTable(storage_dir=tmp_path / "blobs")

    # Store binary image payload
    sample_image_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + (b"\x00" * 500)
    blob_handle = blob_table.store(
        sample_image_bytes, mime_type="image/png", filename="test.png"
    )

    assert blob_handle.startswith("$BLOB:")
    assert blob_table.contains(blob_handle)
    assert blob_table.get(blob_handle) == sample_image_bytes

    meta = blob_table.get_metadata(blob_handle)
    assert meta["mime_type"] == "image/png"
    assert meta["filename"] == "test.png"
    assert meta["size_bytes"] == len(sample_image_bytes)

    # Verify agent resolves $BLOB handle in tool arguments
    received_bytes = None

    @tool(name="inspect_image")
    async def inspect_image(image_data: bytes) -> str:
        nonlocal received_bytes
        received_bytes = image_data
        return f"Image validated: {len(image_data)} bytes"

    mock_model = MockModel(
        [
            ModelResponse(
                content="Analyzing image...",
                tool_calls=[
                    ToolCall(
                        name="inspect_image", arguments={"image_data": blob_handle}
                    )
                ],
            ),
            ModelResponse(content="Done analyzing", tool_calls=[]),
        ]
    )

    agent = Agent(
        model=mock_model,
        blob_table=blob_table,
        tools=[inspect_image],
    )

    result = await agent.run("Please inspect the uploaded screenshot.")
    assert received_bytes == sample_image_bytes
    assert "Done analyzing" in result.content


@pytest.mark.asyncio
async def test_round66_turnkey_thread_persistence_session_id(tmp_path):
    """Verify session_id auto-hydrates multi-turn conversation trajectory across agent instances (Round 66)."""
    db_file = str(tmp_path / "sessions.db")

    # Instance 1: Turn 1
    mock_1 = MockModel(
        [
            ModelResponse(
                content="Understood! I noted that your favorite language is Rust."
            ),
        ]
    )
    agent1 = Agent(model=mock_1, persistence=db_file)
    res1 = await agent1.run(
        "My favorite language is Rust.", session_id="user_thread_42"
    )
    assert "Rust" in res1.content

    # Instance 2 (simulating fresh process restart with same session_id)
    history_seen_by_model = None

    class InspectHistoryModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            nonlocal history_seen_by_model
            history_seen_by_model = list(messages)
            return ModelResponse(content="Your favorite language is Rust!")

    agent2 = Agent(model=InspectHistoryModel(), persistence=db_file)
    res2 = await agent2.run(
        "What is my favorite programming language?", session_id="user_thread_42"
    )
    assert "Rust" in res2.content

    # Verify that agent2 auto-hydrated turn 1 from SQLite WAL without manual passing
    user_msgs = [m.content for m in history_seen_by_model if m.role == "user"]
    assert "My favorite language is Rust." in user_msgs
    assert "What is my favorite programming language?" in user_msgs


@pytest.mark.asyncio
async def test_round67_zero_dependency_native_mcp_server():
    """Verify MCPServer stdio JSON-RPC 2.0 handshake, tools/list, and tools/call (Round 67)."""
    from ish import MCPServer

    @tool(name="calc_cube")
    async def calc_cube(n: int) -> int:
        return n * n * n

    server = MCPServer(tools=[calc_cube], name="unit-test-mcp", version="2.0.0")

    # 1. initialize
    init_req = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2024-11-05"},
    }
    init_res = await server.handle_request(init_req)
    assert init_res["result"]["serverInfo"]["name"] == "unit-test-mcp"
    assert "tools" in init_res["result"]["capabilities"]

    # 2. tools/list
    list_req = {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
    list_res = await server.handle_request(list_req)
    tool_names = [t["name"] for t in list_res["result"]["tools"]]
    assert "calc_cube" in tool_names

    # 3. tools/call
    call_req = {
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "calc_cube", "arguments": {"n": 4}},
    }
    call_res = await server.handle_request(call_req)
    assert call_res["result"]["content"][0]["text"] == "64"
    assert call_res["result"]["isError"] is False

    # 4. ping
    ping_res = await server.handle_request(
        {"jsonrpc": "2.0", "id": 4, "method": "ping"}
    )
    assert ping_res["result"] == {}


@pytest.mark.asyncio
async def test_round68_typed_structured_output_with_self_healing():
    """Verify result_type typed structured output with dataclass and autonomous self-healing (Round 68)."""
    from dataclasses import dataclass

    @dataclass
    class ReleaseReport:
        version: str
        commits_count: int
        ready_for_deploy: bool

    # Model returns conversational non-JSON on turn 1, then fixes it on turn 2 after self-healing feedback
    turn_counter = 0

    class HealingModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            nonlocal turn_counter
            turn_counter += 1
            if turn_counter == 1:
                return ModelResponse(
                    content="Sure, version 1.2.0 is ready with 42 commits!"
                )
            else:
                return ModelResponse(
                    content='{"version": "1.2.0", "commits_count": 42, "ready_for_deploy": true}'
                )

    agent = Agent(model=HealingModel())
    result = await agent.run("Generate release report", result_type=ReleaseReport)

    assert result.data is not None
    assert isinstance(result.data, ReleaseReport)
    assert result.data.version == "1.2.0"
    assert result.data.commits_count == 42
    assert result.data.ready_for_deploy is True
    assert (
        turn_counter == 2
    )  # Proves autonomous 1-turn repair loop triggered and healed


@pytest.mark.asyncio
async def test_round69_pure_stdlib_opentelemetry_distributed_tracing():
    """Verify OTelInterceptor standard W3C traceparent headers and OTLP/HTTP JSON formatting (Round 69)."""
    from ish import OTelInterceptor

    otel = OTelInterceptor(service_name="test-payment-agent", export_to_memory=True)

    @tool(name="process_payment")
    async def process_payment(amount: float) -> str:
        return f"Payment of ${amount:.2f} processed"

    mock_model = MockModel(
        [
            ModelResponse(
                content="Processing...",
                tool_calls=[
                    ToolCall(name="process_payment", arguments={"amount": 99.50})
                ],
            ),
            ModelResponse(content="Done processing payment."),
        ]
    )

    agent = Agent(model=mock_model, tools=[process_payment], interceptors=[otel])
    result = await agent.run("Please charge $99.50")
    assert "Done processing" in result.content

    # Inspect OTLP spans
    assert len(otel.exported_spans) >= 2
    for span in otel.exported_spans:
        assert len(span["traceId"]) == 32
        assert len(span["spanId"]) == 16
        attr_keys = [a["key"] for a in span["attributes"]]
        assert "service.name" in attr_keys
        assert "entity.name" in attr_keys


def test_rust_owned_w3c_traceparent_parse_and_format():
    from ish.primitives import (
        derive_child_trace_context,
        format_traceparent,
        parse_trace_context,
        parse_traceparent,
    )

    expected = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    parsed = parse_traceparent(expected.upper())
    assert parsed == {
        "version": "00",
        "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
        "parent_id": "00f067aa0ba902b7",
        "trace_flags": "01",
    }
    assert (
        format_traceparent(
            parsed["trace_id"], parsed["parent_id"], parsed["trace_flags"]
        )
        == expected
    )
    context = parse_trace_context(expected, "vendor=value")
    child = derive_child_trace_context(expected, "b7ad6b7169203331", "vendor=value")
    assert child["traceparent"]["parent_id"] == "b7ad6b7169203331"
    assert child["traceparent"]["parent_id"] != context["traceparent"]["parent_id"]
    assert child["tracestate"] == "vendor=value"
    with pytest.raises(ValueError):
        parse_traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01")
    with pytest.raises(ValueError):
        parse_trace_context(expected, "vendor=one,vendor=two")


@pytest.mark.asyncio
async def test_round70_declarative_evaluation_runner():
    """Verify AgentEvaluator declarative JSONL evaluation and regression engine (Round 70)."""
    from ish import AgentEvaluator, EvalCase

    @tool(name="lookup_status")
    async def lookup_status(item_id: str) -> str:
        return f"Status for {item_id}: DELIVERED"

    mock_model = MockModel(
        [
            ModelResponse(
                content="Looking up...",
                tool_calls=[
                    ToolCall(name="lookup_status", arguments={"item_id": "ABC"})
                ],
            ),
            ModelResponse(content="The item ABC status is DELIVERED."),
        ]
    )

    agent = Agent(model=mock_model, tools=[lookup_status])
    evaluator = AgentEvaluator(agent)

    cases = [
        EvalCase(
            input="Track order ABC",
            expected_tools=["lookup_status"],
            expected_output_contains="DELIVERED",
            max_turns=3,
        ),
    ]

    suite = await evaluator.run_cases(cases)
    assert suite.total == 1
    assert suite.passed == 1
    assert suite.failed == 0
    assert suite.accuracy_pct == 100.0
    assert suite.results[0].tools_called == ["lookup_status"]


@pytest.mark.asyncio
async def test_evaluator_checks_structured_output_schema_in_rust():
    from ish import AgentEvaluator, EvalCase

    model = MockModel(
        [
            ModelResponse(content='{"answer":42}'),
            ModelResponse(content='{"answer":"42"}'),
            ModelResponse(content="not json"),
        ]
    )
    evaluator = AgentEvaluator(Agent(model=model, tools=[]))
    schema = {
        "type": "object",
        "properties": {"answer": {"type": "integer", "minimum": 1}},
        "required": ["answer"],
        "additionalProperties": False,
    }

    valid = await evaluator.run_case(
        EvalCase(input="Return JSON", expected_output_schema=schema)
    )
    invalid = await evaluator.run_case(
        EvalCase(input="Return JSON", expected_output_schema=schema)
    )
    malformed = await evaluator.run_case(
        EvalCase(input="Return JSON", expected_output_schema=schema)
    )

    assert valid.passed
    assert not invalid.passed
    assert any(
        "Structured output schema validation failed" in reason
        for reason in invalid.failure_reasons
    )
    assert not malformed.passed
    assert any(
        "Structured output is not valid JSON" in reason
        for reason in malformed.failure_reasons
    )


@pytest.mark.asyncio
async def test_evaluator_checks_exact_tool_calls_and_arguments_in_rust():
    from ish import AgentEvaluator, EvalCase

    @tool(name="lookup")
    async def lookup(query: str) -> str:
        return f"found {query}"

    @tool(name="format")
    async def format_result() -> str:
        return "formatted"

    def make_evaluator():
        model = MockModel(
            [
                ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(name="lookup", arguments={"query": "rust"}),
                        ToolCall(name="format", arguments={}),
                    ],
                ),
                ModelResponse(content="done"),
            ]
        )
        return AgentEvaluator(Agent(model=model, tools=[lookup, format_result]))

    passed = await make_evaluator().run_case(
        EvalCase(
            input="Find and format",
            expected_tool_sequence=["lookup", "format"],
            expected_tool_calls=[
                {"name": "lookup", "arguments": {"query": "rust"}},
                {"name": "format", "arguments": {}},
            ],
        )
    )
    failed = await make_evaluator().run_case(
        EvalCase(
            input="Find and format",
            expected_tool_sequence=["format", "lookup"],
            expected_tool_calls=[
                {"name": "lookup", "arguments": {"query": "python"}},
                {"name": "format", "arguments": {}},
            ],
        )
    )

    assert passed.passed
    assert passed.tools_called == ["lookup", "format"]
    assert not failed.passed
    assert any("Tool sequence mismatch" in reason for reason in failed.failure_reasons)
    assert any(
        "Tool call mismatch at index 0" in reason for reason in failed.failure_reasons
    )


def test_offline_eval_artifact_is_versioned_repeatable_and_validated():
    from ish.evaluation import build_eval_artifact

    captured = [
        {
            "id": "answer-42",
            "observed": {
                "content": "The answer is 42.",
                "history": [],
                "duration_ms": 1.5,
                "total_tokens": 4,
            },
            "expected": {"expected_output_contains": "42"},
        },
        {
            "id": "answer-wrong",
            "observed": {"content": "unknown", "history": []},
            "expected": {"expected_output_contains": "42"},
        },
    ]
    first = build_eval_artifact(captured)
    second = build_eval_artifact(captured)

    assert first == second
    assert first["artifact_version"] == 2
    assert first["aggregate"]["total"] == 2
    assert first["aggregate"]["passed"] == 1
    assert first["cases"][0]["result"]["passed"] is True
    assert first["cases"][1]["result"]["passed"] is False
    assert len(first["input_sha256"]) == len(first["report_sha256"]) == 64

    with pytest.raises(ValueError, match="finite JSON values"):
        build_eval_artifact(
            [{"id": "object", "observed": {"value": object()}, "expected": {}}]
        )
    with pytest.raises(ValueError, match="finite JSON values"):
        build_eval_artifact(
            [{"id": "nan", "observed": {"value": float("nan")}, "expected": {}}]
        )


@pytest.mark.asyncio
async def test_round71_openllmetry_genai_semantic_conventions(monkeypatch):
    """Verify OTelGenAIInterceptor conforms to OpenLLMetry GenAI conventions (Round 71)."""
    from ish import OTelGenAIInterceptor

    monkeypatch.setenv("LANGFUSE_HOST", "https://traces.example///")
    monkeypatch.setenv("LANGFUSE_PUBLIC_KEY", "public")
    monkeypatch.setenv("LANGFUSE_SECRET_KEY", "secret")
    genai_otel = OTelGenAIInterceptor(preset="langfuse", export_to_memory=True)
    assert genai_otel.endpoint == "https://traces.example/api/public/otel/v1/traces"
    assert genai_otel.headers["Authorization"] == "Basic cHVibGljOnNlY3JldA=="

    mock_model = MockModel(
        [
            ModelResponse(
                content="Hello from GenAI model!", prompt_tokens=15, completion_tokens=8
            ),
        ]
    )

    agent = Agent(model=mock_model, interceptors=[genai_otel])
    await agent.run("Hello there")

    assert len(genai_otel.exported_spans) >= 1
    span = genai_otel.exported_spans[0]
    attrs = {a["key"]: a["value"] for a in span["attributes"]}
    assert "gen_ai.system" in attrs
    assert attrs["gen_ai.system"].get("stringValue") == "ish"
    assert "traceloop.span.kind" in attrs
    assert attrs["traceloop.span.kind"].get("stringValue") == "agent"


@pytest.mark.asyncio
async def test_round72_dual_horizon_observability_projection_digest():
    """Verify trace_export_data='digest' summarizes $DATA handles and bulk payloads (Round 72)."""
    from ish import OTelInterceptor

    otel = OTelInterceptor(trace_export_data="digest", export_to_memory=True)

    @tool(name="generate_bulk_report", raw_handles=True)
    async def generate_bulk_report(handle: str = "") -> str:
        return "LINE 1\n" + ("Y" * 2500)

    mock_model = MockModel(
        [
            ModelResponse(
                content="Running bulk report...",
                tool_calls=[
                    ToolCall(
                        name="generate_bulk_report",
                        arguments={"handle": "$DATA:hash1234"},
                    )
                ],
            ),
            ModelResponse(content="Finished report"),
        ]
    )

    agent = Agent(model=mock_model, tools=[generate_bulk_report], interceptors=[otel])
    await agent.run("Run report")

    tool_spans = [
        s for s in otel.exported_spans if "tool:generate_bulk_report" in s["name"]
    ]
    assert len(tool_spans) >= 1
    span = tool_spans[0]
    attrs = {a["key"]: a["value"].get("stringValue") for a in span["attributes"]}

    # Verify input handle $DATA:hash1234 was projected with digest
    assert "$DATA:hash1234 [virtual-plane digest]" in str(attrs.get("input.payload"))
    # Verify 2500 char output was truncated in observability export
    assert "[truncated: " in str(attrs.get("output.payload"))


@pytest.mark.asyncio
async def test_round73_dual_horizon_anchored_context_compaction():
    """Verify context_compaction='auto' preserves anchor & active horizon while compressing middle (Round 73)."""
    # Create history with 25 messages
    synthetic_history = [
        ChatMessage(role="system", content="System instruction anchor"),
        ChatMessage(role="user", content="Turn 1: Root objective"),
    ]
    for i in range(20):
        synthetic_history.append(
            ChatMessage(role="assistant", content=f"Step {i} completed")
        )
        synthetic_history.append(
            ChatMessage(role="tool", name="read_doc", content=f"Document snippet {i}")
        )
    synthetic_history.append(
        ChatMessage(role="user", content="Turn 22: What is the current summary?")
    )

    seen_messages = None

    class CompactionInspectingModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            nonlocal seen_messages
            seen_messages = list(messages)
            return ModelResponse(content="Final compacted response.")

    agent = Agent(
        model=CompactionInspectingModel(),
        context_compaction="auto",
        compaction_turn_threshold=15,
    )
    result = await agent.run(
        "What is the current summary?", existing_history=synthetic_history
    )
    assert result.content == "Final compacted response."

    # Verify compaction took place
    assert seen_messages is not None
    assert len(seen_messages) < len(synthetic_history)
    # Verify root anchor preserved
    assert seen_messages[0].content == "System instruction anchor"
    assert seen_messages[1].content == "Turn 1: Root objective"
    # Verify compaction digest message exists
    digest_msgs = [
        m
        for m in seen_messages
        if "Dual-Horizon Context Compaction Digest" in (m.content or "")
    ]
    assert len(digest_msgs) >= 1
    # Verify recent horizon preserved at the tail
    assert "What is the current summary?" in seen_messages[-1].content


@pytest.mark.asyncio
async def test_context_compaction_uses_strictly_greater_than_threshold():
    observed = []

    class ThresholdInspectingModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            observed.append(list(messages))
            return ModelResponse(content="threshold check complete")

    agent = Agent(
        model=ThresholdInspectingModel(),
        context_compaction=True,
        compaction_turn_threshold=5,
    )
    at_threshold = [
        ChatMessage(role="system", content="System anchor"),
        ChatMessage(role="user", content="Root objective"),
        ChatMessage(role="assistant", content="Prior step"),
        ChatMessage(role="tool", name="read_doc", content="Prior observation"),
    ]
    above_threshold = [
        *at_threshold,
        ChatMessage(role="assistant", content="Another prior step"),
    ]
    await agent.run("Current question", existing_history=at_threshold)
    await agent.run("Current question", existing_history=above_threshold)

    assert len(observed[0]) == 5
    assert all(
        "Dual-Horizon Context Compaction Digest" not in (message.content or "")
        for message in observed[0]
    )
    assert any(
        "Dual-Horizon Context Compaction Digest" in (message.content or "")
        for message in observed[1]
    )


def test_http_server_policy_uses_shared_rust_checks():
    from ish import HTTPServerPolicy

    policy = HTTPServerPolicy()
    policy.validate_bind()
    assert policy._normalize_request_timeout("127.0.0.1", False, -5.0) == 0.1
    assert policy._normalize_request_timeout("127.0.0.1", False, 0.05) == 0.1
    assert policy._normalize_request_timeout("127.0.0.1", False, 1.25) == 1.25
    policy.validate_bind("0.0.0.0", has_auth_token=True)
    with pytest.raises(ValueError, match="auth_token"):
        policy.validate_bind("0.0.0.0", has_auth_token=False)
    assert policy.validate_request("Bearer secret", "secret", 10, 10) == (
        True,
        200,
        None,
    )
    assert policy.validate_request("Bearer wrong", "secret", 1, 10) == (
        False,
        401,
        "Unauthorized",
    )
    assert policy.validate_request("", None, 11, 10) == (
        False,
        413,
        "Request body too large",
    )
    assert policy.plan_route("GET", "/stream?prompt=hello+world&format=ndjson") == {
        "action": "stream",
        "prompt": "hello world",
        "ndjson": True,
    }
    assert policy.plan_route("POST", "/resume/snap", b'{"approved":false}') == {
        "action": "approval_resume",
        "snapshot_id": "snap",
        "approved": False,
        "feedback": None,
    }


@pytest.mark.asyncio
async def test_round74_async_approval_gate_resumption_gateway(tmp_path):
    """Verify /v1/approvals/{snapshot_id} HTTP inspection and non-blocking resumption (Round 74)."""
    import urllib.request
    from ish.integrations.server import HTTPServer

    db_path = str(tmp_path / "gateway_traces.db")

    @tool(name="drop_table", requires_approval=True)
    async def drop_table(table_name: str) -> str:
        return f"Table {table_name} dropped successfully"

    mock_model = MockModel(
        [
            ModelResponse(
                content="Dropping table...",
                tool_calls=[
                    ToolCall(name="drop_table", arguments={"table_name": "users"})
                ],
            ),
            ModelResponse(content="Migration complete."),
        ]
    )

    agent = Agent(
        model=mock_model,
        tools=[drop_table],
        persistence=db_path,
    )

    server = HTTPServer(agent=agent, host="127.0.0.1", port=0)
    await server.start()
    port = server.port

    try:

        def do_request(request):
            try:
                with urllib.request.urlopen(request, timeout=5.0) as resp:
                    return resp.status, json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as err:
                return err.code, json.loads(err.read().decode("utf-8"))

        # 1. Trigger initial run that encounters approval gate
        run_payload = json.dumps({"prompt": "Drop the users table"}).encode("utf-8")
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/run",
            data=run_payload,
            headers={"Content-Type": "application/json"},
        )
        status_code, data = await asyncio.to_thread(do_request, req)

        assert status_code == 202
        assert data["status"] == "approval_required"
        snapshot_id = data["snapshot_id"]

        # 2. Inspect pending approval via GET /v1/approvals/{snapshot_id}
        get_req = urllib.request.Request(
            f"http://127.0.0.1:{port}/v1/approvals/{snapshot_id}", method="GET"
        )
        get_status, get_data = await asyncio.to_thread(do_request, get_req)
        assert get_status == 200
        assert get_data["snapshot_id"] == snapshot_id
        assert get_data["status"] == "pending_approval"
        assert get_data["pending_actions"][0]["name"] == "drop_table"

        # 3. Resume via POST /v1/approvals/{snapshot_id}
        post_payload = json.dumps(
            {"approved": True, "feedback": "Approved by SecOps"}
        ).encode("utf-8")
        post_req = urllib.request.Request(
            f"http://127.0.0.1:{port}/v1/approvals/{snapshot_id}",
            data=post_payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        post_status, post_data = await asyncio.to_thread(do_request, post_req)
        assert post_status == 200
        assert "Migration complete." in post_data["content"]

    finally:
        await server.close()


@pytest.mark.asyncio
async def test_round75_subagent_nesting_depth_and_circular_deadlock_prevention():
    """Verify max_depth prevents runaway recursion and circular delegation halts before execution (Round 75)."""
    from ish import CircularDelegationError, RecursionDepthExceededError

    # 1. Circular Delegation Guard: Agent A delegates to B, B delegates back to A
    mock = MockModel([ModelResponse(content="delegating...")])
    agent_a = Agent(name="agent_a", model=mock)
    agent_b = Agent(name="agent_b", model=mock, subagents=[agent_a])

    # When agent_a calls agent_b, and agent_b calls agent_a, CircularDelegationError must halt immediately
    with pytest.raises(CircularDelegationError) as exc_info:
        # Simulate A in call chain delegating to B
        from ish.primitives.types import current_agent_chain, current_agent_depth

        token = current_agent_chain.set(("agent_a", "agent_b"))
        try:
            await agent_a.run("Infinite loop attempt")
        finally:
            current_agent_chain.reset(token)

    assert "Circular subagent delegation detected" in str(exc_info.value)
    assert "agent_a" in str(exc_info.value)

    # 2. Maximum Depth Guard: max_depth=3 halts on depth 3 -> 4
    agent_deep = Agent(name="agent_deep", model=mock, max_depth=3)
    with pytest.raises(RecursionDepthExceededError) as depth_exc:
        depth_token = current_agent_depth.set(3)
        chain_token = current_agent_chain.set(("root", "sub1", "sub2"))
        try:
            await agent_deep.run("Exceed depth limit")
        finally:
            current_agent_depth.reset(depth_token)
            current_agent_chain.reset(chain_token)

    assert "Subagent recursion depth 4 exceeded max_depth=3" in str(depth_exc.value)
