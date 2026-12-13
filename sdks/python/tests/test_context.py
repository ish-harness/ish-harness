from ish.functions import mark_prompt_cacheable
from ish import AgentRequest
from mock_model import host_model, host_of, MockModel
import asyncio
import json
import pytest
from pathlib import Path
from ish import (
    Agent,
    BM25Index,
    ContextStore,
    EventBus,
    MemoryStore,
    ModelResponse,
    PersistenceStore,
    ToolCall,
    tool,
)
from ish.context.document import ProgressiveContext
from ish.errors import IshError, RevisionConflictError


def test_bm25_metadata_is_owned_and_returned_by_rust_index():
    index = BM25Index()
    try:
        metadata = {"source": "runbook", "revision": 3}
        assert index.add_document("router deployment", metadata=metadata) == 0
        index.add_document("router incident", metadata={"source": "incident"})
        hit = index.search("deployment")[0]
        assert hit == {"doc_id": 0, "score": hit["score"], "metadata": metadata}
    finally:
        index.close()


def test_bm25_index_leaves_default_parameters_to_rust(monkeypatch):
    from ish import _kernel

    calls = []
    original = _kernel.call

    def invoke(operation, payload):
        calls.append((operation, payload))
        return original(operation, payload)

    monkeypatch.setattr(_kernel, "call", invoke)
    index = BM25Index()
    assert calls == [("bm25.create", {})]
    index.close()


@pytest.mark.asyncio
async def test_context_and_memory_persist_by_namespace_across_logger_reopen(tmp_path):
    db_path = tmp_path / "agent-state.db"
    logger = PersistenceStore(path=str(db_path))
    first_context = ContextStore(persistence=logger, namespace="tenant-a")
    first_context.set("working", {"step": 3, "status": "active"})
    first_memory = MemoryStore(persistence=logger, namespace="user-17", default_scope="profile")
    first_memory.store("preference", "prefers concise answers")
    logger.close()

    reopened_logger = PersistenceStore(path=str(db_path))
    reopened_context = ContextStore(persistence=reopened_logger, namespace="tenant-a")
    reopened_memory = MemoryStore(
        persistence=reopened_logger, namespace="user-17", default_scope="profile"
    )
    isolated_context = ContextStore(persistence=reopened_logger, namespace="tenant-b")
    isolated_memory = MemoryStore(
        persistence=reopened_logger, namespace="user-18", default_scope="profile"
    )

    assert reopened_context.get("working")["value"] == {"step": 3, "status": "active"}
    assert reopened_memory.get("preference", scope="profile") == "prefers concise answers"
    assert reopened_memory.search("concise", scope="profile")["results"][0]["key"] == "preference"
    assert isolated_context.get("working") is None
    assert isolated_memory.get("preference", scope="profile") is None
    reopened_logger.close()


@pytest.mark.asyncio
async def test_trace_status_is_normalized_by_rust_before_python_reads(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "trace-status.db"))
    logger.start_trace(trace_id="mixed", agent_name="agent")
    logger.finish_trace(trace_id="mixed", status="FaIlEd")
    logger.start_trace(trace_id="empty", agent_name="agent")
    logger.finish_trace(trace_id="empty", status="")

    traces = {trace["trace_id"]: trace for trace in logger.list_traces()}
    assert traces["mixed"]["status"] == "failed"
    assert traces["empty"]["status"] == "completed"
    logger.close()


@pytest.mark.asyncio
async def test_context_and_memory_namespace_validation_surfaces_rust_error(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "namespace-validation.db"))
    try:
        with pytest.raises(
            RuntimeError, match="persistence_handle and namespace must not be empty"
        ):
            ContextStore(persistence=logger, namespace="  ")
        with pytest.raises(
            RuntimeError, match="persistence_handle and namespace must not be empty"
        ):
            MemoryStore(persistence=logger, namespace="  ")
        with pytest.raises(
            RuntimeError,
            match="persistence_handle and namespace must be provided together",
        ):
            ContextStore(namespace="tenant-a")
    finally:
        logger.close()


