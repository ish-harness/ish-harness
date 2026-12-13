from ish.functions import mark_prompt_cacheable
from ish.dto import PermissionRule
from ish import AgentRequest
from mock_model import host_model, host_of, with_request, MockModel
import asyncio
import json
import math
import os
import shutil
import tempfile
import pytest
import ish
from ish import IshClient
from ish.errors import InvalidArgumentError, IshError
from ish import (
    Agent,
    Tool,
    tool,
    PermissionsManager,
    AgentsMdMemory,
    MemoryStore,
    AsyncJobStore,
    BoundedMailbox,
    DurableMailbox,
    ACPServer,
    AGUIEvent,
    A2ARouter,
    ApprovalRequiredError,
    ToolCall,
    filesystem_tools,
    CodeEvaluator,
    McpToolSet,
    ModelResponse,
    PersistenceStore,
)


# -------------------------------------------------------------
# 1. Declarative Permissions Tests
# -------------------------------------------------------------
def test_permissions_manager_glob_rules():
    rules = [
        dict(paths=[".env*", "secrets/**"], operations=["*"], mode="deny"),
        dict(
            paths=["workspace/**"], operations=["read", "write"], mode="allow"
        ),
    ]
    pm = PermissionsManager(rules=rules, default_mode="deny")

    # Protected paths should be denied
    assert pm.check(operation="read", path=".env") is False
    assert pm.check(operation="read", path=".env.local") is False
    assert pm.check(operation="read", path="secrets/key.pem") is False

    # Allowed workspace paths
    assert pm.check(operation="read", path="workspace/code.py") is True
    assert pm.check(operation="write", path="workspace/sub/test.txt") is True

    # Other paths default to deny
    assert pm.check(operation="read", path="/etc/passwd") is False

    explanation = pm.explain_file_tool("read_file", ".env.local")
    assert explanation["allowed"] is False
    assert explanation["source"] == "rule"
    assert explanation["matched_rule_index"] == 0
    assert explanation["matched_pattern"] == ".env*"
    assert "denied by rule 0" in explanation["reason"]
    defaulted = pm.explain(operation="read", path="/etc/passwd")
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

            async def generate_async(self, messages, tools=None, chunks=None):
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

        agent = Agent(request=AgentRequest(
            agent_name="OffloadAgent",
            model_provider=host_model(MockModelCaller()),
            tools=[dump_huge_data],
            context_offload={
                "max_bytes": 100,
                "offload_dir": offload_dir,
                "preview_chars": 20,
            },
        ))

        res = await agent.run_async("Dump data")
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
    block = mark_prompt_cacheable(content="System base prompt content")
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
        with open(agents_md_path, "w", encoding="utf-8", newline="") as f:
            f.write("# AGENTS.md\n## Guidelines\n- Always write unit tests.\n")

        mem = AgentsMdMemory(path=agents_md_path)
        assert "Always write unit tests" in mem.load()

        # Appended notes must appear in the instructions returned by load().
        mem.append(content="Keep portable decision logic in Rust.")
        assert "Keep portable decision logic in Rust." in mem.load()

        # Append pitfall
        mem.append_pitfall(
            pitfall="Do not use mutable default arguments", context="Python 3.12"
        )
        content = mem.load()
        assert "## Pitfalls & Lessons Learned" in content
        assert "Do not use mutable default arguments" in content

        # Attach Rust-provided content explicitly; Agent has no Python-only
        # memory auto-mount option.
        agent = host_of(Agent(request=AgentRequest(agent_name="MemAgent", instructions=mem.load())))
        assert "Always write unit tests" in agent.instructions
        assert "Keep portable decision logic in Rust." in agent.instructions
        assert "Do not use mutable default arguments" in agent.instructions


def test_agents_md_path_alias_resolution_is_rust_owned():
    assert AgentsMdMemory().path == "AGENTS.md"
    assert AgentsMdMemory(path="preferred.md", file_path="alias.md").path == "alias.md"
    assert AgentsMdMemory(path="preferred.md", file_path="").path == "preferred.md"


@pytest.mark.asyncio
async def test_scoped_memory_store():
    store = MemoryStore()
    tools = store.agent_tools()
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
    store = MemoryStore(default_scope="team")
    persist_fn = next(t for t in store.agent_tools() if t.name == "persist_memory")

    await persist_fn(key="deployment", content="region=west")

    assert store.get("deployment", scope="team") == "region=west"
    assert store.get("deployment", scope="agent") is None


# -------------------------------------------------------------
# 5. Async Subagents (Non-blocking parallel delegation) Tests
# -------------------------------------------------------------




