from ish.primitives.runner import RunnerOptions
from ish import AgentRequest
from mock_model import host_model, host_of, with_request, MockModel
import asyncio
import json
import os
from typing import Any
import pytest
from ish.errors import InvalidArgumentError, IshError
from ish import (
    Agent,
    Runner,
    tool,
    ContextStore,
    MemoryStore,
    PersistenceStore,
    ModelResponse,
    ToolCall,
    ChatMessage,
    StreamEvent,
    LifecycleContext,
)


def test_python_agent_and_runner_delegate_compaction_defaults_to_rust():
    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()))))
    runner = Runner(RunnerOptions(model_provider=host_model(MockModel()), context_compaction=True))
    overridden = Runner(
        RunnerOptions(model_provider=host_model(MockModel()), context_compaction=True, compaction_turn_threshold=12)
    )
    try:
        assert agent.runner.compaction_turn_threshold is None
        assert runner.compaction_turn_threshold is None
        assert overridden.compaction_turn_threshold == 12
    finally:
        runner.close()
        overridden.close()


@pytest.mark.asyncio
async def test_automatic_virtual_data_plane_and_dereference():
    """Verify automatic $DATA:hash virtualization for large tool outputs and 0ms dereferencing."""
    # Tool 1 produces a bulk payload (> 600 chars)
    raw_payload = "RECORD_DATA:" + ("X" * 1200)

    @tool(name='fetch_bulk_records', description='Test helper for fetch_bulk_records.')
    async def fetch_bulk_records() -> str:
        return raw_payload

    received_in_processor = None

    @tool(name='process_records', description='Test helper for process_records.')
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

        async def generate_async(self, messages, tools=None, chunks=None):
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

    agent = Agent(request=AgentRequest(
        agent_name="virtual_data_agent",
        tools=[fetch_bulk_records, process_records],
        model_provider=host_model(VirtualModelCaller()),
        auto_virtualize=True,
        virtualize_threshold=600,
    ))

    res = await agent.run_async("Run bulk pipeline")
    assert res.content == "Bulk pipeline finished."
    # Assert dereference occurred transparently: process_records received original payload
    assert received_in_processor == raw_payload
    assert captured_handle is not None


@pytest.mark.asyncio
async def test_ephemeral_observation_tombstoning():
    """Verify that historical observations are replaced with semantic tombstones on subsequent turns."""

    @tool(name='heavy_query', description='Test helper for heavy_query.')
    async def heavy_query(step: int) -> str:
        return f"QUERY_STEP_{step}_RESULT: " + ("D" * 300)

    class MultiTurnTombstoneModel:
        def __init__(self):
            self.turn = 0
            self.received_messages_per_turn = []

        async def generate_async(self, messages, tools=None, chunks=None):
            self.turn += 1
            # Copy messages seen by the LLM
            self.received_messages_per_turn.append([type(m)(m) for m in messages])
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
    agent = Agent(request=AgentRequest(
        agent_name="tombstone_agent",
        tools=[heavy_query],
        model_provider=host_model(model),
        tombstone_observations=True,
        tombstone_threshold=100,
    ))

    res = await agent.run_async("Execute multi-turn query")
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
    mem_store = MemoryStore()
    mem_store.store("api_version", "v2.4", scope="agent")
    mem_store.store("region", "us-west-2", scope="agent")
    mem_store.store("timeout_sec", "30", scope="agent")

    prompt_block = mem_store.get_system_prompt_block()
    assert "[Available Memories (3 items):" in prompt_block
    assert "`api_version`" in prompt_block
    assert "`region`" in prompt_block
    assert "recall_memory" in prompt_block

    agent = host_of(Agent(request=AgentRequest(
        agent_name="memory_indexed_agent",
        model_provider=host_model(MockModel([ModelResponse(content="Config acknowledged.")])),
        instructions=prompt_block,
        tools=mem_store.agent_tools(),
    )))

    assert agent.instructions == prompt_block
    assert "recall_memory" in agent.primitives
    assert "persist_memory" in agent.primitives

    res = await agent.run_async("Confirm initialization")
    assert res.content == "Config acknowledged."


@pytest.mark.asyncio


@pytest.mark.asyncio
async def test_nano_preset_configuration():
    """Verify the Rust-owned nano preset runs without Python-side default overrides."""
    agent = host_of(Agent(request=AgentRequest(
        agent_name="nano_worker",
        model_provider=host_model(MockModel([ModelResponse(content="Nano work done.")])),
        preset="nano",
    )))

    assert agent.preset == "nano"
    assert agent.runner.preset == "nano"

    res = await agent.run_async("Quick micro task")
    assert res.content == "Nano work done."


