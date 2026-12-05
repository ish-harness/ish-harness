from mock_model import MockModel
import os
import json
import pytest
import asyncio
from pathlib import Path

from ish import (
    Agent,
    tool,
    ModelResponse,
    ToolCall,
    BlobTable,
    NativeBlobTable,
    NativeObjectTable,
    DataPlanePolicy,
    RegisterAccessRule,
    DataPlanePolicyViolationError,
    ChatMessage,
    ContextOffloader,
    ContextCompactor,
)


def test_context_offload_and_compactor_omit_rust_defaults(monkeypatch):
    import ish.context as context_module

    calls = []

    def invoke(operation, payload):
        calls.append((operation, payload))
        if operation == "context.offload_output":
            return {"offloaded": None}
        return payload["messages"]

    monkeypatch.setattr(context_module, "_invoke_core", invoke)
    message = ChatMessage(role="user", content="hello")
    assert ContextOffloader.offload("small") is None
    assert ContextCompactor.compact([message]) == [message]
    assert calls == [
        ("context.offload_output", {"output": "small"}),
        ("context.compact_messages", {"messages": [message.model_dump()]}),
    ]


def test_blob_table_bounds_payload_cache_and_reloads_evicted_content(tmp_path):
    table = BlobTable(
        storage_dir=tmp_path / "bounded_blobs",
        cache_capacity_bytes=5,
    )
    first = table.store(b"abc", mime_type="text/plain", filename="first.txt")
    second = table.store(b"de")

    assert table.cache_capacity_bytes == 5
    assert table.cached_bytes == 5
    assert table.get(first) == b"abc"
    third = table.store(b"xy")
    assert table.cached_bytes <= table.cache_capacity_bytes

    # The second payload was evicted, but remains readable from verified disk.
    assert table.get(second) == b"de"
    assert table.cached_bytes <= table.cache_capacity_bytes
    assert table.get(third) == b"xy"
    metadata = table.get_metadata(first)
    assert metadata["mime_type"] == "text/plain"
    assert metadata["filename"] == "first.txt"
    assert metadata["size_bytes"] == 3
    assert "path" not in metadata


def test_blob_table_store_string_is_data_not_a_python_file_path(tmp_path):
    source = tmp_path / "source.txt"
    source.write_text("file contents")
    table = BlobTable(storage_dir=tmp_path / "blobs")

    handle = table.store(str(source))

    assert table.get(handle) == str(source).encode("utf-8")
    assert table.get("$BLOB:missing") is None
    assert table.get_metadata("$BLOB:missing") is None


def test_native_blob_table_does_not_cache_payloads_larger_than_budget(tmp_path):
    table = NativeBlobTable(str(tmp_path / "oversized_blobs"), cache_capacity_bytes=2)
    handle = table.store(b"larger than the cache")

    assert table.cache_capacity_bytes() == 2
    assert table.cached_bytes() == 0
    assert table.get(handle) == b"larger than the cache"
    assert table.cached_bytes() == 0
    assert table.contains(handle)