def test_public_async_job_store_uses_rust_backed_transitions(tmp_path):
    store = AsyncJobStore(db_path=str(tmp_path / "public-jobs.sqlite"))
    created = store.launch(subagent_name="worker-task", prompt="prompt")
    assert store.get(job_id=created["job_id"])["prompt"] == "prompt"
    assert len(store.list()) == 1
    claim = store.claim("worker-a", 30)
    assert claim["job_id"] == created["job_id"]
    renewed = store.renew(created["job_id"], "worker-a", claim["claim"]["token"], 30)
    assert renewed["claim"]["worker_id"] == "worker-a"
    completed = store.complete_claimed(
        created["job_id"], "worker-a", claim["claim"]["token"], "done"
    )
    assert completed["status"] == "completed"
    assert completed["result"] == "done"
    pending = store.launch(subagent_name="worker-task", prompt="to cancel")
    cancelled = store.cancel(job_id=pending["job_id"])
    assert cancelled["status"] == "cancelled"
    assert store.get(job_id=pending["job_id"])["status"] == "cancelled"
    store.close()
    with pytest.raises(RuntimeError):
        store.list()


def test_python_mailboxes_expose_rust_stats_and_close(tmp_path):
    bounded = BoundedMailbox()
    bounded.send("events", payload="abc")
    stats = bounded.stats()
    assert {key: stats[key] for key in ("len", "is_empty", "current_bytes")} == {"len": 1, "is_empty": False, "current_bytes": 3}
    assert (bounded.len(), bounded.is_empty(), bounded.current_bytes()) == (1, False, 3)
    assert bounded.overflow_policy() == stats["overflow_policy"]
    assert bounded.quota() == stats["quota"]
    bounded.close()
    with pytest.raises(RuntimeError, match="Invalid mailbox handle"):
        bounded.stats()

    path = str(tmp_path / "mailbox.sqlite")
    with DurableMailbox(path) as durable:
        durable.send("events", "abcd")
        stats = durable.stats()
        assert {key: stats[key] for key in ("len", "is_empty", "current_bytes")} == {"len": 1, "is_empty": False, "current_bytes": 4}
        assert (durable.len(), durable.is_empty(), durable.current_bytes()) == (1, False, 4)
        assert durable.quota() == stats["quota"]
    with pytest.raises(RuntimeError):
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
    plan = assess_sandbox_profile(profile=profile, capabilities=capabilities)
    assert plan["accepted"] is True
    assert plan["profile"]["read_roots"] == [root + "/sub"]
    unsupported = assess_sandbox_profile(
        profile=profile, capabilities={**capabilities, "output_limit": False}
    )
    assert unsupported["accepted"] is False
    assert "output_limit" in unsupported["unsupported"]
    with pytest.raises(IshError, match="must not contain"):
        assess_sandbox_profile(
            profile={**profile, "read_roots": [root + "/../escape"]}, capabilities=capabilities
        )