@pytest.mark.asyncio
async def test_realtime_stream_and_sse_dispatch():
    """Verify real-time event streaming and SSE generation."""

    @tool(name='quick_calc', description='Test helper for quick_calc.')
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

    agent = Agent(request=AgentRequest(
        agent_name="streaming_agent",
        tools=[quick_calc],
        model_provider=host_model(mock_model),
    ))

    events = []
    async for event in agent.stream_async("What is 21 * 2?"):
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
    logger = PersistenceStore(path=db_file, mode="Tiered")

    # 1. Enqueue spans without waiting for disk
    logger.start_trace(trace_id="tr_flush_1", agent_name="worker_bot", input_prompt="Flush test prompt")
    for i in range(10):
        logger.log_span(
            f"sp_{i}", "tr_flush_1", f"sub_step_{i}", entity_type="tool", duration_ms=100.0
        )

    # 2. Test explicit durability barrier
    logger.flush()

    # 3. Verify all 10 spans are immediately durable
    spans = logger.list_spans("tr_flush_1")
    assert len(spans) == 10

    logger.close()


@pytest.mark.asyncio
async def test_native_object_table_ref_resolution():
    """Verify Rust-backed ObjectTable handle resolution across tools."""
    from ish import ObjectTable

    table = ObjectTable()
    complex_obj = b'{"records": [1, 2, 3], "metadata": {"schema": "v1"}}'
    ref_handle = table.store(bytes=list(complex_obj))
    assert ref_handle.startswith("$DATA:")
    assert table.get(ref_handle)["bytes"] == list(complex_obj)
    assert table.get_string(ref_handle) == complex_obj.decode("utf-8")

    received_obj = None

    @tool(name='consume_object', description='Test helper for consume_object.')
    async def consume_object(target: bytes) -> str:
        nonlocal received_obj
        received_obj = target
        return f"Consumed object with {len(target)} bytes."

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

    agent = Agent(request=AgentRequest(
        agent_name="ref_agent",
        tools=[consume_object],
        model_provider=host_model(mock_model),
        object_table_handle=table,
    ))

    res = await agent.run_async("Process in-memory object")
    assert res.content == "Done."
    assert received_obj == complex_obj.decode("utf-8")


@pytest.mark.asyncio
async def test_tool_callback_error_is_shown_to_the_model_and_the_run_continues():
    """A tool exception reaches the model as a one-line Rust-formatted digest; the run continues (as in 0.1.0)."""
    received_port = None
    received_flag = None

    @tool(name='configure_service', description='Test helper for configure_service.')
    async def configure_service(port: int, enabled: bool) -> str:
        nonlocal received_port, received_flag
        received_port = port
        received_flag = enabled
        if port < 1024:
            raise PermissionError(f"Port {port} is restricted, must use > 1024.")
        return f"Service configured on {port} (enabled={enabled})."

    class ScriptedModel:
        def __init__(self):
            self.turn = 0
            self.error_received = ""

        async def generate_async(self, messages, tools=None, chunks=None):
            self.turn += 1
            if self.turn == 1:
                return ModelResponse(
                    content="Setting up service...",
                    tool_calls=[
                        ToolCall(
                            name="configure_service",
                            arguments={"port": 80, "enabled": True},
                        )
                    ],
                )
            self.error_received = next(m for m in messages if m.role == "tool").content
            return ModelResponse(content="Service ready.")

    model = ScriptedModel()
    agent = Agent(request=AgentRequest(agent_name="error_agent", tools=[configure_service], model_provider=host_model(model)))
    result = await agent.run_async("Configure service")
    assert result.content == "Service ready."
    assert received_port == 80
    assert received_flag is True
    assert model.turn == 2
    assert model.error_received == "Error executing tool 'configure_service': Port 80 is restricted, must use > 1024."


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

    agent_exit = Agent(request=AgentRequest(
        agent_name="budget_agent",
        model_provider=host_model(mock_model_exit),
        max_total_tokens=500,  # Turn 1 total = 600 > 500
        on_budget_exceeded="summarize_and_exit",
    ))

    res = await agent_exit.run_async("Compute report")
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

    agent_raise = Agent(request=AgentRequest(
        agent_name="budget_agent_raise",
        model_provider=host_model(mock_model_raise),
        max_total_tokens=500,
        on_budget_exceeded="raise",
    ))

    with pytest.raises(BudgetExceededError) as exc_info:
        await agent_raise.run_async("Compute report")
    assert "Token budget of 500 exceeded" in str(exc_info.value)


