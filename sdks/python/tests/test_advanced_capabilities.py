from mock_model import MockModel
import asyncio
import json
import math
import os
import shutil
import tempfile
import pytest
from ish import (
    Agent,
    Tool,
    tool,
    PermissionRule,
    PermissionsManager,
    mark_prompt_cacheable,
    PlanStep,
    Plan,
    AgentsMdMemory,
    MemoryStore,
    AsyncJobStore,
    BoundedMailbox,
    DurableMailbox,
    ACPServer,
    AGUIEvent,
    A2AMessage,
    A2ARouter,
    AGUIEvent,
    ApprovalRequired,
    ToolCall,
    filesystem_tools,
    eval_code,
    load_mcp_tools,
    RemoteMCPClient,
    ModelResponse,
    SQLiteLogger,
)


# -------------------------------------------------------------
# 1. Declarative Permissions Tests
# -------------------------------------------------------------
def test_permissions_manager_glob_rules():
    rules = [
        PermissionRule(paths=[".env*", "secrets/**"], operations=["*"], mode="deny"),
        PermissionRule(
            paths=["workspace/**"], operations=["read", "write"], mode="allow"
        ),
    ]
    pm = PermissionsManager(rules=rules, default_mode="deny")

    # Protected paths should be denied
    assert pm.check("read", ".env") is False
    assert pm.check("read", ".env.local") is False
    assert pm.check("read", "secrets/key.pem") is False

    # Allowed workspace paths
    assert pm.check("read", "workspace/code.py") is True
    assert pm.check("write", "workspace/sub/test.txt") is True

    # Other paths default to deny
    assert pm.check("read", "/etc/passwd") is False

    explanation = pm.explain_tool("read_file", ".env.local")
    assert explanation["allowed"] is False
    assert explanation["source"] == "rule"
    assert explanation["matched_rule_index"] == 0
    assert explanation["matched_pattern"] == ".env*"
    assert "denied by rule 0" in explanation["reason"]
    defaulted = pm.explain("read", "/etc/passwd")
    assert defaulted["source"] == "default"
    assert defaulted["matched_rule_index"] is None


async def test_context_offload_interceptor():
    with tempfile.TemporaryDirectory() as tmpdir:
        offload_dir = os.path.join(tmpdir, "offload")

        @tool(name='dump_huge_data', description='Test helper for dump_huge_data.')
        async def dump_huge_data() -> str:
            return "A" * 500  # 500 bytes, well over 100 max_bytes

        class MockModelCaller:
            def __init__(self):
                self.turn = 0

            async def generate(self, messages, tools=None, on_chunk=None):
                from ish import ModelResponse, ToolCall

                self.turn += 1
                if self.turn == 1:
                    return ModelResponse(
                        content=None,
                        tool_calls=[
                            ToolCall(name="dump_huge_data", arguments={}, id="call_1")
                        ],
                    )
                return ModelResponse(content="Done processing huge output")

        agent = Agent(
            name="OffloadAgent",
            model=MockModelCaller(),
            tools=[dump_huge_data],
            context_offload={
                "max_bytes": 100,
                "offload_dir": offload_dir,
                "preview_chars": 20,
            },
        )

        res = await agent.run("Dump data")
        assert res.content == "Done processing huge output"
        # Find tool message in history
        tool_msg = next(m for m in res.history if m.role == "tool")
        assert "[Output truncated: 500 bytes offloaded" in tool_msg.content
        assert os.path.exists(offload_dir)
        files = os.listdir(offload_dir)
        assert len(files) == 1
        with open(os.path.join(offload_dir, files[0])) as f:
            assert f.read() == "A" * 500


def test_prompt_caching_helper():
    block = mark_prompt_cacheable("System base prompt content")
    assert block["type"] == "text"
    assert block["cache_control"] == {"type": "ephemeral"}
    assert block["text"] == "System base prompt content"