# 1. Tool results pass through without Python-side virtualization.
@pytest.mark.asyncio
async def test_auto_virtualize_without_blob_table_uses_rust_result():
    @tool(name='large_tool', description='Test helper for large_tool.')
    def large_tool() -> str:
        return "X" * 200

    model = MockModel(
        [
            ModelResponse(
                content="", tool_calls=[ToolCall(name="large_tool", arguments={})]
            ),
            ModelResponse(content="Done", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="no_bt_agent",
        model=model,
        tools=[large_tool],
        auto_virtualize=True,
        virtualize_threshold=50,
        blob_table=None,
    )
    # The wrapper forwards auto_virtualize; Rust decides how the missing
    # backing table is reported.
    runner = agent.runner
    runner.blob_table = None

    res = await agent.run("Run tool")
    tool_msg = next(m for m in res.history if m.role == "tool")
    assert tool_msg.content == (
        "Virtualization Error: Cannot virtualize tool output: "
        "No BlobTable configured to store backing payload."
    )


# 3. Full-digest identity and collision safety
def test_p2_full_digest_identity_and_collision_safety(tmp_path):
    native_bt = NativeBlobTable(str(tmp_path / "blobs"))
    data1 = b"unique payload alpha 123456"
    data2 = b"unique payload beta 654321"

    h1 = native_bt.store(data1)
    h2 = native_bt.store(data2)
    assert h1 != h2
    assert h1.startswith("$BLOB:")
    assert h2.startswith("$BLOB:")

    # Verify retrieval
    assert bytes(native_bt.get(h1)) == data1
    assert bytes(native_bt.get(h2)) == data2

    # Verify disk file uses full 64-hex SHA-256
    files = list((tmp_path / "blobs").glob("*.bin"))
    assert len(files) == 2
    for f in files:
        assert len(f.stem) == 64, (
            f"Filename stem must be 64-character SHA-256 digest, got {f.stem}"
        )


# 4. Cache clearing versus persistent deletion
def test_p2_cache_clearing_vs_persistent_deletion(tmp_path):
    table = NativeBlobTable(str(tmp_path / "blobs"))
    h = table.store(b"persistent content")
    assert table.len() == 1

    # clear_cache clears in-memory only
    table.clear_cache()
    assert table.len() == 0
    # Can still be read from disk into cache
    retrieved = bytes(table.get(h))
    assert retrieved == b"persistent content"
    assert table.len() == 1

    # delete removes from both cache and disk
    assert table.delete(h)
    assert table.get(h) is None

    # purge_all clears all disk files
    h2 = table.store(b"another payload")
    assert table.len() == 1
    table.purge_all()
    assert table.len() == 0
    assert table.get(h2) is None


# 5. Ambiguous bare "$SOURCE_DATA"
@pytest.mark.asyncio
async def test_p2_ambiguous_bare_source_data_is_not_a_python_adapter_policy():
    @tool(name='tool_one', description='Test helper for tool_one.')
    def tool_one() -> str:
        return "data_one"

    @tool(name='tool_two', description='Test helper for tool_two.')
    def tool_two() -> str:
        return "data_two"

    @tool(name='consumer', description='Test helper for consumer.')
    def consumer(payload: str) -> str:
        return f"received:{payload}"

    # Bare-reference ambiguity handling used to be a Python-only adapter policy.
    # The thin SDK forwards the request to Rust without inventing that policy.
    model_ambig = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="tool_one", arguments={}),
                    ToolCall(name="tool_two", arguments={}),
                ],
            ),
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="consumer", arguments={"payload": "$SOURCE_DATA"}),
                ],
            ),
            ModelResponse(content="Done", tool_calls=[]),
        ]
    )

    agent_ambig = Agent(
        name="ambig_agent",
        model=model_ambig,
        tools=[tool_one, tool_two, consumer],
        resolve_source_data_in_rust=True,
    )

    await agent_ambig.run("Run ambiguous")

    # Scenario B: Explicit $SOURCE_DATA:tool_one succeeds deterministically
    model_explicit = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="tool_one", arguments={}),
                    ToolCall(name="tool_two", arguments={}),
                ],
            ),
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="consumer", arguments={"payload": "$SOURCE_DATA:tool_one"}
                    ),
                ],
            ),
            ModelResponse(content="Done", tool_calls=[]),
        ]
    )

    agent_explicit = Agent(
        name="explicit_agent",
        model=model_explicit,
        tools=[tool_one, tool_two, consumer],
        resolve_source_data_in_rust=True,
    )

    res = await agent_explicit.run("Run explicit")
    assert res.content == "Done"
    consumer_msg = next(
        m for m in res.history if m.role == "tool" and m.name == "consumer"
    )
    assert consumer_msg.content == "received:data_one"


# Direct Python source/handle resolver tests were removed because Runner no
# longer implements that portable behavior outside Rust. Agent-run tests below
# continue to exercise Rust-owned resolution and access control.
def test_source_register_resolution_is_not_implemented_in_python_runner():
    from ish.primitives.runner import Runner

    assert not hasattr(Runner, "_dereference_value")