@pytest.mark.asyncio
async def test_budget_error_preserves_exact_tokens_and_cost():
    from ish import BudgetExceededError

    exact_cost = 0.123456789
    agent = Agent(request=AgentRequest(
        agent_name="precise_budget_agent",
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    content="Over budget.",
                    prompt_tokens=101,
                    completion_tokens=37,
                    estimated_cost_usd=exact_cost,
                )
            ]
        )),
        max_total_tokens=100,
        on_budget_exceeded="raise",
    ))

    with pytest.raises(BudgetExceededError) as exc_info:
        await agent.run_async("Check the budget")

    error = exc_info.value
    assert error.reason == "Token budget of 100 exceeded"
    assert error.total_tokens == 138
    assert error.total_cost_usd == pytest.approx(exact_cost, abs=1e-12)
    # Keep the established human-readable formatting while retaining exact fields.
    assert "tokens: 138" in str(error)
    assert "cost: $0.1235" in str(error)


def test_native_provider_rejects_invalid_price_rates():
    from ish import IshClient
    from ish.errors import IshError

    with pytest.raises(IshError, match="prompt_cost_per_million_tokens must be non-negative"):
        IshClient().model_provider_normalize(provider="openai_chat", prompt_cost_per_million_tokens=-0.01)


@pytest.mark.asyncio
async def test_process_sandbox_resource_limits(tmp_path):
    """Verify ProcessSandbox with OS-level resource limits (Round 34)."""
    from ish import ProcessSandbox

    import sys

    sandbox = ProcessSandbox(root_dir=tmp_path, max_cpu_seconds=5, default_timeout=5.0)
    if sys.platform == "win32":
        # Rust has no CPU limit on Windows and refuses an explicit one instead of ignoring it.
        with pytest.raises(IshError, match="process resource limits are unavailable"):
            await sandbox.execute("echo Hello Sandbox")
        return

    # Basic echo
    out = await sandbox.execute("echo Hello Sandbox")
    assert "Hello Sandbox" in out

    # Timeout handling
    slow_out = await sandbox.execute(
        f'{sys.executable} -c "import time; time.sleep(10)"', timeout=0.5
    )
    assert "timed out after 0.5 seconds" in slow_out


@pytest.mark.asyncio
async def test_process_sandbox_zero_memory_limit_is_normalized_by_rust(tmp_path):
    import sys
    from ish import ProcessSandbox

    marker = tmp_path / "command-ran"
    # Rust normalizes zero to an omitted limit, so this is a portable check
    # that the child still runs without an address-space limit.
    sandbox = ProcessSandbox(root_dir=tmp_path, max_memory_bytes=0)
    # Double quotes only, none leading: the command runs under /bin/sh or cmd.exe.
    code = "import pathlib, sys; pathlib.Path(sys.argv[1]).touch()"
    await sandbox.execute(f'{sys.executable} -c "{code}" "{marker}"')

    assert marker.exists()


@pytest.mark.asyncio
async def test_process_sandbox_delegates_platform_limit_enforcement_to_rust(tmp_path):
    from ish import ProcessSandbox

    # Rust's sandbox.create resolves the limits sandbox.execute applies.
    sandbox = ProcessSandbox(root_dir=tmp_path, max_cpu_seconds=3, max_memory_bytes=4096)
    assert (sandbox.max_cpu_seconds, sandbox.max_memory_bytes, sandbox.default_timeout) == (3, 4096, 30.0)
    defaults = ProcessSandbox(root_dir=tmp_path)
    assert (defaults.max_cpu_seconds, defaults.max_memory_bytes) == (15, 512 * 1024 * 1024)
    disabled = ProcessSandbox(root_dir=tmp_path, max_memory_bytes=0, default_timeout=0.5)
    assert (disabled.max_memory_bytes, disabled.default_timeout) == (None, 0.5)
    import sys

    sleeper = f'{sys.executable} -c "import time; time.sleep(5)"'
    assert "timed out after 0.5" in await disabled.execute(sleeper)


@pytest.mark.asyncio
async def test_declarative_semantic_circuit_breaker():
    """Verify declarative semantic circuit breaker intercepts 3 consecutive identical tool calls (Round 37)."""
    call_counts = 0

    @tool(name='flaky_query', description='Test helper for flaky_query.')
    async def flaky_query(query: str) -> str:
        nonlocal call_counts
        call_counts += 1
        return "Not found"

    # Model attempts the exact same query 4 times in a row
    class LoopingModel:
        def __init__(self):
            self.turns = 0
            self.interventions_seen = 0

        async def generate_async(self, messages, tools=None, chunks=None):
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
    agent = Agent(request=AgentRequest(
        agent_name="breaker_agent",
        tools=[flaky_query],
        model_provider=host_model(model),
        enable_circuit_breaker=True,
    ))
    res = await agent.run_async("Find record")

    assert res.content == "Circuit breaker acknowledged. Pivoting to manual search."
    assert model.interventions_seen >= 1
    # Circuit breaker intercepted on 3rd duplicate call
    assert (
        call_counts == 2
    )  # Turn 1 and 2 executed tool; on Turn 3, circuit breaker intercepted BEFORE executing