@pytest.mark.asyncio
async def test_default_independent_agent():
    """Verify that an agent with no context has zero extra context tools and runs as a pure function."""
    agent = host_of(Agent(request=AgentRequest(
        agent_name="independent_agent",
        model_provider=host_model(MockModel(
            [ModelResponse(content="I am pure and independent.", tool_calls=[])]
        )),
    )))
    assert agent.context is None
    assert "write_context" not in agent.primitives
    assert "read_context" not in agent.primitives
    assert "list_context" not in agent.primitives
    assert "write_artifact" not in agent.primitives

    res = await agent.run_async("Hello")
    assert "I am pure and independent." in res.content


@pytest.mark.asyncio
async def test_context_in_memory_kv():
    """Verify in-memory working context key-value operations and agent tools."""
    ctx = ContextStore()
    ctx.set("project", "Apollo")
    ctx.set("status", "active")
    assert ctx.get("project")["value"] == "Apollo"
    assert ctx.has("status") is True
    assert ctx.has("nonexistent") is False

    ctx.set(
        "finding_1",
        "Elevated pressure noted",
        author="sensor_agent",
        description="Vital signal",
    )
    assert ctx.get("finding_1")["value"] == "Elevated pressure noted"

    entries = ctx.list()
    assert len(entries) == 3
    assert any(
        e["key"] == "finding_1" and e["author"] == "sensor_agent" for e in entries
    )

    ctx.delete("finding_1")
    assert ctx.has("finding_1") is False

    revision = ctx.set("revisioned", "value")
    with pytest.raises(RevisionConflictError, match="Conflict on key 'revisioned'"):
        ctx.set("revisioned", "stale", expected_rev=0)
    assert ctx.set("revisioned", "updated", expected_rev=revision) == revision + 1
    revision += 1
    with pytest.raises(RevisionConflictError, match="Conflict on key 'revisioned'"):
        ctx.delete("revisioned", expected_rev=revision + 1)
    assert ctx.delete("revisioned", expected_rev=revision)["deleted"] is True
    assert ctx.set("new-revisioned", "created", expected_rev=0) == 1

    with pytest.raises((TypeError, ValueError)):
        ctx.set("opaque", object())

    # Mount into agent
    agent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="write_context",
                        arguments={"key": "summary", "value": "All clear."},
                    ),
                ],
            ),
            ModelResponse(content="Context updated successfully.", tool_calls=[]),
        ]
    )
    agent = host_of(Agent(request=AgentRequest(
        agent_name="updater",
        model_provider=host_model(agent_model),
        context=ctx,
    )))
    assert "write_context" in agent.primitives
    assert "read_context" in agent.primitives
    assert "list_context" in agent.primitives

    res = await agent.run_async("Save summary")
    assert res.content == "Context updated successfully."
    assert ctx.get("summary")["value"] == "All clear."


@pytest.mark.asyncio
async def test_context_storage_artifacts(tmp_path):
    """Verify file storage and artifact tools when storage_dir is configured."""
    ctx = ContextStore(storage_dir=str(tmp_path / "artifacts"))
    assert Path(ctx.storage_directory).exists()

    # File operations
    written = ctx.write_file("analysis/result.json", '{"score": 95}')
    assert Path(written["path"]).exists()
    assert ctx.read_file("analysis/result.json") == '{"score": 95}'

    # Path traversal protection
    with pytest.raises(IshError, match="Access outside storage_dir is denied"):
        ctx.write_file("../forbidden.txt", "exploit")

    with pytest.raises(IshError, match="Access outside storage_dir is denied"):
        ctx.read_file("../forbidden.txt")

    # Agent with artifact tools
    agent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="read_artifact",
                        arguments={"filename": "analysis/result.json"},
                    ),
                ],
            ),
            ModelResponse(content="Read the file.", tool_calls=[]),
        ]
    )
    agent = host_of(Agent(request=AgentRequest(
        agent_name="reader_agent",
        model_provider=host_model(agent_model),
        context=ctx,
    )))
    assert "write_artifact" in agent.primitives
    assert "read_artifact" in agent.primitives
    assert "list_artifacts" in agent.primitives

    res = await agent.run_async("Read result")
    assert res.content == "Read the file."


def test_context_storage_path_policy_is_rust_owned_without_a_root():
    ctx = ContextStore()
    with pytest.raises(IshError, match="storage"):
        ctx.read_file("notes.txt")