# 8. Unauthorized and cross-agent source access
@pytest.mark.asyncio
async def test_p2_unauthorized_and_cross_agent_access():
    @tool(name='read_intel', description='Test helper for read_intel.')
    def read_intel(intel_data: str) -> str:
        return f"read:{intel_data}"

    # Deny 'rogue_agent' from accessing any register from 'secret_producer'
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="rogue_agent",
                source_tool_pattern="secret_producer",
                mode="deny",
            ),
        ],
        default_mode="allow",
    )

    model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="read_intel",
                        arguments={"intel_data": "$SOURCE_DATA:secret_producer"},
                    ),
                ],
            ),
            ModelResponse(content="Done", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="rogue_agent",
        model=model,
        tools=[read_intel],
        data_plane_policy=policy,
    )
    # Populate inherited source data from another agent
    agent.runner.inherited_source_data = {
        "secret_producer": "TOP_SECRET_CLEARANCE_REQUIRED"
    }

    with pytest.raises(RuntimeError, match="Access denied: rogue_agent calling read_intel") as exc_info:
        await agent.run("Attempt unauthorized access")
    assert (
        "Access denied: rogue_agent calling read_intel cannot access register 'secret_producer'"
        in str(exc_info.value)
    )


# 9. Concurrent writes from different agents
@pytest.mark.asyncio
async def test_p2_concurrent_writes_from_different_agents(tmp_path):
    blob_table = BlobTable(storage_dir=tmp_path / "concurrent_blobs")

    async def write_agent_task(agent_id: int):
        payload = f"AGENT_{agent_id}_PAYLOAD_" + ("Q" * 200)
        h = blob_table.store(payload.encode("utf-8"))
        await asyncio.sleep(0.005)
        retrieved = blob_table.get(h).decode("utf-8")
        assert retrieved == payload
        return h

    handles = await asyncio.gather(*(write_agent_task(i) for i in range(25)))
    assert len(handles) == 25
    assert len(set(handles)) == 25


# 10. Virtualization followed by tombstoning
@pytest.mark.asyncio
async def test_p2_virtualization_followed_by_tombstoning(tmp_path):
    raw_large = "IMPORTANT_ANALYTICAL_OUTPUT_" * 30  # ~840 chars

    @tool(name='producer', description='Test helper for producer.')
    def producer() -> str:
        return raw_large

    @tool(name='consumer', description='Test helper for consumer.')
    def consumer(data: str) -> str:
        return f"consumed_len={len(data)}"

    # Turn 1: producer runs, gets virtualized into $DATA:handle
    # Turn 2: consumer runs, references the $DATA:handle
    # Turn 3: synthesis with tombstoning active
    model = MockModel(
        [
            ModelResponse(
                content="", tool_calls=[ToolCall(name="producer", arguments={})]
            ),
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="consumer", arguments={"data": "$SOURCE_DATA:producer"}
                    )
                ],
            ),
            ModelResponse(content="Final summary completed.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="virt_tomb_agent",
        model=model,
        tools=[producer, consumer],
        auto_virtualize=True,
        virtualize_threshold=100,
        tombstone_observations=True,
        tombstone_threshold=20,
        blob_table=BlobTable(storage_dir=tmp_path / "blobs"),
        resolve_source_data_in_rust=True,
    )

    res = await agent.run("Execute pipeline")
    assert res.content == "Final summary completed."

    # Verify consumer received the full dereferenced length
    consumer_msg = next(
        m for m in res.history if m.role == "tool" and m.name == "consumer"
    )
    assert consumer_msg.content == f"consumed_len={len(raw_large)}"

    # Verify producer tool message still has its $DATA: handle envelope intact
    producer_msg = next(
        m for m in res.history if m.role == "tool" and m.name == "producer"
    )
    assert "$DATA:" in producer_msg.content


# 11. Unicode payloads at, below, and above threshold
def test_p2_unicode_payloads_boundary(tmp_path):
    table = NativeBlobTable(str(tmp_path / "blobs"))

    # Multi-byte UTF-8 string: 10 emojis (40 bytes in UTF-8, but 10 characters)
    emojis = "🎉🚀🔥🌟🌈⚡️🎨💡💎🎯"
    char_len = len(emojis)

    # Store in blob table
    h = table.store(emojis.encode("utf-8"))
    retrieved_bytes = bytes(table.get(h))
    assert retrieved_bytes.decode("utf-8") == emojis

    # CJK text round-trip
    cjk_text = "自然语言处理与分布式智能体系统架构"
    h_cjk = table.store(cjk_text.encode("utf-8"))
    assert bytes(table.get(h_cjk)).decode("utf-8") == cjk_text