# -------------------------------------------------------------
# 3. Structured Task Planning (update_plan) Tests
# -------------------------------------------------------------
# -------------------------------------------------------------
# 4. Memory (AGENTS.md & MemoryStore) Tests
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_agents_md_memory():
    with tempfile.TemporaryDirectory() as tmpdir:
        agents_md_path = os.path.join(tmpdir, "AGENTS.md")
        with open(agents_md_path, "w") as f:
            f.write("# AGENTS.md\n## Guidelines\n- Always write unit tests.\n")

        mem = AgentsMdMemory(path=agents_md_path)
        assert "Always write unit tests" in mem.load()

        # Appended notes must appear in the instructions returned by load().
        mem.append("Keep portable decision logic in Rust.")
        assert "Keep portable decision logic in Rust." in mem.load()

        # Append pitfall
        mem.append_pitfall(
            "Do not use mutable default arguments", context="Python 3.12"
        )
        content = mem.load()
        assert "## Pitfalls & Lessons Learned" in content
        assert "Do not use mutable default arguments" in content

        # Attach Rust-provided content explicitly; Agent has no Python-only
        # memory auto-mount option.
        agent = Agent(name="MemAgent", instructions=mem.load())
        assert "Always write unit tests" in agent.instructions
        assert "Keep portable decision logic in Rust." in agent.instructions
        assert "Do not use mutable default arguments" in agent.instructions


def test_agents_md_path_alias_resolution_is_rust_owned():
    from ish import _ish_core

    assert _ish_core.NativeAgentsMdMemory().path == "AGENTS.md"
    assert _ish_core.NativeAgentsMdMemory("preferred.md", "alias.md").path == "alias.md"
    assert _ish_core.NativeAgentsMdMemory("preferred.md", "").path == "preferred.md"


@pytest.mark.asyncio
async def test_scoped_memory_store():
    store = MemoryStore()
    tools = store.get_tools()
    persist_fn = next(t for t in tools if t.name == "persist_memory")
    recall_fn = next(t for t in tools if t.name == "recall_memory")

    await persist_fn(key="favorite_color", content="blue", scope="user")
    await persist_fn(key="database_host", content="10.0.0.1", scope="agent")

    assert store.get("favorite_color", scope="user") == "blue"
    assert store.get("database_host", scope="agent") == "10.0.0.1"

    recall_res = await recall_fn(query="favorite")
    assert "[USER] favorite_color: blue" in recall_res


@pytest.mark.asyncio
async def test_persist_memory_tool_uses_store_default_scope_when_scope_is_omitted():
    store = MemoryStore(scope="team")
    persist_fn = next(t for t in store.get_tools() if t.name == "persist_memory")

    await persist_fn(key="deployment", content="region=west")

    assert store.get("deployment", scope="team") == "region=west"
    assert store.get("deployment", scope="agent") is None


# -------------------------------------------------------------
# 5. Async Subagents (Non-blocking parallel delegation) Tests
# -------------------------------------------------------------




def test_public_async_job_store_uses_rust_backed_transitions(tmp_path):
    store = AsyncJobStore(str(tmp_path / "public-jobs.sqlite"))
    created = store.launch("worker-task", "prompt")
    assert store.get(created["job_id"])["prompt"] == "prompt"
    assert len(store.list()) == 1
    claim = store.claim("worker-a")
    assert claim["job_id"] == created["job_id"]
    renewed = store.renew(created["job_id"], "worker-a", claim["claim"]["token"])
    assert renewed["claim"]["worker_id"] == "worker-a"
    completed = store.complete_claimed(
        created["job_id"], "worker-a", claim["claim"]["token"], "done"
    )
    assert completed["status"] == "completed"
    assert completed["result"] == "done"
    store.close()
    with pytest.raises(RuntimeError, match="AsyncJobStore is closed"):
        store.list()


def test_python_mailboxes_expose_rust_stats_and_close(tmp_path):
    bounded = BoundedMailbox()
    bounded.send("events", "abc")
    assert bounded.stats() == {"len": 1, "current_bytes": 3}
    bounded.close()
    with pytest.raises(RuntimeError, match="BoundedMailbox is closed"):
        bounded.stats()

    path = str(tmp_path / "mailbox.sqlite")
    with DurableMailbox(path) as durable:
        durable.send("events", "abcd")
        assert durable.stats() == {"len": 1, "current_bytes": 4}
    with pytest.raises(RuntimeError, match="DurableMailbox is closed"):
        durable.pop()