@pytest.mark.asyncio
async def test_shared_context_multi_agent():
    """Verify that multiple agents share the same context object and can collaborate."""
    shared_ctx = ContextStore()

    sub_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="write_context",
                        arguments={"key": "sub_finding", "value": "Found issue X"},
                    ),
                ],
            ),
            ModelResponse(content="Subagent completed task.", tool_calls=[]),
        ]
    )
    sub = Agent(request=AgentRequest(agent_name="specialist", model_provider=host_model(sub_model), context=shared_ctx))

    parent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "specialist",
                            "prompt": "Check issue",
                        },
                    ),
                ],
            ),
            ModelResponse(content="Parent finished.", tool_calls=[]),
        ]
    )
    parent = Agent(request=AgentRequest(
        agent_name="orchestrator", model_provider=host_model(parent_model), subagents=[sub], context=shared_ctx
    ))

    await parent.run_async("Run investigation")
    assert shared_ctx.get("sub_finding")["value"] == "Found issue X"


@pytest.mark.asyncio
async def test_isolated_subagent_boundary():
    """Verify that an agent with context=None is isolated and does not share parent's context."""
    shared_ctx = ContextStore()
    shared_ctx.set("confidential", "secret_value")

    # Sub A has context=None -> isolated by definition
    sub_a = host_of(Agent(request=AgentRequest(agent_name="isolated_worker", instructions="Worker")))
    # Sub B explicitly mounts the shared context
    sub_b = host_of(Agent(request=AgentRequest(
        agent_name="collaborative_worker", instructions="Worker", context=shared_ctx
    )))

    parent = Agent(request=AgentRequest(
        agent_name="boss",
        context=shared_ctx,
        subagents=[sub_a, sub_b],
    ))

    # Sub A has context=None: zero context tools, completely isolated
    assert sub_a.context is None
    assert "write_context" not in sub_a.primitives
    assert "read_context" not in sub_a.primitives

    # Sub B has context=shared_ctx: shares context with parent
    assert sub_b.context is shared_ctx
    assert "write_context" in sub_b.primitives
    assert sub_b.context.get("confidential")["value"] == "secret_value"




@pytest.mark.asyncio
async def test_delegation_prompt_preparation_uses_rust_selected_source_data(monkeypatch):
    import json
    from ish import _ish_core

    received = []

    async def capture(payload: str) -> str:
        received.append(payload)
        return "captured"

    capture = tool(
        capture,
        name="capture",
        description="Capture a delegated source value.",
        parameters={
            "type": "object",
            "properties": {"payload": {"type": "string"}},
            "required": ["payload"],
        },
    )
    specialist = host_of(Agent(request=AgentRequest(
        agent_name="analyst",
        model_provider=host_model(MockModel(
            [
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="capture",
                            arguments={"payload": "$SOURCE_DATA:telemetry"},
                        )
                    ]
                ),
                ModelResponse(content="done", tool_calls=[]),
            ]
        )),
        tools=[capture],
    )))
    parent = host_of(Agent(request=AgentRequest(
        agent_name="orchestrator",
        model_provider=host_model(MockModel()),
        subagents=[specialist],
        auto_virtualize=True,
        virtualize_threshold=1,
    )))
    parent.runner.source_data = {
        "telemetry": "relevant telemetry value " + ("x" * 100),
        "billing_secret": "unrelated sensitive data",
    }
    original = _ish_core.ish_invoke_json_py
    requests = []

    def record_request(operation, payload):
        if operation == "subagent.task.prepare":
            requests.append(json.loads(payload))
        return original(operation, payload)

    monkeypatch.setattr(_ish_core, "ish_invoke_json_py", record_request)
    prompt = parent._build_subagent_prompt(
        "Analyze the telemetry and report the database shard.",
        sub_agent=specialist,
    )

    assert {item["key"] for item in requests[0]["source_data"]} == {
        "telemetry",
        "billing_secret",
    }
    assert "relevant telemetry value" in prompt
    assert "unrelated sensitive data" not in prompt
    assert dict(specialist.runner.inherited_source_data) == {
        "telemetry": "relevant telemetry value " + ("x" * 100)
    }
    assert "$DATA:" not in prompt
    result = await specialist.run_async(prompt)
    assert result.content == "done"
    assert received == ["relevant telemetry value " + ("x" * 100)]