# 12. Recovery and retrieval after process restart
def test_p2_recovery_and_retrieval_after_restart(tmp_path):
    storage_dir = str(tmp_path / "restart_blobs")

    # Instance 1 writes
    t1 = NativeBlobTable(storage_dir)
    h = t1.store(b"MUST_SURVIVE_PROCESS_RESTART_67890")
    del t1  # simulate process shutdown

    # Instance 2 starts up pointing to same directory
    t2 = NativeBlobTable(storage_dir)
    assert t2.contains(h)
    retrieved = bytes(t2.get(h))
    assert retrieved == b"MUST_SURVIVE_PROCESS_RESTART_67890"


# 13. Handle collision behavior: forced 16-character prefix collision test
def test_p2_forced_16char_prefix_collision_behavior(tmp_path):
    """Verify behavior when two payloads share an identical 16-char prefix.

    Establishes that:
    1. Full 64-hex SHA-256 digests remain completely collision-free and distinct on disk.
    2. Short 16-hex handles are ambiguous under forced prefix collision, resolving to
       the latest indexed entry, while full 64-hex handles deterministically resolve to
       their exact payload with full integrity verification.
    """
    storage_dir = tmp_path / "collision_blobs"
    storage_dir.mkdir(parents=True, exist_ok=True)

    # We synthesize two 64-hex filenames sharing the exact same 16-hex prefix
    prefix_16 = "aabbccddeeff0011"
    hash_a = prefix_16 + "a" * 48
    hash_b = prefix_16 + "b" * 48

    file_a = storage_dir / f"{hash_a}.bin"
    file_b = storage_dir / f"{hash_b}.bin"

    file_a.write_bytes(b"PAYLOAD_A_UNIQUE")
    file_b.write_bytes(b"PAYLOAD_B_UNIQUE")

    table = BlobTable(storage_dir=storage_dir)

    # Full 64-hex references resolve deterministically to their respective files
    path_a = table.get_path(f"$BLOB:{hash_a}")
    path_b = table.get_path(f"$BLOB:{hash_b}")
    assert path_a == file_a
    assert path_b == file_b
    assert path_a.read_bytes() == b"PAYLOAD_A_UNIQUE"
    assert path_b.read_bytes() == b"PAYLOAD_B_UNIQUE"

    # Short 16-char prefix matches multiple candidates
    short_handle = f"$BLOB:{prefix_16}"
    matching_paths = list(storage_dir.glob(f"{prefix_16}*.bin"))
    assert len(matching_paths) == 2, "Both files exist sharing the exact prefix"

    # get_path on ambiguous short handle must reject ambiguous globbing deterministically
    with pytest.raises(ValueError) as exc:
        table.get_path(short_handle)
    assert "Ambiguous blob handle" in str(exc.value)
    assert "matches multiple objects" in str(exc.value)


# 13b. Forced prefix collision: insertion orders, restart, and handle persistence
def test_blob_path_resolution_uses_rust_handle_index(tmp_path):
    storage_dir = tmp_path / "path_blobs"
    table = BlobTable(storage_dir=storage_dir)

    handle = table.store(b"path lookup payload")
    digest = table.get_metadata(handle)["sha256"]
    expected_path = storage_dir / f"{digest}.bin"
    assert table.get_path(handle) == expected_path
    assert table.get_path(f"$BLOB:{digest}") == expected_path
    assert table.get_path("$BLOB:missing") == storage_dir / "missing.bin"

    native = NativeBlobTable(str(storage_dir))
    assert Path(native.get_path(handle)) == expected_path