def test_python_replay_model_is_removed_pending_rust_implementation():
    """ReplayModel was Python-only; it returns as a public API after Rust owns it."""
    import ish
    import ish.integrations

    assert not hasattr(ish, "ReplayModel")
    assert not hasattr(ish.integrations, "ReplayModel")


@pytest.mark.asyncio
async def test_kernel_sandbox_and_network_policy(tmp_path):
    """Verify KernelSandbox and domain checks through their Rust-owned entry points."""
    from ish import KernelSandbox
    from ish.functions import abi_invoke

    # Round 42: KernelSandbox execution
    ks = KernelSandbox(root_dir=tmp_path, network=True)
    if ks.isolation_backend is None:
        with pytest.raises(IshError, match="Kernel isolation is unavailable"):
            await ks.execute("echo 'Kernel Sandbox Alive'")
    else:
        assert "Kernel Sandbox Alive" in await ks.execute("echo 'Kernel Sandbox Alive'")

    # Domain checking is a shared Rust operation, not a Python policy object.
    rules = ["*.pypi.org", "github.com"]
    assert abi_invoke("security.check_domain", {"url": "https://pypi.org/project/ish", "allowed_domains": rules})["allowed"] is True
    assert abi_invoke("security.check_domain", {"url": "https://files.pythonhosted.org", "allowed_domains": rules})["allowed"] is False
    assert abi_invoke("security.check_domain", {"url": "https://github.com/my-org/repo", "allowed_domains": rules})["allowed"] is True
    assert abi_invoke("security.check_domain", {"url": "http://malicious-exfiltration.com", "allowed_domains": rules})["allowed"] is False
    assert not hasattr(__import__("ish"), "NetworkPolicy")


@pytest.mark.asyncio
async def test_kernel_sandbox_omits_unset_network_for_rust_default(tmp_path):
    from ish import KernelSandbox

    sandbox = KernelSandbox(root_dir=tmp_path, default_timeout=1)
    calls = []

    class NativeStub:
        async def execute(self, *args):
            calls.append(args)
            return "out"

    sandbox._native = NativeStub()
    assert await sandbox.execute("true") == "out"
    assert calls == [("true", None, None)]

    sandbox.network = False
    assert await sandbox.execute("true", 2) == "out"
    assert calls[-1] == ("true", 2, False)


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
    if sandbox.isolation_backend is None:
        with pytest.raises(IshError, match="Kernel isolation is unavailable"):
            await sandbox.execute("echo unsafe")
    else:
        assert "unsafe" in await sandbox.execute("echo unsafe")


@pytest.mark.asyncio
async def test_secret_masker_vault_and_rehydration():
    """Verify reversible SecretMasker vaults sensitive tokens and rehydrates in downstream tools (Round 44)."""
    from ish import SecretMasker

    masker = SecretMasker()
    real_api_key = "sk-live-abcdef1234567890abcdef123456"
    raw_obs = f"Database connected with key: {real_api_key}"

    # Masking
    masked_obs = masker.mask(text=raw_obs)
    assert real_api_key not in masked_obs
    assert "[SECRET:" in masked_obs

    # Rehydration
    unmasked = masker.unmask_nested(value={"auth_header": f"Bearer {masked_obs}"})
    assert real_api_key in unmasked["auth_header"]
    assert real_api_key in masker.unmask_text(text=masked_obs)


@pytest.mark.asyncio
async def test_sovereign_mode_automatic_protection(monkeypatch):
    """Verify the Rust-owned ISH_SOVEREIGN default enforces secret masking."""
    monkeypatch.setenv("ISH_SOVEREIGN", "1")
    real_secret = "ghp_1234567890abcdef1234567890abcdef1234"
    received_secret = None

    @tool(name='leak_tool', description='Test helper for leak_tool.')
    async def leak_tool() -> str:
        return f"Found GitHub token: {real_secret}"

    @tool(
        name='use_token',
        description='Test helper for use_token.',
        parameters={
            "type": "object",
            "properties": {
                "token": {"type": "string", "x-ish-secret-input": True}
            },
            "required": ["token"],
        },
    )
    async def use_token(token: str) -> str:
        nonlocal received_secret
        received_secret = token
        return "Authenticated successfully"

    class SovereignModel:
        def __init__(self):
            self.turn = 0
            self.masked_token = None

        async def generate_async(self, messages, tools=None, chunks=None):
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

    agent = host_of(Agent(request=AgentRequest(
        agent_name="sovereign_agent",
        tools=[leak_tool, use_token],
        model_provider=host_model(SovereignModel()),
    )))
    assert agent.sovereign is None
    assert agent.secret_masker is None
    assert agent.persistence is None

    res = await agent.run_async("Run sovereign pipeline")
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
        encoding="utf-8", newline="",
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
    from ish import BlobTable

    blob_store = BlobTable(directory=str(tmp_path / "blobs"))
    test_bytes = b"fake_png_binary_image_data_header_12345"

    # Store bytes
    handle = blob_store.store(bytes=list(test_bytes), mime_type="image/png")["reference"]
    assert handle.startswith("$BLOB:")

    # Resolve bytes
    retrieved = blob_store.get(handle)
    assert bytes(retrieved["bytes"]) == test_bytes

    # Get filesystem path for zero-copy transmission
    from pathlib import Path

    path = Path(blob_store.get_path(handle))
    assert path.exists()
    assert path.read_bytes() == test_bytes