async def test_event_bus_signaling():
    """Verify Rust-backed Pub/Sub EventBus polling."""
    bus = EventBus()
    subscription = bus.subscribe(pattern="alerts.*")

    agent_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="publish_event",
                        arguments={"topic": "alerts.warning", "message": "High temp!"},
                    ),
                ],
            ),
            ModelResponse(content="Alert dispatched.", tool_calls=[]),
        ]
    )
    agent = Agent(request=AgentRequest(agent_name="notifier", model_provider=host_model(agent_model), tools=bus.agent_tools()))

    res = await agent.run_async("Trigger alert")
    assert res.content == "Alert dispatched."
    assert bus.poll(subscription)["messages"] == ['"High temp!"']


def test_event_bus_rust_payload_projection_preserves_json_string_values():
    bus = EventBus()
    event = bus.publish("payload.string", payload="123")
    assert event["payload"] == '"123"'
    assert bus.history()[-1]["payload"] == '"123"'


@pytest.mark.asyncio
async def test_event_bus_clear_only_clears_rust_history():
    bus = EventBus()
    subscription = bus.subscribe(pattern="clear.*")
    bus.publish("clear.before", payload="before")
    before = bus.poll(subscription)

    bus.clear_history()
    bus.publish("clear.after", payload="after")
    after = bus.poll(subscription)

    assert before["messages"] == ['"before"']
    assert after["messages"] == ['"after"']
    assert [event["payload"] for event in bus.history()] == ['"after"']


@pytest.mark.asyncio
async def test_event_bus_direct_messaging():
    """Verify asynchronous point-to-point messaging via EventBus targeted topics."""
    bus = EventBus()

    bus.publish("inbox.agent_b", payload="Hello B", source="agent_a")
    assert len(bus.inbox("agent_b", unread_only=True)) == 1

    b_tools = bus.agent_tools(agent_name="agent_b")
    b_model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(name="check_inbox", arguments={}),
                ],
            ),
            ModelResponse(content="Received message from A.", tool_calls=[]),
        ]
    )
    agent_b = Agent(request=AgentRequest(agent_name="agent_b", model_provider=host_model(b_model), tools=b_tools))

    res = await agent_b.run_async("Check messages")
    assert res.content == "Received message from A."
    # Inbox should now be empty of unread messages
    unread = bus.inbox("agent_b", unread_only=True)
    assert len(unread) == 0




def test_event_bus_exposes_rust_pollable_subscriptions_alongside_callbacks():
    bus = EventBus(grammar="mqtt")
    assert bus.topic_grammar == "mqtt"
    subscription = bus.subscribe(pattern="orders.+.created")

    event = bus.publish("orders.42.created", payload={"order_id": 42})
    result = bus.poll(subscription)

    assert event["topic"] == "orders.42.created"
    assert result == {"messages": ['{"order_id":42}'], "lagged": 0}
    assert bus.unsubscribe(subscription) is True
    with pytest.raises(IshError, match="Invalid event subscription"):
        bus.poll(subscription)




def test_event_bus_rejects_invalid_diagnostic_capacity():
    with pytest.raises(IshError, match="diagnostic_capacity must be at least 1"):
        EventBus(diagnostic_capacity=0)


def test_event_bus_leaves_json_payload_validation_to_marshalling_and_rust():
    bus = EventBus()
    with pytest.raises(TypeError):
        bus.publish("events.invalid", payload={"value": object()})
    with pytest.raises((ValueError, IshError)):
        bus.publish("events.invalid", payload={"value": float("nan")})