def test_sandbox_profile_assessment_normalizes_and_fails_closed(tmp_path):
    from ish import assess_sandbox_profile

    root = str(tmp_path)
    capabilities = {
        "backend": "test-backend",
        "isolation_level": "process",
        "read_roots": True,
        "write_roots": True,
        "deny_network": True,
        "wall_time_limit": True,
        "cpu_time_limit": True,
        "memory_limit": True,
        "output_limit": True,
    }
    profile = {
        "read_roots": [root + "/sub/", root + "/sub"],
        "write_roots": [root],
        "network": "deny",
        "required_isolation": "process",
        "limits": {"wall_time_ms": 1000, "output_bytes": 1024},
    }
    plan = assess_sandbox_profile(profile, capabilities)
    assert plan["accepted"] is True
    assert plan["profile"]["read_roots"] == [root + "/sub"]
    unsupported = assess_sandbox_profile(
        profile, {**capabilities, "output_limit": False}
    )
    assert unsupported["accepted"] is False
    assert "output_limit" in unsupported["unsupported"]
    with pytest.raises(ValueError, match="must not contain"):
        assess_sandbox_profile(
            {**profile, "read_roots": [root + "/../escape"]}, capabilities
        )


# -------------------------------------------------------------
# 6. Protocols Tests (ACP, A2A, AG-UI)
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_acp_server_protocol():
    class DummyAgent:
        async def run(self, prompt: str):
            from ish.primitives.types import AgentResult

            return AgentResult(trace_id="tr_123", content=f"Echo: {prompt}", history=[])

    server = ACPServer(agent_runner=DummyAgent())

    # initialize
    init_res = await server.handle_message(
        '{"jsonrpc": "2.0", "id": 1, "method": "initialize"}'
    )
    assert init_res["result"]["serverInfo"]["name"] == "ish-acp"

    # session/create
    sess_res = await server.handle_message(
        '{"jsonrpc": "2.0", "id": 2, "method": "session/create"}'
    )
    session_id = sess_res["result"]["sessionId"]
    assert session_id.startswith("sess_")

    # session/prompt
    prompt_msg = f'{{"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {{"sessionId": "{session_id}", "prompt": "Hello ACP"}}}}'
    prompt_res = await server.handle_message(prompt_msg)
    assert prompt_res["result"]["response"] == "Echo: Hello ACP"
    assert server.session_status(session_id) == "ready"
    server.close()


@pytest.mark.asyncio
async def test_a2a_router_protocol():
    router = A2ARouter()

    async def math_handler(msg: A2AMessage):
        return {"result": 42, "from": msg.sender}

    router.register_endpoint("MathAgent", math_handler)

    res = await router.request(
        sender="Supervisor",
        recipient="MathAgent",
        action="query",
        payload={"calc": "6*7"},
    )
    assert res["result"] == 42
    assert res["from"] == "Supervisor"
    history = router.get_history()
    assert len(history) == 1
    assert history[0].recipient == "MathAgent"
    route = await router.request(
            sender="Supervisor",
            recipient="missing",
            action="query",
            payload={"calc": "1+1"},
        )
    assert route["status"] == "unknown_recipient"
    assert len(router.get_history()) == 1
    new_message = router.create_message(
        "Supervisor", "MathAgent", "event", {"event": "ready"}
    )
    assert router.append_message(new_message) is True
    assert len(router.get_history()) == 2
    assert router.unregister_endpoint("MathAgent") is True
    assert router.unregister_endpoint("MathAgent") is False
    router.close()


def test_a2a_router_omits_unset_limits_for_rust_defaults():
    import asyncio

    async def run():
        defaults = A2ARouter()
        defaults.register_endpoint("worker", lambda message: message.message_id)
        await defaults.send(
            A2AMessage(sender="client", recipient="worker", payload={"n": 1})
        )
        assert len(defaults.get_history()) == 1
        defaults.close()

        partial = A2ARouter(max_messages=1)
        partial.register_endpoint("worker", lambda message: message.message_id)
        for number in (1, 2):
            await partial.send(
                A2AMessage(
                    sender="client", recipient="worker", payload={"n": number}
                )
            )
        assert [message.payload["n"] for message in partial.get_history()] == [2]
        partial.close()

        explicit = A2ARouter(max_messages=12, max_bytes=2048)
        explicit.register_endpoint("worker", lambda message: message.message_id)
        await explicit.send(
            A2AMessage(sender="client", recipient="worker", payload={"n": 1})
        )
        assert len(explicit.get_history()) == 1
        explicit.close()

    asyncio.run(run())


def test_a2a_message_serializes_payload_as_json():
    with pytest.raises(TypeError):
        A2AMessage(sender="Sender", recipient="Receiver", payload=object())

    with pytest.raises(ValueError):
        A2AMessage(
            sender="Sender", recipient="Receiver", payload={"value": float("nan")}
        )

    # Payload validation still runs when callers supply metadata themselves.
    with pytest.raises(TypeError):
        A2AMessage(
            sender="Sender",
            recipient="Receiver",
            payload=object(),
            message_id="fixed",
            timestamp=1.0,
        )