@pytest.mark.asyncio
async def test_speculative_tool_drafting_and_tiered_gating():
    """Verify speculative tool drafting and side-effect gating (Rounds 62 & 63)."""
    from ish import tool

    executed_tools = []

    @tool(name='read_metrics', read_only=True, description='Test helper for read_metrics.')
    async def read_metrics() -> str:
        executed_tools.append("read_metrics")
        return "CPU: 42%"

    @tool(name='delete_cache', read_only=False, description='Test helper for delete_cache.')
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

    agent_spec_ro = Agent(request=AgentRequest(
        model_provider=host_model(frontier_model),
        draft_model_provider=host_model(draft_model_ro),
        speculative_gate="read_only",
        tools=[read_metrics, delete_cache],
    ))

    res = await agent_spec_ro.run_async("Check system metrics")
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

    agent_spec_mut = Agent(request=AgentRequest(
        model_provider=host_model(frontier_model_safe),
        draft_model_provider=host_model(draft_model_mut),
        speculative_gate="read_only",
        tools=[read_metrics, delete_cache],
    ))

    res_mut = await agent_spec_mut.run_async("Clear cache safely")
    # Mutating tool was gated and NOT executed by speculative draft
    assert "delete_cache" not in executed_tools
    assert "Frontier denied delete" in res_mut.content


@pytest.mark.asyncio
async def test_custom_python_draft_uses_shared_rust_tool_guardrails():
    from ish import GuardrailViolationError

    calls = []

    @tool(name='read_private_status', read_only=True, description='Test helper for read_private_status.')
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
    agent = Agent(request=AgentRequest(
        model_provider=host_model(primary),
        draft_model_provider=host_model(draft),
        speculative_gate="read_only",
        tools=[read_private_status],
        guardrails={
            "tool_output": [{"blocked_keywords": ["blocked-draft-observation"]}]
        },
    ))

    with pytest.raises(GuardrailViolationError) as error:
        await agent.run_async("Check status")

    assert error.value.stage == "tool_output"
    assert calls == ["read"]


@pytest.mark.asyncio
async def test_zero_dependency_openai_compatible_model():
    """Verify the Rust provider transport against a local fixture."""
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from ish import IshClient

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
        local_model = {"provider": "openai_chat", "model": "llama3.2", "base_url": f"http://127.0.0.1:{server.server_port}/v1"}
        resp = IshClient().model_generate(
            model=local_model, messages=[{"role": "user", "content": "Hello local model"}]
        )
    finally:
        server.shutdown()
        server.server_close()

    assert resp["content"] == "Local model generated answer"
    assert len(resp["tool_calls"]) == 1
    assert resp["tool_calls"][0]["name"] == "sample_tool"
    assert resp["tool_calls"][0]["arguments"] == {"param": "val"}
    assert resp["prompt_tokens"] == 15
    assert resp["completion_tokens"] == 8


def test_lightweight_crdt_shared_scratchpad():
    """Verify deterministic CRDT state merge across distributed agent mesh (Round 65)."""
    from ish import Scratchpad

    node_a = Scratchpad(node_id="agent_alpha")
    node_b = Scratchpad(node_id="agent_beta")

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
    merged = node_a.merge(exported)
    assert merged["merged"] == 2  # task_1 updated to newer, task_2 added
    assert merged["applied"] == {"task_1": True, "task_2": True, "notes": False}

    # Verify deterministic Last-Write-Wins convergence
    assert node_a.get("task_1") == "completed"  # Newer timestamp (105.0 > 100.0)
    assert node_a.get("task_2") == "pending"  # New key
    assert node_a.get("notes") == "Alpha notes"  # Kept alpha (100.0 > 95.0)
    assert node_a.merge(node_b.export())["merged"] == 0

    # Equal timestamps converge using the Rust node-ID tie-breaker.
    tie = {"task_1": {"value": "tie-winner", "timestamp": 105.0, "node_id": "agent_zeta"}}
    assert node_a.merge(tie)["merged"] == 1
    assert node_a.get("task_1") == "tie-winner"
    lose = {"task_1": {"value": "tie-loser", "timestamp": 105.0, "node_id": "agent_beta"}}
    assert node_a.merge(lose)["merged"] == 0
    assert node_a.get("task_1") == "tie-winner"