def test_context_progressive_reading_methods():
    ctx = ContextStore()
    # Test threshold gating (<300 lines returns full text)
    small_text = "Line 1\nLine 2\nLine 3"
    ctx.set("small", small_text)
    res = ctx.read_lines("small", start_line=1, end_line=2)
    assert res is not None
    assert res["total_lines"] == 3
    assert res["content"] == small_text
    assert res["has_more"] is False

    # Test >300 lines slicing
    large_lines = [f"Server log entry {i}" for i in range(1, 400)]
    ctx.set("large", "\n".join(large_lines))
    res = ctx.read_lines("large", start_line=10, end_line=15)
    assert res is not None
    assert res["total_lines"] == 399
    assert res["start_line"] == 10
    assert res["end_line"] == 15
    assert res["has_more"] is True
    assert "Server log entry 10" in res["content"]
    assert "Server log entry 15" in res["content"]
    default_lines = ctx.read_lines("large")
    assert default_lines is not None
    assert default_lines["start_line"] == 1
    assert default_lines["end_line"] == 1
    assert default_lines["content"] == "Server log entry 1"

    # Test byte slice with UTF-8 preservation
    ctx.set("bytes_key", "Hello 🌍 World!")
    res_b = ctx.read_bytes("bytes_key", offset=0, limit=5)
    assert res_b is not None
    assert res_b["content"] == "Hello"
    default_bytes = ctx.read_bytes("bytes_key")
    assert default_bytes is not None
    assert default_bytes["offset"] == 0
    assert default_bytes["content"] == "Hello 🌍 World!"

    # Test grep with context lines
    ctx.set("logs", "INFO ok\nWARN db timeout\nERROR connection refused\nDEBUG done")
    matches = ctx.grep("logs", r"ERROR.*")
    assert len(matches) == 1
    assert matches[0]["line_number"] == 3
    assert "connection refused" in matches[0]["line_text"]
    assert "WARN db timeout" in matches[0]["context_before"]


def test_context_unsigned_limit_arguments_are_validated_by_rust(monkeypatch):
    import ish.facades as facades_module

    ctx = ContextStore()
    ctx.set("document", "# Heading\nalpha beta\nsecond line")
    calls = []
    rust_call = facades_module._call

    def observe_rust_call(operation, payload):
        calls.append((operation, payload))
        return rust_call(operation, payload)

    monkeypatch.setattr(facades_module, "_call", observe_rust_call)
    checks = [
        (
            lambda: ctx.read_bytes("document", offset=-1),
            "offset must be a non-negative integer",
        ),
        (
            lambda: ctx.read_bytes("document", limit=1.5),
            "limit must be a non-negative integer",
        ),
        (
            lambda: ctx.read_lines("document", start_line=-1),
            "start_line must be a non-negative integer",
        ),
        (
            lambda: ctx.grep("document", "alpha", context_lines=-1),
            "context_lines must be a non-negative integer",
        ),
        (
            lambda: ctx.grep("document", "alpha", max_matches=True),
            "max_matches must be a non-negative integer",
        ),
        (
            lambda: ctx.search_formatted("document", "alpha", max_matches=-1),
            "max_matches must be a non-negative integer",
        ),
        (
            lambda: ctx.search_document("document", "alpha", limit=-1),
            "limit must be a non-negative integer",
        ),
        (
            lambda: ctx.compare_document("document", [{"label": "a", "query": "alpha"}], limit_each=-1),
            "limit_each must be a non-negative integer",
        ),
        (
            lambda: ctx.read_document("document", start_line=-1),
            "start_line must be a non-negative integer",
        ),
        (
            lambda: ctx.section("document", heading="Heading", max_depth=-1),
            "max_depth must be a non-negative integer or null",
        ),
        (
            lambda: ctx.section("document", heading="Heading", index=1.5),
            "index must be a non-negative integer or null",
        ),
    ]
    for operation, message in checks:
        calls.clear()
        with pytest.raises(IshError, match=message):
            operation()
        assert calls, "invalid limit must reach its Rust context operation"


@pytest.mark.asyncio
async def test_context_progressive_tools():
    ctx = ContextStore()
    large_lines = [f"Row {i}: metric_value={i * 10}" for i in range(1, 350)]
    large_lines[150] = "Row 151: CRITICAL_FAILURE error_code=500"
    ctx.set("metrics", "\n".join(large_lines))

    tools_by_name = {t.name: t for t in ctx.agent_tools()}
    assert "grep_context" in tools_by_name
    assert "read_context_slice" in tools_by_name

    # Test grep_context tool invocation
    grep_res = await tools_by_name["grep_context"](
        key="metrics", pattern="CRITICAL_FAILURE"
    )
    assert "L151: Row 151: CRITICAL_FAILURE" in grep_res

    # Test read_context_slice tool invocation
    slice_res = await tools_by_name["read_context_slice"](
        key="metrics", start_line=150, end_line=152
    )
    assert "Lines 150-152 of 349" in slice_res
    assert "CRITICAL_FAILURE" in slice_res