@pytest.mark.asyncio
async def test_a2a_router_configures_bounded_history_and_latest_limit():
    router = A2ARouter(max_messages=2, max_bytes=1024)
    router.register_endpoint("Receiver", lambda message: message.message_id)

    for number in range(1, 4):
        await router.send(
            A2AMessage(
                sender="Sender",
                recipient="Receiver",
                action="event",
                payload={"number": number},
                correlation_id="run",
            )
        )

    history = router.get_history(correlation_id="run")
    assert [message.payload["number"] for message in history] == [2, 3]
    assert [message.payload["number"] for message in router.get_history(limit=1)] == [3]


@pytest.mark.asyncio
async def test_a2a_router_rejects_unretained_message_and_can_clear_history():
    router = A2ARouter(max_messages=2, max_bytes=80)
    router.register_endpoint("Receiver", lambda message: "sent")
    message = A2AMessage(
        sender="Sender", recipient="Receiver", action="event", payload="x" * 200
    )
    route = await router.send(message)
    assert route["status"] == "history_full"
    assert router.get_history() == []

    router = A2ARouter(max_messages=2, max_bytes=1024)
    router.register_endpoint("Receiver", lambda message: "sent")
    await router.send(
        A2AMessage(sender="Sender", recipient="Receiver", action="event", payload="ok")
    )
    assert len(router.get_history()) == 1
    router.clear()
    assert router.get_history() == []


@pytest.mark.asyncio


@pytest.mark.asyncio
async def test_agent_stream_events_have_stable_run_identity_and_order(tmp_path):
    agent = Agent(
        model=MockModel([ModelResponse(content="done")]),
        persistence=SQLiteLogger(db_path=str(tmp_path / "event-identity.db")),
    )
    events = [
        event async for event in agent.stream("hello", session_id="session-stream-1")
    ]

    assert events
    assert all(event.trace_id for event in events)
    assert all(event.session_id == "session-stream-1" for event in events)
    assert [event.sequence for event in events] == list(range(1, len(events) + 1))
    assert len({event.event_id for event in events}) == len(events)
    assert all(event.event_id.startswith(f"{events[0].trace_id}:") for event in events)
    payload = json.loads(events[-1].to_sse().split("data: ", 1)[1])
    assert payload["trace_id"] == events[-1].trace_id
    assert payload["session_id"] == "session-stream-1"
    assert payload["sequence"] == len(events)
    assert "timestamp" not in payload
    assert not hasattr(events[-1], "timestamp")






def test_agui_event_uses_rust_validation_for_type_and_timestamp():
    with pytest.raises(ValueError):
        AGUIEvent(event_type="unknown", data=None)  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        AGUIEvent(event_type="token", data="x", timestamp=float("nan"))


def test_agui_event_uses_rust_timestamp_when_omitted():
    event = AGUIEvent(event_type="token", data="hello")
    assert isinstance(event.timestamp, float)
    assert math.isfinite(event.timestamp) and event.timestamp > 0
    assert f'"timestamp": {event.timestamp}' in event.to_sse()


# -------------------------------------------------------------
# 7. Interactive Approval Gates (require_approval) Tests
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_granular_require_approval():
    @tool(
        name='dangerous_operation',
        description='Test helper for dangerous_operation.',
        requires_approval=True,
    )
    async def dangerous_operation(command: str) -> str:
        return f"Executed {command}"

    class MockCaller:
        async def generate(self, messages, tools=None, on_chunk=None):
            from ish import ModelResponse, ToolCall

            return ModelResponse(
                tool_calls=[
                    ToolCall(
                        name="dangerous_operation",
                        arguments={"command": "format c:"},
                        id="call_dang",
                    )
                ]
            )

    agent = Agent(
        name="SafeAgent",
        model=MockCaller(),
        tools=[dangerous_operation],
    )

    with pytest.raises(ApprovalRequired) as exc_info:
        await agent.run("Run format")

    assert (
        "Action 'dangerous_operation' requires manual approval" in exc_info.value.reason
    )
    assert exc_info.value.snapshot_id.startswith("snap_")