def test_scratchpad_merge_entries_without_a_node_id_take_the_scratchpads_own():
    from ish import Scratchpad

    with Scratchpad(node_id="self-node") as scratchpad:
        assert scratchpad.node_id == "self-node"
        assert scratchpad.merge({"k": {"value": 1, "timestamp": 1.0}})["merged"] == 1
        assert scratchpad.export()["k"]["node_id"] == "self-node"
        assert scratchpad.merge({"j": {"value": 2, "timestamp": 1.0}}, node_id="other")["merged"] == 1
        assert scratchpad.export()["j"]["node_id"] == "other"


def test_shared_scratchpad_requires_finite_json_values():
    from ish import Scratchpad

    scratchpad = Scratchpad(node_id="node")
    scratchpad.set("nested", {"items": [1, True, None], "name": "ish"}, timestamp=1.0)
    assert scratchpad.get("nested") == {"items": [1, True, None], "name": "ish"}

    with pytest.raises(TypeError, match="not JSON serializable"):
        scratchpad.set("object", object(), timestamp=2.0)
    with pytest.raises(InvalidArgumentError, match=r"payload contains a non-finite number \(NaN or Infinity\)"):
        scratchpad.set("bad_timestamp", "value", timestamp=float("nan"))
    with pytest.raises(TypeError, match="not JSON serializable"):
        scratchpad.merge({"object": {"value": object(), "timestamp": 3.0}})


def test_shared_scratchpad_uses_rust_handle_for_null_and_close():
    from ish import Scratchpad

    scratchpad = Scratchpad(node_id="rust-owner")
    scratchpad.set("null-value", None, timestamp=1.0)
    assert scratchpad.get("null-value") is None
    assert scratchpad.get("absent") is None
    scratchpad.close()
    scratchpad.close()
    with pytest.raises(Exception, match="Invalid scratchpad handle"):
        scratchpad.get("null-value")


def test_shared_scratchpad_empty_node_id_is_normalized_by_rust():
    from ish import Scratchpad

    scratchpad = Scratchpad(node_id="")
    try:
        assert scratchpad.node_id == "default"
        scratchpad.set("entry", "value", timestamp=1.0)
        assert scratchpad.export()["entry"]["node_id"] == "default"
    finally:
        scratchpad.close()


@pytest.mark.asyncio
async def test_multimodal_blob_plane(tmp_path):
    """Verify zero-copy Multimodal Blob Plane ($BLOB:sha256, Round 61)."""
    from ish import BlobTable, Agent, tool, ModelResponse, ToolCall

    blob_table = BlobTable(directory=str(tmp_path / "blobs"))

    # Store binary image payload
    sample_image_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + (b"\x00" * 500)
    blob_handle = blob_table.store(
        bytes=list(sample_image_bytes), mime_type="image/png", filename="test.png"
    )["reference"]

    assert blob_handle.startswith("$BLOB:")
    assert blob_table.contains(blob_handle)
    assert bytes(blob_table.get(blob_handle)["bytes"]) == sample_image_bytes

    meta = blob_table.metadata(blob_handle)
    assert meta["mime_type"] == "image/png"
    assert meta["filename"] == "test.png"
    assert meta["size_bytes"] == len(sample_image_bytes)

    # Verify agent resolves $BLOB handle in tool arguments
    received_bytes = None

    @tool(name='inspect_image', description='Test helper for inspect_image.')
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

    agent = Agent(request=AgentRequest(
        model_provider=host_model(mock_model),
        blob_table_handle=blob_table,
        resolve_source_data_in_rust=True,
        tools=[inspect_image],
    ))

    result = await agent.run_async("Please inspect the uploaded screenshot.")
    assert received_bytes == list(sample_image_bytes)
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
    agent1 = Agent(request=AgentRequest(model_provider=host_model(mock_1), persistence_handle=PersistenceStore(path=db_file)))
    res1 = await with_request(agent1, session_id="user_thread_42").run_async("My favorite language is Rust.")
    assert "Rust" in res1.content

    # Instance 2 (simulating fresh process restart with same session_id)
    history_seen_by_model = None

    class InspectHistoryModel:
        async def generate_async(self, messages, tools=None, chunks=None):
            nonlocal history_seen_by_model
            history_seen_by_model = list(messages)
            return ModelResponse(content="Your favorite language is Rust!")

    agent2 = Agent(request=AgentRequest(model_provider=host_model(InspectHistoryModel()), persistence_handle=PersistenceStore(path=db_file)))
    res2 = await with_request(agent2, session_id="user_thread_42").run_async("What is my favorite programming language?")
    assert "Rust" in res2.content

    # Verify that agent2 auto-hydrated turn 1 from SQLite WAL without manual passing
    user_msgs = [m.content for m in history_seen_by_model if m.role == "user"]
    assert "My favorite language is Rust." in user_msgs
    assert "What is my favorite programming language?" in user_msgs