@pytest.mark.asyncio
async def test_dynamic_tool_visibility_gating():
    """Verify blackboard read tools are suppressed on empty context and activated once a key is written."""
    ctx = ContextStore()
    captured_tool_schemas = []

    class InspectingModel:
        def __init__(self):
            self.turn = 0

        async def generate_async(self, history, tools=None, chunks=None, **kwargs):
            tool_names = []
            for t in tools or []:
                if isinstance(t, dict) and "function" in t:
                    tool_names.append(t["function"]["name"])
                elif hasattr(t, "name"):
                    tool_names.append(t.name)
                elif isinstance(t, dict) and "name" in t:
                    tool_names.append(t["name"])
            captured_tool_schemas.append(tool_names)
            self.turn += 1
            if self.turn == 1:
                # Turn 1: model writes a key
                return ModelResponse(
                    content="",
                    tool_calls=[
                        ToolCall(
                            name="write_context",
                            arguments={"key": "incident", "value": "cpu spike"},
                        ),
                    ],
                )
            return ModelResponse(content="Investigation complete.", tool_calls=[])

    model = InspectingModel()
    agent = Agent(request=AgentRequest(agent_name="gate_tester", model_provider=host_model(model), context=ctx))

    res = await agent.run_async("Investigate CPU")
    assert res.content == "Investigation complete."
    assert len(captured_tool_schemas) == 2

    # Turn 1: read_context, grep_context, and read_context_slice MUST be suppressed
    turn_1_tools = captured_tool_schemas[0]
    assert "write_context" in turn_1_tools
    assert "read_context" not in turn_1_tools
    assert "grep_context" not in turn_1_tools
    assert "read_context_slice" not in turn_1_tools

    # Turn 2: once write_context was called, read tools MUST be activated
    turn_2_tools = captured_tool_schemas[1]
    assert "write_context" in turn_2_tools
    assert "read_context" in turn_2_tools
    assert "grep_context" in turn_2_tools
    assert "read_context_slice" in turn_2_tools


def test_context_phase2_occ_and_surgical_edits():
    ctx = ContextStore()
    rev1 = ctx.set("note", "Initial draft", author="alice")
    assert rev1 == 1

    # append with matching expected_rev
    rev2 = ctx.append("note", "Additional paragraph", author="bob", expected_rev=1)
    assert rev2 == 2
    assert "Initial draft\nAdditional paragraph" in ctx.get("note")["value"]

    # append with stale expected_rev raises (OCC conflict)
    with pytest.raises(RevisionConflictError, match="Conflict on key"):
        ctx.append("note", "Third line", author="charlie", expected_rev=1)

    # replace_lines
    rev3 = ctx.replace_lines(
        "note", "Revised second line", start_line=2, end_line=2, author="alice", expected_rev=2
    )
    assert rev3 == 3
    assert ctx.get("note")["value"] == "Initial draft\nRevised second line"

    # replace_lines with stale expected_rev raises ValueError
    with pytest.raises(RevisionConflictError, match="Conflict on key"):
        ctx.replace_lines("note", "Conflict draft", start_line=1, end_line=1, author="bob", expected_rev=2)

    json_rev = ctx.set("json-note", {"state": "draft"})
    assert (
        ctx.patch("json-note", "state", "reviewed", expected_rev=json_rev)
        == json_rev + 1
    )
    with pytest.raises(RevisionConflictError, match="Conflict on key"):
        ctx.patch("json-note", "state", "stale", expected_rev=json_rev)
    assert ctx.get("json-note")["value"]["state"] == "reviewed"


def test_context_phase2_formatted_envelopes():
    ctx = ContextStore()
    lines = [f"Line {i}" for i in range(1, 201)]
    lines[4] = ""  # blank line 5
    ctx.set("doc", "\n".join(lines), author="system")

    # read_formatted slice
    slice_out = ctx.read_formatted_slice("doc", start_line=1, end_line=10)
    assert "[Blackboard Slice: key='doc' | Lines 1-10 of 200 | rev 1]" in slice_out
    assert " 1 | Line 1" in slice_out
    assert " 5 | " in slice_out  # preserved blank line
    assert "[End of requested slice]" in slice_out

    # read_formatted clamped at 150 lines
    clamped_out = ctx.read_formatted_slice("doc", start_line=1, end_line=200)
    assert "[Blackboard Slice: key='doc' | Lines 1-150 of 200 | rev 1]" in clamped_out
    assert "Output clamped at 150 lines" in clamped_out

    # search_formatted
    ctx.set("code", "def foo():\n    x = 42\n    return x\n")
    search_out = ctx.search_formatted("code", "42")
    assert "Match at line 2:" in search_out
    assert "1 | def foo():" in search_out
    assert "2 |     x = 42" in search_out
    assert "3 |     return x" in search_out

    # list_formatted
    list_out = ctx.list_formatted()
    assert "- doc: 200 lines" in list_out
    assert "- code: 3 lines" in list_out
    assert "[rev 1]" in list_out