# -------------------------------------------------------------
# 8. Real-Time Token & Tool Streaming Tests
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_agent_realtime_streaming():
    class StreamingMockModel:
        def __init__(self):
            self.finished = False

        async def generate(self, messages, tools=None, on_chunk=None):
            from ish import ModelResponse

            if on_chunk:
                on_chunk("Hello")
                await asyncio.sleep(0.02)
                on_chunk(" streaming")
                await asyncio.sleep(0.02)
                on_chunk(" world!")
            self.finished = True
            return ModelResponse(content="Hello streaming world!")

    model = StreamingMockModel()
    agent = Agent(name="StreamAgent", model=model)
    events = []
    received_before_completion = False
    async for ev in agent.stream("Say hello"):
        events.append(ev)
        if ev.event_type == "token" and not model.finished:
            received_before_completion = True

    token_events = [e for e in events if e.event_type == "token"]
    done_events = [e for e in events if e.event_type == "done"]

    assert len(token_events) == 3
    assert [e.data for e in token_events] == ["Hello", " streaming", " world!"]
    assert received_before_completion
    assert len(done_events) == 1
    assert done_events[0].data["content"] == "Hello streaming world!"

    # Test SSE serialization
    sse_chunks = []
    async for sse in agent.stream_sse("Say hello"):
        sse_chunks.append(sse)
    assert any("event: token\n" in c and "streaming" in c for c in sse_chunks)


# -------------------------------------------------------------
# 9. Rust-backed in-memory scoped memory tests
# -------------------------------------------------------------
def test_scoped_memory_store_uses_the_shared_string_contract():
    store = MemoryStore()
    store.store(key="user_name", content="Alice", scope="user")
    store.store(key="architecture", content="Event-driven", scope="agent")

    assert store.get("user_name", scope="user") == "Alice"
    matches = store.search("Event-driven")
    assert len(matches) == 1
    assert matches[0].key == "architecture"
    assert not hasattr(store, "store_async")
    assert not hasattr(store, "get_async")
    assert not hasattr(store, "search_async")


def test_memory_store_rejects_unsupported_persistence_argument():
    with pytest.raises(TypeError, match="must be an ISh SQLiteLogger or PersistenceStore"):
        MemoryStore(persistence=object())


def test_memory_store_default_scope_comes_from_rust():
    from ish import _ish_core

    native_default = _ish_core.NativeMemoryStore()
    assert native_default.default_scope == "agent"
    assert _ish_core.NativeMemoryStore("team").default_scope == "team"

    default_store = MemoryStore()
    default_store.store("default-scope-key", "default-scope-value")
    assert (
        default_store.get("default-scope-key", scope="agent") == "default-scope-value"
    )

    custom_store = MemoryStore(scope="team")
    custom_store.store("custom-scope-key", "custom-scope-value")
    assert custom_store.get("custom-scope-key", scope="team") == "custom-scope-value"

    empty_scope_store = MemoryStore(scope="")
    empty_scope_store.store("empty-default-key", "empty-default-value")
    assert empty_scope_store.search("empty-default-value")[0].scope == ""


@pytest.mark.asyncio
async def test_memory_tool_schema_matches_rust_content_contract():
    from ish.memory import _invoke

    store = MemoryStore()
    descriptors = _invoke("memory.agent_tools", {"handle": store._handle})["tools"]
    tools = {item.name: item for item in store.get_tools()}
    persist_descriptor = next(item for item in descriptors if item["name"] == "persist_memory")
    persist = tools["persist_memory"]
    assert persist.parameters_schema == persist_descriptor["parameters"]
    assert persist.description == persist_descriptor["description"]
    assert persist.mutates == persist_descriptor["mutates"]
    assert persist.parameters_schema["required"] == ["key", "content"]
    assert "value" not in persist.parameters_schema["properties"]
    # Extra callback input is interpreted by the Rust memory tool contract; the
    # wrapper does not add a Python-only signature/schema rejection.
    assert await persist(key="cache-entry", value="unsupported alias") == '{"ok":true}'


@pytest.mark.asyncio
async def test_memory_prompt_mode_parameter_is_not_silently_accepted():
    store = MemoryStore()
    with pytest.raises(TypeError):
        store.get_system_prompt_block(two_tier=False)