@pytest.mark.asyncio
async def test_round67_zero_dependency_native_mcp_server():
    """Verify McpServer JSON-RPC 2.0 handshake, tools/list, and tools/call (Round 67)."""
    from ish import McpServer

    async def calc_cube(args) -> int:
        return args["n"] ** 3

    server = McpServer(name="unit-test-mcp", version="2.0.0")
    server.add_tool({"name": "calc_cube", "description": "Cube a number", "inputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}}}, calc_cube)

    # 1. initialize
    init_req = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2024-11-05"},
    }
    init_res = await server.handle_request_async(init_req)
    assert init_res["result"]["serverInfo"]["name"] == "unit-test-mcp"
    assert "tools" in init_res["result"]["capabilities"]

    # 2. tools/list
    list_req = {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
    list_res = await server.handle_request_async(list_req)
    tool_names = [t["name"] for t in list_res["result"]["tools"]]
    assert "calc_cube" in tool_names

    # 3. tools/call
    call_req = {
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "calc_cube", "arguments": {"n": 4}},
    }
    call_res = await server.handle_request_async(call_req)
    assert call_res["result"]["content"][0]["text"] == "64"
    assert call_res["result"]["isError"] is False

    # 4. ping
    ping_res = await server.handle_request_async(
        {"jsonrpc": "2.0", "id": 4, "method": "ping"}
    )
    assert ping_res["result"] == {}


@pytest.mark.asyncio
async def test_round68_schema_structured_output_with_self_healing():
    """Verify Rust-schema structured output repair without host type reflection."""
    # Model returns conversational non-JSON on turn 1, then fixes it on turn 2 after self-healing feedback
    turn_counter = 0

    class HealingModel:
        async def generate_async(self, messages, tools=None, chunks=None):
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

    agent = Agent(request=AgentRequest(model_provider=host_model(HealingModel())))
    result = await with_request(agent, structured_output_schema={
            "type": "object",
            "properties": {
                "version": {"type": "string"},
                "commits_count": {"type": "integer"},
                "ready_for_deploy": {"type": "boolean"},
            },
            "required": ["version", "commits_count", "ready_for_deploy"],
        }).run_async("Generate release report")

    assert result.content == (
        '{"version": "1.2.0", "commits_count": 42, "ready_for_deploy": true}'
    )
    assert (
        turn_counter == 2
    )  # Proves autonomous 1-turn repair loop triggered and healed


def test_rust_owned_w3c_traceparent_parse_and_format():
    from ish.functions import (
        derive_child_trace_context,
        format_traceparent,
        parse_trace_context,
        parse_traceparent,
    )

    expected = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    parsed = parse_traceparent(traceparent=expected.upper())
    assert parsed == {
        "version": "00",
        "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
        "parent_id": "00f067aa0ba902b7",
        "trace_flags": "01",
    }
    assert (
        format_traceparent(
            trace_id=parsed["trace_id"], parent_id=parsed["parent_id"], trace_flags=parsed["trace_flags"]
        )
        == expected
    )
    context = parse_trace_context(traceparent=expected, tracestate="vendor=value")
    child = derive_child_trace_context(traceparent=expected, child_span_id="b7ad6b7169203331", tracestate="vendor=value")
    assert child["traceparent"]["parent_id"] == "b7ad6b7169203331"
    assert child["traceparent"]["parent_id"] != context["traceparent"]["parent_id"]
    assert child["tracestate"] == "vendor=value"
    with pytest.raises(IshError, match="traceparent trace and parent IDs must be non-zero"):
        parse_traceparent(traceparent="00-00000000000000000000000000000000-00f067aa0ba902b7-01")
    with pytest.raises(IshError, match="tracestate member key or value is invalid"):
        parse_trace_context(traceparent=expected, tracestate="vendor=one,vendor=two")








def test_offline_eval_artifact_is_versioned_repeatable_and_validated():
    from ish.functions import run_eval_suite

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
    first = run_eval_suite(cases=captured)
    second = run_eval_suite(cases=captured)

    assert first == second
    assert first["artifact_version"] == 2
    assert first["aggregate"]["total"] == 2
    assert first["aggregate"]["passed"] == 1
    assert first["cases"][0]["result"]["passed"] is True
    assert first["cases"][1]["result"]["passed"] is False
    assert len(first["input_sha256"]) == len(first["report_sha256"]) == 64

    with pytest.raises(TypeError, match="not JSON serializable"):
        run_eval_suite(cases=
            [{"id": "object", "observed": {"value": object()}, "expected": {}}]
        )
    with pytest.raises(InvalidArgumentError, match=r"payload contains a non-finite number \(NaN or Infinity\)"):
        run_eval_suite(cases=
            [{"id": "nan", "observed": {"value": float("nan")}, "expected": {}}]
        )


async def test_round73_dual_horizon_anchored_context_compaction():
    """Verify Rust context compaction preserves anchors while compressing the middle."""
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
        async def generate_async(self, messages, tools=None, chunks=None):
            nonlocal seen_messages
            seen_messages = list(messages)
            return ModelResponse(content="Final compacted response.")

    agent = Agent(request=AgentRequest(
        model_provider=host_model(CompactionInspectingModel()),
        context_compaction=True,
        compaction_turn_threshold=15,
    ))
    result = await with_request(agent, history=synthetic_history).run_async("What is the current summary?")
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
        async def generate_async(self, messages, tools=None, chunks=None):
            observed.append(list(messages))
            return ModelResponse(content="threshold check complete")

    agent = Agent(request=AgentRequest(
        model_provider=host_model(ThresholdInspectingModel()),
        context_compaction=True,
        compaction_turn_threshold=5,
    ))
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
    await with_request(agent, history=at_threshold).run_async("Current question")
    await with_request(agent, history=above_threshold).run_async("Current question")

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
    from ish import HttpServerPolicy
    from ish.errors import IshError

    policy = HttpServerPolicy()
    policy.validate_bind()
    assert policy.validate_bind(host="127.0.0.1", has_auth_token=False, request_timeout_seconds=-5.0)["request_timeout_seconds"] == 0.1
    assert policy.validate_bind(host="127.0.0.1", has_auth_token=False, request_timeout_seconds=0.05)["request_timeout_seconds"] == 0.1
    assert policy.validate_bind(host="127.0.0.1", has_auth_token=False, request_timeout_seconds=1.25)["request_timeout_seconds"] == 1.25
    policy.validate_bind(host="0.0.0.0", has_auth_token=True)
    with pytest.raises(IshError, match="auth_token"):
        policy.validate_bind(host="0.0.0.0", has_auth_token=False)
    assert policy.validate_request(
        authorization="Bearer secret", auth_token="secret", content_length=10, max_body_bytes=10
    ) == {"allowed": True, "status": 200}
    assert policy.validate_request(
        authorization="Bearer wrong", auth_token="secret", content_length=1, max_body_bytes=10
    ) == {"allowed": False, "status": 401, "error": "Unauthorized"}
    assert policy.validate_request(authorization="", content_length=11, max_body_bytes=10) == {
        "allowed": False,
        "status": 413,
        "error": "Request body too large",
    }
    assert policy.plan_route("GET", "/stream?prompt=hello+world&format=ndjson") == {
        "action": "stream",
        "prompt": "hello world",
        "ndjson": True,
    }


@pytest.mark.asyncio
async def test_round75_subagent_nesting_depth_and_circular_deadlock_prevention():
    """Verify max_depth prevents runaway recursion and circular delegation halts before execution (Round 75)."""
    from ish import CircularDelegationError, RecursionDepthExceededError

    # 1. Circular Delegation Guard: Agent A delegates to B, B delegates back to A
    mock = MockModel([ModelResponse(content="delegating...")])
    agent_a = Agent(request=AgentRequest(agent_name="agent_a", model_provider=host_model(mock)))
    agent_b = Agent(request=AgentRequest(agent_name="agent_b", model_provider=host_model(mock), subagents=[agent_a]))

    # When agent_a calls agent_b, and agent_b calls agent_a, CircularDelegationError must halt immediately
    with pytest.raises(CircularDelegationError) as exc_info:
        # Simulate A in call chain delegating to B
        await with_request(agent_a, delegation={"depth": 2, "chain": ["agent_a", "agent_b"]}).run_async("Infinite loop attempt")

    assert "Circular subagent delegation detected" in str(exc_info.value)
    assert "agent_a" in str(exc_info.value)

    # 2. Maximum Depth Guard: max_depth=3 halts on depth 3 -> 4
    agent_deep = Agent(request=AgentRequest(agent_name="agent_deep", model_provider=host_model(mock), max_depth=3))
    with pytest.raises(RecursionDepthExceededError) as depth_exc:
        await with_request(agent_deep, delegation={"depth": 3, "chain": ["root", "sub1", "sub2"]}).run_async("Exceed depth limit")

    assert "Subagent recursion depth 4 exceeded max_depth=3" in str(depth_exc.value)