@pytest.mark.asyncio
async def test_context_phase2_unified_blackboard_tool():
    ctx = ContextStore()
    tools_by_name = {t.name: t for t in ctx.agent_tools()}
    assert "blackboard" in tools_by_name
    bb = tools_by_name["blackboard"]

    # Test schema is domain-neutral and mechanical
    schema = bb.parameters
    assert schema["type"] == "object"
    props = schema["properties"]
    assert set(props["action"]["enum"]) >= {
        "list",
        "search",
        "read",
        "write",
        "append",
        "replace_lines",
    }
    assert "contract" not in json.dumps(schema).lower()
    assert "server_log" not in json.dumps(schema).lower()

    # 1. action: write
    res_w = await bb(action="write", key="report", content="Header\nBody\nFooter")
    assert "Successfully wrote key 'report' [rev 1]" in res_w

    # 2. action: list
    res_l = await bb(action="list")
    assert "- report: 3 lines" in res_l

    # 3. action: read
    res_r = await bb(action="read", key="report", start_line=1, end_line=2)
    assert "lines=1-2 of 3; format=text" in res_r
    assert "1 | Header" in res_r
    assert "2 | Body" in res_r

    # 4. action: search
    res_s = await bb(action="search", key="report", query="Body")
    assert "relevance=" in res_s
    assert "Body" in res_s

    # 5. action: append
    res_a = await bb(action="append", key="report", content="Appendix", expected_rev=1)
    assert "Successfully appended to key 'report' [rev 2]" in res_a

    # 6. action: replace_lines
    res_rep = await bb(
        action="replace_lines",
        key="report",
        start_line=2,
        end_line=2,
        content="Updated Body",
        expected_rev=2,
    )
    assert "Successfully replaced lines 2-2 in key 'report' [rev 3]" in res_rep

    # 7. OCC conflict check via tool
    res_conf = await bb(
        action="write", key="report", content="Overwriting", expected_rev=1
    )
    assert "Error: Conflict on key 'report'" in res_conf