# -------------------------------------------------------------
# 6. Protocols Tests (ACP, A2A, AG-UI)
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_acp_server_protocol():
    async def runner(prompt: str, session_id: str):
        return f"Echo: {prompt}"

    server = ACPServer()
    server.set_runner(runner)
    init_res = await server.handle_rpc_async('{"jsonrpc": "2.0", "id": 1, "method": "initialize"}')
    assert init_res["result"]["serverInfo"]["name"] == "ish-acp"
    sess_res = await server.handle_rpc_async('{"jsonrpc": "2.0", "id": 2, "method": "session/create"}')
    session_id = sess_res["result"]["sessionId"]
    assert session_id.startswith("sess_")
    prompt_msg = json.dumps({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": session_id, "prompt": "Hello ACP"}})
    prompt_res = await server.handle_rpc_async(prompt_msg)
    assert prompt_res["result"] == {"response": "Echo: Hello ACP", "sessionId": session_id}
    assert server.session_status(session_id) == "ready"
    server.close()


@pytest.mark.asyncio
async def test_acp_server_answers_a_failed_turn_with_a_jsonrpc_error_and_keeps_serving():
    def runner(prompt: str, session_id: str):
        raise ValueError(f"cannot answer {prompt}")

    server = ACPServer()
    server.set_runner(runner)
    session_id = (await server.handle_rpc_async('{"jsonrpc": "2.0", "id": 1, "method": "session/create"}'))["result"]["sessionId"]
    prompt = json.dumps({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {"sessionId": session_id, "prompt": "x"}})
    failed = await server.handle_rpc_async(prompt)
    assert failed == {"jsonrpc": "2.0", "id": 2, "error": {
        "code": -32603, "message": "Agent turn failed: cannot answer x",
        "data": {"sessionId": session_id, "type": "ValueError", "code": "host_callback_failed"}}}
    assert (await server.handle_rpc_async(prompt))["error"]["code"] == -32603
    assert (await server.handle_rpc_async('{"jsonrpc": "2.0", "id": 3, "method": "initialize"}'))["result"]
    server.close()


@pytest.mark.asyncio
async def test_a2a_router_protocol():
    router = A2ARouter()

    async def math_handler(msg):
        return {"result": 42, "from": msg["sender"]}

    router.register_endpoint("MathAgent", math_handler)
    res = await router.request_async("Supervisor", "MathAgent", "query", {"calc": "6*7"})
    assert res == {"status": "dispatched", "result": {"result": 42, "from": "Supervisor"}}
    history = router.history()
    assert len(history) == 1 and history[0]["recipient"] == "MathAgent"
    route = await router.request_async("Supervisor", "missing", "query", {"calc": "1+1"})
    assert route["status"] == "unknown_recipient"
    assert len(router.history()) == 1
    new_message = router.create_message("Supervisor", "MathAgent", "event", {"event": "ready"})
    assert router.append_message(new_message) is True
    assert len(router.history()) == 2
    assert router.route(router.create_message("Supervisor", "MathAgent", "event", 1))["status"] == "dispatched"
    assert router.stats()["max_messages"] >= 1
    assert router.unregister_endpoint("MathAgent") is True
    assert router.unregister_endpoint("MathAgent") is False
    router.close()


@pytest.mark.asyncio
async def test_a2a_router_omits_unset_limits_for_rust_defaults():
    defaults = A2ARouter()
    assert defaults.stats()["max_messages"] == ish.IshClient().a2a_limits()["default_capacity"]
    defaults.close()
    partial = A2ARouter(max_messages=1)
    partial.register_endpoint("worker", lambda message: message["message_id"])
    for number in (1, 2):
        await partial.request_async("client", "worker", "event", {"n": number})
    assert [message["payload"]["n"] for message in partial.history()] == [2]
    partial.close()


def test_a2a_message_payload_is_validated_by_rust():
    router = A2ARouter()
    with pytest.raises(Exception):
        router.create_message("Sender", "Receiver", "event", object())
    with pytest.raises(Exception):
        router.create_message("Sender", "Receiver", "event", {"value": float("nan")})
    router.close()


@pytest.mark.asyncio
async def test_a2a_router_configures_bounded_history_and_latest_limit():
    router = A2ARouter(max_messages=2, max_bytes=1024)
    router.register_endpoint("Receiver", lambda message: message["message_id"])
    for number in range(1, 4):
        await router.send_async(router.create_message("Sender", "Receiver", "event", {"number": number}, correlation_id="run"))
    history = router.history(correlation_id="run")
    assert [message["payload"]["number"] for message in history] == [2, 3]
    assert [message["payload"]["number"] for message in router.history(limit=1)] == [3]


@pytest.mark.asyncio
async def test_a2a_router_rejects_unretained_message_and_can_clear_history():
    router = A2ARouter(max_messages=2, max_bytes=80)
    router.register_endpoint("Receiver", lambda message: "sent")
    route = await router.send_async(router.create_message("Sender", "Receiver", "event", "x" * 200))
    assert route["status"] == "history_full"
    assert router.history() == []
    router = A2ARouter(max_messages=2, max_bytes=1024)
    router.register_endpoint("Receiver", lambda message: "sent")
    await router.request_async("Sender", "Receiver", "event", "ok")
    assert len(router.history()) == 1
    router.clear()
    assert router.history() == []



@pytest.mark.asyncio


@pytest.mark.asyncio
async def test_agent_stream_events_have_stable_run_identity_and_order(tmp_path):
    agent = Agent(request=AgentRequest(
        model_provider=host_model(MockModel([ModelResponse(content="done")])),
        persistence_handle=PersistenceStore(path=str(tmp_path / "event-identity.db")),
    ))
    events = [
        event async for event in with_request(agent, session_id="session-stream-1").stream_async("hello")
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
    with pytest.raises(IshError, match="Unsupported AG-UI event type"):
        AGUIEvent("unknown").validate()  # type: ignore[arg-type]
    with pytest.raises(InvalidArgumentError, match="non-finite number"):
        AGUIEvent("token", data="x", timestamp=float("nan")).validate()
    assert AGUIEvent("token", data="x").validate()["valid"] is True


def test_agui_event_uses_rust_timestamp_when_omitted():
    event = AGUIEvent("token", data="hello")
    assert event.timestamp is None
    timestamp = event.validate()["timestamp"]
    assert isinstance(timestamp, float)
    assert math.isfinite(timestamp) and timestamp > 0
    assert '"timestamp": ' in event.to_sse()
    assert f'"timestamp": 12.5' in event.to_sse(timestamp=12.5)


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
        async def generate_async(self, messages, tools=None, chunks=None):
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

    agent = Agent(request=AgentRequest(
        agent_name="SafeAgent",
        model_provider=host_model(MockCaller()),
        tools=[dangerous_operation],
    ))

    with pytest.raises(ApprovalRequiredError) as exc_info:
        await agent.run_async("Run format")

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

        async def generate_async(self, messages, tools=None, chunks=None):
            from ish import ModelResponse

            if chunks:
                chunks.send("Hello")
                await asyncio.sleep(0.02)
                chunks.send(" streaming")
                await asyncio.sleep(0.02)
                chunks.send(" world!")
            self.finished = True
            return ModelResponse(content="Hello streaming world!")

    model = StreamingMockModel()
    agent = Agent(request=AgentRequest(agent_name="StreamAgent", model_provider=host_model(model)))
    events = []
    received_before_completion = False
    async for ev in agent.stream_async("Say hello"):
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
    async for sse in agent.stream_sse_async("Say hello"):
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
    matches = store.search("Event-driven")["results"]
    assert len(matches) == 1
    assert matches[0]["key"] == "architecture"
    assert not hasattr(store, "store_async")
    assert not hasattr(store, "get_async")
    assert not hasattr(store, "search_async")


def test_memory_store_rejects_unsupported_persistence_argument():
    with pytest.raises(AttributeError, match="handle"):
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

    custom_store = MemoryStore(default_scope="team")
    custom_store.store("custom-scope-key", "custom-scope-value")
    assert custom_store.get("custom-scope-key", scope="team") == "custom-scope-value"

    empty_scope_store = MemoryStore(default_scope="")
    empty_scope_store.store("empty-default-key", "empty-default-value")
    assert empty_scope_store.search("empty-default-value")["results"][0]["scope"] == ""


@pytest.mark.asyncio
async def test_memory_tool_schema_matches_rust_content_contract():
    from ish.memory import _invoke

    store = MemoryStore()
    descriptors = _invoke("memory.agent_tools", {"handle": store._handle})["tools"]
    tools = {item.name: item for item in store.agent_tools()}
    persist_descriptor = next(item for item in descriptors if item["name"] == "persist_memory")
    persist = tools["persist_memory"]
    assert persist.parameters == persist_descriptor["parameters"]
    assert persist.description == persist_descriptor["description"]
    assert persist.mutates == persist_descriptor["mutates"]
    assert persist.parameters["required"] == ["key", "content"]
    assert "value" not in persist.parameters["properties"]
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
    from ish import AgentHttpServer, HttpAgentAdapter

    class ServerMockModel:
        async def generate_async(self, messages, tools=None, chunks=None):
            from ish import ModelResponse

            if chunks:
                chunks.send("Server")
                chunks.send(" response")
            return ModelResponse(content="Server response")

    agent = Agent(request=AgentRequest(agent_name="HttpAgent", model_provider=host_model(ServerMockModel())))
    server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=agent.run_async, stream=agent.stream_async), {"port": 0, "stream_events": True})
    base_url = server.start()["url"]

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
        await server.stop_async()


# -------------------------------------------------------------
# 11. Virtual Filesystem Deletion & In-Process Code Evaluation
# -------------------------------------------------------------
@pytest.mark.asyncio
async def test_delete_tool_and_eval_code():
    with tempfile.TemporaryDirectory() as tmpdir:
        tools = filesystem_tools(root_dir=tmpdir).tools
        write_fn = next(t for t in tools if t.name == "write_file")
        delete_fn = next(t for t in tools if t.name == "delete")

        # 1. Create file and delete
        await write_fn(path="temp.txt", content="temporary content")
        assert os.path.exists(os.path.join(tmpdir, "temp.txt"))
        del_res = await delete_fn(path="temp.txt")
        assert "Successfully deleted file" in del_res
        assert not os.path.exists(os.path.join(tmpdir, "temp.txt"))

        # 2. Rust restricted-expression eval_code
        evaluator = CodeEvaluator()
        res_expr = evaluator.eval_code("sum([1, 2, 3, 4, 5])")
        assert res_expr == "15"

        res_stmt = evaluator.eval_code("x = [i**2 for i in range(4)]\nprint('squares:', x)")
        assert "squares: [0, 1, 4, 9]" in res_stmt

        assert evaluator.eval_code("open('outside.txt').read()") == "Error: SyntaxError: unexpected character '.'"
        (eval_tool,) = evaluator.agent_tools()
        assert await eval_tool(code="sum([1, 2])") == "3"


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

    tool_set = None
    try:
        url = f"http://127.0.0.1:{port}/mcp"
        tool_set = McpToolSet(url=url)
        tools = tool_set.tools()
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
        agent = Agent(request=AgentRequest(agent_name="weather_bot", model_provider=host_model(mock_model), tools=tools))
        agent_res = await agent.run_async("What's the weather in Kyoto?")
        assert "Sunny in Kyoto" in agent_res.content
        assert agent_res.tool_calls_count == 1
    finally:
        if tool_set is not None:
            tool_set.close()
        server.shutdown()