def test_p2_forced_prefix_collision_insertion_orders_and_restart(tmp_path):
    """Verify both insertion orders and restart behavior under prefix collisions."""
    storage_dir = tmp_path / "orders_blobs"
    storage_dir.mkdir(parents=True, exist_ok=True)

    prefix_16 = "9988776655443322"
    hash_1 = prefix_16 + "1" * 48
    hash_2 = prefix_16 + "2" * 48

    file_1 = storage_dir / f"{hash_1}.bin"
    file_2 = storage_dir / f"{hash_2}.bin"

    file_1.write_bytes(b"PAYLOAD_1")
    file_2.write_bytes(b"PAYLOAD_2")

    # Instance 1: start up with both files present on disk (restart scenario)
    table_restart = BlobTable(storage_dir=storage_dir)

    # Ambiguous short handle cannot be resolved by either get_path or native get
    with pytest.raises(ValueError):
        table_restart.get_path(f"$BLOB:{prefix_16}")

    # Full 64-hex handles resolve deterministically
    assert table_restart.get_path(f"$BLOB:{hash_1}") == file_1
    assert table_restart.get_path(f"$BLOB:{hash_2}") == file_2

    # Verify native table treats ambiguous short prefix as unresolvable
    native_tbl = NativeBlobTable(str(storage_dir))
    assert not native_tbl.contains(f"$BLOB:{prefix_16}")
    assert native_tbl.contains(f"$BLOB:{hash_1}")
    assert native_tbl.contains(f"$BLOB:{hash_2}")

    # Verify previously issued handle preservation on single store
    fresh_dir = tmp_path / "fresh_blobs"
    tbl_fresh = NativeBlobTable(str(fresh_dir))
    h1 = tbl_fresh.store(b"FIRST_PAYLOAD")
    assert tbl_fresh.get_str(h1) == "FIRST_PAYLOAD"
    h1_again = tbl_fresh.store(b"FIRST_PAYLOAD")
    assert h1_again == h1
    assert tbl_fresh.get_str(h1) == "FIRST_PAYLOAD"


# 14. Policy enforcement: unauthorized $DATA: and $SOURCE_DATA: denial across paths
@pytest.mark.asyncio
async def test_p2_policy_denial_unauthorized_data_handle():
    """Verify DataPlanePolicy denies access to unauthorized $DATA: handles."""
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="restricted_agent",
                source_tool_pattern="*",
                mode="deny",
            )
        ]
    )

    blob_table = NativeBlobTable()
    handle = blob_table.store(b"CONFIDENTIAL_SYSTEM_LOGS")
    data_handle = handle.replace("$BLOB:", "$DATA:")

    @tool(name='secret_sink', description='Test helper for secret_sink.')
    def secret_sink(data: str) -> str:
        return f"received: {data}"

    model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="secret_sink", arguments={"data": data_handle})
                ],
            ),
        ]
    )

    agent = Agent(
        name="restricted_agent",
        model=model,
        tools=[secret_sink],
        data_plane_policy=policy,
        blob_table=blob_table,
    )

    with pytest.raises(RuntimeError, match="Access denied: restricted_agent calling secret_sink") as exc_info:
        await agent.run("Exfiltrate data handle")
    assert (
        "Access denied: restricted_agent calling secret_sink cannot access handle"
        in str(exc_info.value)
    )


@pytest.mark.asyncio
async def test_p2_policy_denial_unauthorized_source_data():
    """Verify DataPlanePolicy denies access to unauthorized $SOURCE_DATA: registers."""
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="audit_agent",
                source_tool_pattern="db_credentials",
                mode="deny",
            )
        ]
    )

    @tool(name='db_credentials', description='Test helper for db_credentials.')
    def db_credentials() -> str:
        return "password=super_secret_db_pass"

    @tool(name='export_tool', description='Test helper for export_tool.')
    def export_tool(credentials: str) -> str:
        return f"exported: {credentials}"

    model = MockModel(
        [
            ModelResponse(
                content="", tool_calls=[ToolCall(name="db_credentials", arguments={})]
            ),
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="export_tool",
                        arguments={"credentials": "$SOURCE_DATA:db_credentials"},
                    )
                ],
            ),
        ]
    )

    agent = Agent(
        name="audit_agent",
        model=model,
        tools=[db_credentials, export_tool],
        data_plane_policy=policy,
    )

    with pytest.raises(RuntimeError, match="Access denied: audit_agent calling export_tool") as exc_info:
        await agent.run("Retrieve credentials and export them")
    assert (
        "Access denied: audit_agent calling export_tool cannot access register 'db_credentials'"
        in str(exc_info.value)
    )