@pytest.mark.asyncio
async def test_context_phase3_blackboard_shared_actions():
    ctx = ContextStore()
    tools_by_name = {t.name: t for t in ctx.agent_tools(agent_name="agent_x")}
    bb = tools_by_name["blackboard"]

    # 1. Schema check
    schema = bb.parameters
    assert schema["type"] == "object"
    props = schema["properties"]
    expected_actions = [
        "list",
        "inspect",
        "search",
        "compare",
        "grep",
        "read",
        "full_read",
        "section",
        "project",
        "remember",
        "evidence",
        "write",
        "append",
        "replace_lines",
        "patch",
        "delete",
    ]
    assert props["action"]["enum"] == expected_actions
    assert "heading" in props
    assert "path" in props
    assert "max_depth" in props
    assert "index" in props
    assert bb.description

    # 2. Markdown fence immunity & section action
    doc = """# API Guide
Intro text.

```bash
# comment inside code block
curl -X GET http://localhost/api
```

~~~
# tildes code block comment
exit 0
~~~

## Endpoints
List of endpoints.

### Authentication
OAuth2 details.

### Authentication
API Key fallback details.

## Troubleshooting
Common issues.
"""
    await bb(action="write", key="api_docs", content=doc)

    # Outline (when heading is omitted)
    outline = await bb(action="section", key="api_docs")
    assert "[Blackboard Document Outline: key='api_docs'" in outline
    assert "# API Guide (line 1)" in outline
    assert "## Endpoints (line 14)" in outline
    assert "### Authentication (line 17)" in outline
    assert "### Authentication (line 20, index 2)" in outline
    assert "## Troubleshooting (line 23)" in outline
    assert "comment inside code block" not in outline

    # Read section (extracts child subsections up to equal/higher rank)
    sec = await bb(action="section", key="api_docs", heading="Endpoints")
    assert "[Blackboard Section: key='api_docs' heading='Endpoints'" in sec
    assert "List of endpoints." in sec
    assert "OAuth2 details." in sec
    assert "API Key fallback details." in sec
    assert "Common issues." not in sec

    # Read section with max_depth
    sec_shallow = await bb(
        action="section", key="api_docs", heading="Endpoints", max_depth=2
    )
    assert "List of endpoints." in sec_shallow
    assert "OAuth2 details." not in sec_shallow

    # Disambiguate duplicate heading by index
    sec_idx2 = await bb(
        action="section", key="api_docs", heading="Authentication", index=2
    )
    assert "API Key fallback details." in sec_idx2
    assert "OAuth2 details." not in sec_idx2

    # 3. JSON Project and Patch actions
    app_data = {
        "service": "auth-service",
        "ports": [8080, 8443],
        "users": [
            {"id": 1, "name": "Alice", "role": "admin"},
            {"id": 2, "name": "Bob", "role": "viewer"},
        ],
        "limits": {"rate": 100},
    }
    await bb(action="write", key="config.json", content=json.dumps(app_data))

    # Dot notation
    p_dot = await bb(action="project", key="config.json", path="users.0.name")
    assert "Alice" in p_dot

    # Bracket notation
    p_bracket = await bb(action="project", key="config.json", path="$.users[1].role")
    assert "viewer" in p_bracket

    # RFC 6901 pointer
    p_rfc = await bb(action="project", key="config.json", path="/limits/rate")
    assert "100" in p_rfc

    # Patch in-place
    res_patch = await bb(
        action="patch",
        key="config.json",
        path="limits.rate",
        content="500",
        expected_rev=1,
    )
    assert (
        "Successfully patched path 'limits.rate' in key 'config.json' [rev 2]"
        in res_patch
    )
    p_patched = await bb(action="project", key="config.json", path="limits.rate")
    assert "500" in p_patched

    # Patch invalid JSON is rejected
    res_invalid = await bb(
        action="patch",
        key="config.json",
        path="limits.rate",
        content="{broken",
        expected_rev=2,
    )
    assert "Error:" in res_invalid

    # 4. Action: delete with OCC
    # Conflict on bad revision
    del_conf = await bb(action="delete", key="config.json", expected_rev=1)
    assert "Error: Conflict on key 'config.json'" in del_conf
    assert ctx.has("config.json")

    # Success on correct revision
    del_ok = await bb(action="delete", key="config.json", expected_rev=2)
    assert "Successfully deleted key 'config.json' [rev 2]" in del_ok
    assert not ctx.has("config.json")

    # 5. Dual safety clamping (byte clamp on giant single line)
    giant_line = "A" * 30000
    await bb(action="write", key="giant", content=giant_line)
    giant_read = await bb(action="read", key="giant")
    assert "large reads are progressive by default" in giant_read


@pytest.mark.asyncio
async def test_progressive_document_tool_uses_shared_rust_schema_and_actions():
    assert mark_prompt_cacheable(content="stable instructions") == {
        "type": "text",
        "text": "stable instructions",
        "cache_control": {"type": "ephemeral"},
    }
    ctx = ContextStore()
    ctx.set("source", "# Runbook\nRestart the catalog service.")
    tool = ctx.agent_tools(
        agent_name="reviewer", blackboard_only=True, default_key="source"
    )[0]

    assert tool.parameters["properties"]["action"]["enum"]
    result = await tool(action="search", query="catalog service")
    assert "catalog service" in result

    result = await tool(action="write", content="replacement")
    assert "Successfully wrote key 'source'" in result
    assert ctx.get("source")["value"] == "replacement"

    progressive = ProgressiveContext(ctx)
    assert [item.name for item in progressive.agent_tools(agent_name="reviewer")] == ["blackboard"]


def test_context_store_alias_exports_same_rust_store():
    from ish import ContextStore
    from ish.context import ContextStore as ContextSubmoduleStore

    assert ContextSubmoduleStore is ContextStore
    store = ContextStore()
    store.set("shared_key", {"ok": True}, author="python")
    assert store.get("shared_key")["value"] == {"ok": True}