# -------------------------------------------------------------
# 10. Streamable HTTP & SSE Server Tests
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_http_and_sse_server():
    import asyncio
    import json
    import urllib.request
    from ish import serve

    class ServerMockModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            from ish import ModelResponse

            if on_chunk:
                on_chunk("Server")
                on_chunk(" response")
            return ModelResponse(content="Server response")

    agent = Agent(name="HttpAgent", model=ServerMockModel())
    server = serve(agent, host="127.0.0.1", port=0)
    await server.start()
    base_url = f"http://127.0.0.1:{server.port}"

    def _get(path: str):
        with urllib.request.urlopen(f"{base_url}{path}", timeout=5) as resp:
            return resp.status, dict(resp.headers), resp.read().decode("utf-8")

    def _post(path: str, payload: dict):
        req = urllib.request.Request(
            f"{base_url}{path}",
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))

    try:
        # 1. Health check
        status, _, body = await asyncio.to_thread(_get, "/health")
        assert status == 200
        assert json.loads(body) == {"status": "ok"}

        # 2. POST /run
        status, run_json = await asyncio.to_thread(_post, "/run", {"prompt": "Test run"})
        assert status == 200
        assert run_json["content"] == "Server response"

        # 3. GET /stream (Server-Sent Events)
        status, headers, stream_body = await asyncio.to_thread(
            _get, "/stream?prompt=Test+stream"
        )
        assert status == 200
        content_type = next(
            (v for k, v in headers.items() if k.lower() == "content-type"), ""
        )
        assert "text/event-stream" in content_type
        assert "Server" in stream_body
    finally:
        await server.close()


# -------------------------------------------------------------
# 11. Virtual Filesystem Deletion & In-Process Code Evaluation
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_delete_tool_and_eval_code():
    with tempfile.TemporaryDirectory() as tmpdir:
        tools = filesystem_tools(root_dir=tmpdir)
        write_fn = next(t for t in tools if t.name == "write_file")
        delete_fn = next(t for t in tools if t.name == "delete")

        # 1. Create file and delete
        await write_fn(path="temp.txt", content="temporary content")
        assert os.path.exists(os.path.join(tmpdir, "temp.txt"))
        del_res = await delete_fn(path="temp.txt")
        assert "Successfully deleted file" in del_res
        assert not os.path.exists(os.path.join(tmpdir, "temp.txt"))

        # 2. In-process Python eval_code
        res_expr = await eval_code("sum([1, 2, 3, 4, 5])")
        assert res_expr == "15"

        res_stmt = await eval_code("x = [i**2 for i in range(4)]\nprint('squares:', x)")
        assert "squares: [0, 1, 4, 9]" in res_stmt

        assert await eval_code("open('outside.txt').read()") == "Error: SyntaxError: unexpected character '.'"


# -------------------------------------------------------------
# 12. Remote MCP Client & Tool Ingestion Tests
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_remote_mcp_server_connection_and_tool_call():
    import json
    import threading
    from http.server import HTTPServer, BaseHTTPRequestHandler

    class MockMCPHandler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
            method = body.get("method")
            req_id = body.get("id")

            if method == "initialize":
                res = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                    },
                }
            elif method == "notifications/initialized":
                self.send_response(204)
                self.end_headers()
                return
            elif method == "tools/list":
                res = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "tools": [
                            {
                                "name": "fetch_weather",
                                "description": "Fetch current weather by city",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {"city": {"type": "string"}},
                                },
                            }
                        ]
                    },
                }
            elif method == "tools/call":
                city = (
                    body.get("params", {}).get("arguments", {}).get("city", "Unknown")
                )
                res = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{"type": "text", "text": f"Sunny in {city}, 22C"}]
                    },
                }
            else:
                res = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": "Method not found"},
                }

            resp_bytes = json.dumps(res).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp_bytes)))
            self.end_headers()
            self.wfile.write(resp_bytes)

        def log_message(self, format, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), MockMCPHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    tools = None
    try:
        url = f"http://127.0.0.1:{port}/mcp"
        tools = await load_mcp_tools(url=url)
        assert len(tools) == 1
        assert tools[0].name == "fetch_weather"
        assert "weather" in tools[0].description.lower()

        # Direct remote tool execution
        call_res = await tools[0](city="Kyoto")
        assert "Sunny in Kyoto" in call_res

        # Standalone agent equipped with remote MCP tools
        mock_model = MockModel(
            [
                ModelResponse(
                    content="Checking weather...",
                    tool_calls=[
                        ToolCall(name="fetch_weather", arguments={"city": "Kyoto"})
                    ],
                ),
                ModelResponse(
                    content="Weather report: Sunny in Kyoto, 22C.", tool_calls=[]
                ),
            ]
        )
        agent = Agent(name="weather_bot", model=mock_model, tools=tools)
        agent_res = await agent.run("What's the weather in Kyoto?")
        assert "Sunny in Kyoto" in agent_res.content
        assert agent_res.tool_calls_count == 1
    finally:
        if tools is not None:
            await tools.close()
        server.shutdown()