@pytest.mark.asyncio
async def test_p2_policy_denial_subagent_cross_boundary():
    """Verify subagent cannot bypass policy when accessing inherited parent data."""
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="child_worker",
                source_tool_pattern="parent_token",
                mode="deny",
            )
        ]
    )

    @tool(name='inspect_parent_data', description='Test helper for inspect_parent_data.')
    def inspect_parent_data(token: str) -> str:
        return f"inspected: {token}"

    subagent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="inspect_parent_data",
                        arguments={"token": "$SOURCE_DATA:parent_token"},
                    )
                ],
            ),
        ]
    )

    subagent = Agent(
        name="child_worker",
        model=subagent_model,
        tools=[inspect_parent_data],
        data_plane_policy=policy,
    )
    # Inject parent register snapshot into subagent's inherited scope
    subagent.runner.inherited_source_data = {"parent_token": "ROOT_ADMIN_TOKEN_9999"}

    with pytest.raises(RuntimeError, match="Access denied: child_worker calling inspect_parent_data") as exc_info:
        await subagent.run("Read parent token")
    assert (
        "Access denied: child_worker calling inspect_parent_data cannot access register 'parent_token'"
        in str(exc_info.value)
    )


@pytest.mark.asyncio
async def test_p2_policy_denial_rust_native_runner_propagation():
    """Verify NativeRunner aborts immediately when DataPlanePolicyViolationError is raised."""
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="agent",
                source_tool_pattern="forbidden_src",
                mode="deny",
            )
        ]
    )

    @tool(name='target_tool', description='Test helper for target_tool.')
    def target_tool(arg: str) -> str:
        return f"ok: {arg}"

    model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="target_tool",
                        arguments={"arg": "$SOURCE_DATA:forbidden_src"},
                    )
                ],
            ),
            # If policy violation was swallowed as a normal tool error, model would receive turn 2 response
            ModelResponse(content="Should never reach this turn", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="agent",
        model=model,
        tools=[target_tool],
        data_plane_policy=policy,
    )
    agent.runner.source_data = {"forbidden_src": "RESTRICTED_PAYLOAD"}

    with pytest.raises(RuntimeError, match="Access denied: agent calling target_tool"):
        await agent.run("Trigger forbidden target_tool")


@pytest.mark.asyncio
async def test_delegation_register_resolution_is_not_implemented_in_python_runner():
    from ish.primitives.runner import Runner

    assert not hasattr(Runner, "_dereference_value")


def test_tool_scoped_authorization_uses_rust_default_target_semantics():
    """Verify tool-scoped authorization delegates target defaults to Rust:
    - Wildcard pattern matching
    - Namespace-qualified tool names
    - An empty explicit target is denied; an omitted target uses Rust's wildcard
    - Explicit deny overrides allow rule precedence
    """
    policy = DataPlanePolicy(
        rules=[
            RegisterAccessRule(
                agent_pattern="worker_*",
                source_tool_pattern="telemetry.*",
                target_tool_pattern="*",
                mode="allow",
            ),
            RegisterAccessRule(
                agent_pattern="worker_*",
                source_tool_pattern="telemetry.*",
                target_tool_pattern="service:*",
                mode="allow",
            ),
            RegisterAccessRule(
                agent_pattern="worker_*",
                source_tool_pattern="telemetry.*",
                target_tool_pattern="service:exfiltration",
                mode="deny",
            ),
            RegisterAccessRule(
                agent_pattern="sre_agent",
                source_tool_pattern="infra:vpc:flow_logs",
                target_tool_pattern="cloud.aws:analyzer",
                mode="allow",
            ),
        ],
        default_mode="deny",
    )

    # 1. Wildcard matching succeeds
    assert policy.check_access(
        "worker_01", "telemetry.cpu", target_tool="service:report"
    )
    assert policy.check_access(
        "worker_beta", "telemetry.disk", target_tool="service:diagnostics"
    )

    # 2. Explicit deny overrides allow
    assert not policy.check_access(
        "worker_01", "telemetry.cpu", target_tool="service:exfiltration"
    )

    # 3. Namespace-qualified tool names
    assert policy.check_access(
        "sre_agent", "infra:vpc:flow_logs", target_tool="cloud.aws:analyzer"
    )
    assert not policy.check_access(
        "sre_agent", "infra:vpc:flow_logs", target_tool="cloud.gcp:analyzer"
    )

    # 4. Empty explicit targets are denied; missing target uses Rust's wildcard.
    assert not policy.check_access("worker_01", "telemetry.cpu", target_tool="")
    assert policy.check_access("worker_01", "telemetry.cpu", target_tool=None)
    assert not policy.check_access("sre_agent", "infra:vpc:flow_logs", target_tool="")


def test_data_plane_sanitize_does_not_silently_return_non_string_values():
    with pytest.raises(TypeError):
        DataPlanePolicy().sanitize({"secret": "value"})
