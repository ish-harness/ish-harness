import asyncio
import pytest
from pathlib import Path
from ish import (
    Agent,
    OpenAICompatibleModel,
    SubagentDefinition,
    tool,
    EntityType,
    GuardrailInterceptor,
    LifecycleContext,
    LocalSandbox,
    MetricsInterceptor,
    MockModel,
    ModelResponse,
    ToolCall,
    filesystem_tools,
)
from ish.context.document import DocumentIndex
from ish.context import Context
from ish.context import _invoke_core
import ish.primitives.agent as agent_module


def test_agent_close_releases_only_implicit_context():
    implicit = Agent(pass_by_reference=True)
    owned_context = implicit.context
    assert owned_context is not None
    assert implicit._owns_context is True
    owned_tool_names = set(implicit._context_tool_names)
    assert owned_tool_names

    implicit.close()
    implicit.close()
    assert implicit.context is None
    assert implicit._context_tool_names == set()
    assert owned_tool_names.isdisjoint(implicit.primitives)

    async def calls_after_close():
        with pytest.raises(RuntimeError, match="Agent is closed"):
            await implicit.run("must not run")
        with pytest.raises(RuntimeError, match="Agent is closed"):
            await anext(implicit.stream("must not stream"))

    asyncio.run(calls_after_close())

    caller_context = Context(initial_data={"owner": "caller"})
    explicit = Agent(pass_by_reference=True, context=caller_context)
    explicit_tools = set(explicit._context_tool_names)
    explicit.close()
    assert explicit.context is caller_context
    assert caller_context.get("owner") == "caller"
    assert explicit_tools.issubset(explicit.primitives)

    replaced = Agent(pass_by_reference=True)
    replacement_context = Context(initial_data={"owner": "caller"})
    replaced.attach_context(replacement_context)
    replaced.close()
    assert replaced.context is replacement_context
    assert replacement_context.get("owner") == "caller"

    disabled = Agent(pass_by_reference=False)
    assert disabled.context is None
    disabled.close()
    assert disabled.context is None

    with Agent(pass_by_reference=True) as managed:
        assert managed.context is not None
    assert managed.context is None


def test_agent_rejects_duplicate_tool_names_at_construction():
    def first(value: str) -> str:
        return value

    def second(value: str) -> str:
        return value

    first.__name__ = second.__name__ = "duplicate_lookup"
    with pytest.raises(ValueError, match="Duplicate tool name: duplicate_lookup"):
        Agent(tools=[first, second])


def test_agent_context_request_plan_uses_shared_rust_context_and_host_previews(monkeypatch):
    context = Context(initial_data={"profile": {"name": "Ada", "team": "core"}})
    context.set_host_value("host_profile", {"region": "west"})
    context.set_host_value("large_host", "x" * 140)
    agent = Agent(
        name="context-planner",
        context=context,
        context_keys=["profile", "host_profile", "large_host"],
        model=MockModel([ModelResponse(content="done", tool_calls=[])]),
    )
    original = agent_module._invoke_data
    captured = {}

    def capture(operation, payload):
        if operation == "agent.request.plan":
            captured.update(payload)
        return original(operation, payload)

    monkeypatch.setattr(agent_module, "_invoke_data", capture)
    prompt = agent._assemble_instructions()

    assert captured["context_handle"] == context._handle
    assert captured["context_keys"] == ["profile", "host_profile", "large_host"]
    assert "context_tools" not in captured
    assert "context_prompt" not in captured
    assert "context_projections" not in captured
    assert "### Shared Context: `profile`" in prompt
    assert "'name': 'Ada'" in prompt
    assert "### Shared Context: `host_profile`" in prompt
    assert "{'region': 'west'}" in prompt
    assert f"### Shared Context: `large_host`\n{'x' * 120}..." in prompt

    rust_tools = _invoke_core(
        "context.agent_tools", {"handle": context._handle, "agent_name": agent.name}
    )["tools"]
    python_tools = {tool.name: tool for tool in context.get_tools(agent.name)}
    for descriptor in rust_tools:
        tool = python_tools[descriptor["name"]]
        assert tool.description == descriptor["description"]
        assert tool.parameters_schema == descriptor["parameters"]
        assert tool.read_only == descriptor["read_only"]
        assert tool.mutates == descriptor["mutates"]


def test_python_context_store_and_ffi_context_operations_share_one_store():
    context = Context(initial_data={"first": "python"})
    _invoke_core(
        "context.set",
        {
            "handle": context._handle,
            "key": "second",
            "value": "rust",
            "author": "test",
        },
    )
    assert context.get("second") == "rust"

    context.set("third", "python again")
    entry = _invoke_core(
        "context.get", {"handle": context._handle, "key": "third"}
    )["entry"]
    assert entry["value"] == "python again"


@pytest.mark.asyncio
async def test_local_sandbox_defaults_match_rust_for_delete_and_zero_read_limit(
    tmp_path,
):
    sandbox = LocalSandbox(root_dir=tmp_path)
    (tmp_path / "sample.txt").write_text("first\nsecond\n", encoding="utf-8")
    assert await sandbox.read_file("sample.txt", limit=0) == "(empty file)"

    directory = tmp_path / "nonempty"
    directory.mkdir()
    (directory / "keep.txt").write_text("keep", encoding="utf-8")
    result = await sandbox.delete("nonempty")
    assert result.startswith("Error deleting 'nonempty':")
    assert (directory / "keep.txt").exists()
    assert (await sandbox.delete("nonempty", recursive=True)).startswith(
        "Successfully deleted directory"
    )


@pytest.mark.asyncio
async def test_filesystem_tool_applies_rust_recursive_delete_default(tmp_path):
    directory = tmp_path / "nonempty-tool"
    directory.mkdir()
    child = directory / "keep.txt"
    child.write_text("keep", encoding="utf-8")
    delete_tool = next(
        item for item in filesystem_tools(root_dir=tmp_path) if item.name == "delete"
    )
    result = await delete_tool.func(path="nonempty-tool")
    assert result.startswith("Successfully deleted directory")
    assert not directory.exists()
    assert child.exists() is False


@pytest.mark.asyncio
async def test_zero_process_timeout_uses_rust_validation(tmp_path):
    sandbox = LocalSandbox(root_dir=tmp_path)
    result = await sandbox.execute("sleep 1", timeout=0)
    assert "timeout must be greater than zero" in result


@pytest.mark.asyncio
async def test_negative_sandbox_and_document_limits_are_rejected_at_rust_binding(
    tmp_path,
):
    sandbox = LocalSandbox(root_dir=tmp_path)
    (tmp_path / "sample.txt").write_text("one\ntwo\n", encoding="utf-8")
    with pytest.raises(ValueError, match="offset must be a non-negative integer"):
        await sandbox.read_file("sample.txt", offset=-1)
    with pytest.raises(ValueError, match="limit must be a non-negative integer"):
        await sandbox.read_file("sample.txt", limit=-1)
    index = DocumentIndex("first paragraph\nsecond paragraph")
    with pytest.raises(ValueError, match="limit must be a non-negative integer"):
        index.search("paragraph", -1)
    with pytest.raises(ValueError, match="start_line must be a non-negative integer"):
        index.read(start_line=-1)


def test_document_index_close_releases_owned_context_and_is_idempotent():
    index = DocumentIndex("first paragraph\nsecond paragraph")
    assert "format=text" in index.inspect()
    index.close()
    index.close()
    for operation in (index.inspect, lambda: index.search("paragraph"), index.stats):
        with pytest.raises(RuntimeError, match="DocumentIndex is closed"):
            operation()

    with DocumentIndex("context manager") as managed:
        assert "format=text" in managed.inspect()
    with pytest.raises(RuntimeError, match="DocumentIndex is closed"):
        managed.stats()


@pytest.mark.asyncio
async def test_agent_cost_rate_defaults_are_owned_by_rust():
    agent = Agent(
        model=MockModel(
            [{"content": "done", "prompt_tokens": 1, "completion_tokens": 1}]
        )
    )
    try:
        assert agent.prompt_cost_per_million_tokens is None
        assert agent.completion_cost_per_million_tokens is None
        result = await agent.run("Use the runtime default price rates.")
        assert result.total_cost_usd == pytest.approx(20 / 1_000_000)
    finally:
        agent.runner.close()


@pytest.mark.asyncio
async def test_local_sandbox_and_filesystem_tools(tmp_path):
    sandbox = LocalSandbox(root_dir=tmp_path)

    # 1. write_file
    res_w = await sandbox.write_file(
        "src/main.py", "def hello():\n    return 'world'\n"
    )
    assert "Successfully wrote" in res_w
    assert (tmp_path / "src/main.py").exists()

    # 2. read_file (line numbered)
    res_r = await sandbox.read_file("src/main.py")
    assert "1: def hello():" in res_r
    assert "2:     return 'world'" in res_r

    # 3. edit_file
    res_e = await sandbox.edit_file(
        "src/main.py", target="'world'", replacement="'ish'"
    )
    assert "Successfully edited" in res_e
    content = (tmp_path / "src/main.py").read_text()
    assert "return 'ish'" in content

    # 4. ls
    res_ls = await sandbox.ls("src")
    assert "main.py" in res_ls

    # 5. glob
    res_glob = await sandbox.glob("*.py", "src")
    assert "src/main.py" in res_glob

    # 6. grep
    res_grep = await sandbox.grep("def hello", "src")
    assert "src/main.py:1: def hello():" in res_grep

    # 7. execute (shell command)
    res_exec = await sandbox.execute("python3 src/main.py")
    assert "[exit_code: 0]" in res_exec

    # 8. Security containment
    with pytest.raises(PermissionError):
        await sandbox.read_file("../../outside.txt")


@pytest.mark.asyncio
async def test_agent_with_inbuilt_filesystem_tools(tmp_path):
    tools = filesystem_tools(root_dir=tmp_path)
    tool_names = [t.name for t in tools]
    assert set(tool_names) == {
        "read_file",
        "write_file",
        "edit_file",
        "delete",
        "ls",
        "glob",
        "grep",
        "execute",
    }

    # Mock agent writing and executing code via inbuilt tools
    mock_model = MockModel(
        [
            ModelResponse(
                content="Writing script...",
                tool_calls=[
                    ToolCall(
                        name="write_file",
                        arguments={"path": "calc.py", "content": "print(2 + 2)"},
                    )
                ],
            ),
            ModelResponse(
                content="Executing script...",
                tool_calls=[
                    ToolCall(name="execute", arguments={"command": "python3 calc.py"})
                ],
            ),
            ModelResponse(content="Calculation finished. Result is 4.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="coding_agent",
        model=mock_model,
        tools=tools,
    )

    result = await agent.run("Please calculate 2+2 via python")
    assert "Calculation finished" in result.content
    assert result.tool_calls_count == 2
    assert (tmp_path / "calc.py").read_text() == "print(2 + 2)"


@pytest.mark.asyncio
async def test_interceptors_metrics_and_guardrails():
    metrics = MetricsInterceptor()
    guardrail = GuardrailInterceptor(denied_commands=["rm -rf", "drop table"])

    @tool
    async def run_query(sql: str) -> str:
        return f"Ran {sql}"

    mock_model = MockModel(
        [
            ModelResponse(
                content="Running safe query...",
                tool_calls=[
                    ToolCall(name="run_query", arguments={"sql": "select * from users"})
                ],
            ),
            ModelResponse(content="Done.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="db_agent",
        model=mock_model,
        tools=[run_query],
        interceptors=[metrics, guardrail],
    )

    res = await agent.run("Show users")
    assert res.content == "Done."
    assert metrics.metrics["calls"]["tool"] == 1
    assert metrics.metrics["calls"]["model"] == 2
    await metrics.on_error(
        LifecycleContext("trace-metrics-error", EntityType.MODEL, "test-model")
    )
    assert metrics.metrics["errors"] == 1

    # Test guardrail interception
    violating_model = MockModel(
        [
            ModelResponse(
                content="Dropping table...",
                tool_calls=[
                    ToolCall(name="run_query", arguments={"sql": "drop table users"})
                ],
            ),
            ModelResponse(content="Recovered after error", tool_calls=[]),
        ]
    )

    agent_violating = Agent(
        name="guarded_agent",
        model=violating_model,
        tools=[run_query],
        interceptors=[guardrail],
    )

    res_v = await agent_violating.run("Delete users")
    # The runner catches the PermissionError and feeds it back as tool observation
    assert "Recovered after error" in res_v.content


@pytest.mark.asyncio
async def test_agent_lifecycle_hooks():
    before_calls = []
    after_calls = []

    @tool
    async def add(a: int, b: int) -> int:
        return a + b

    mock_model = MockModel(
        [
            ModelResponse(
                content="Calculating...",
                tool_calls=[ToolCall(name="add", arguments={"a": 5, "b": 3})],
            ),
            ModelResponse(content="Result is 8.", tool_calls=[]),
        ]
    )

    agent = Agent(name="hook_bot", model=mock_model, tools=[add])

    # Register inline hooks via agent.hook
    @agent.hook.before(EntityType.TOOL)
    async def on_tool_start(ctx: LifecycleContext):
        before_calls.append(ctx.entity_name)

    @agent.hook.after(EntityType.TOOL)
    async def on_tool_end(ctx: LifecycleContext):
        after_calls.append(ctx.entity_name)

    await agent.run("5 + 3")
    assert before_calls == ["add"]
    assert after_calls == ["add"]


@pytest.mark.asyncio
async def test_unified_subagent_task_delegation():
    # Define specialized subagent
    coder_model = MockModel(
        [
            ModelResponse(content="def greet(): return 'hello'", tool_calls=[]),
        ]
    )
    coder_agent = Agent(name="python_coder", model=coder_model)

    # Lead agent with subagent delegation
    lead_model = MockModel(
        [
            ModelResponse(
                content="Delegating to coder...",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "python_coder",
                            "prompt": "Write greet",
                        },
                    )
                ],
            ),
            ModelResponse(
                content="Coder finished: def greet(): return 'hello'", tool_calls=[]
            ),
        ]
    )

    lead_agent = Agent(
        name="orchestrator",
        model=lead_model,
        subagents=[coder_agent],
    )

    # Verify task tool was registered
    assert "task" in lead_agent.primitives
    assert "python_coder" in lead_agent.primitives

    res = await lead_agent.run("Please write a greet function")
    assert "Coder finished" in res.content
    assert res.tool_calls_count == 1


@pytest.mark.asyncio
async def test_portable_subagent_source_scoping_uses_shared_rust_dispatch():
    from ish.integrations.persistence import InMemoryPersistence

    model = MockModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "reviewer",
                            "prompt": "Review invoice_data",
                        },
                    )
                ],
            ),
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "verifier",
                            "prompt": "Verify invoice_data",
                        },
                    )
                ],
            ),
            ModelResponse(content="Child reviewed invoice_data.", tool_calls=[]),
        ]
    )
    persistence = InMemoryPersistence()
    agent = Agent(
        name="source_scoping_parent",
        model=model,
        subagents=[
            SubagentDefinition(
                name="reviewer",
                instructions="Review invoice records.",
                return_direct=True,
                subagents=[
                    SubagentDefinition(
                        name="verifier",
                        instructions="Verify the invoice records.",
                        return_direct=True,
                    )
                ],
            )
        ],
        max_turns=3,
        persistence=persistence,
    )
    agent.runner.source_data = {
        "invoice_data": "invoice total = 42",
        "unrelated_notes": "private unrelated notes",
    }

    result = await agent.run(
        "Review invoice_data in the source document.", trace_id="source-scope-trace"
    )

    assert result.content == "Child reviewed invoice_data."
    assert len(model.call_history) == 3
    child_prompts = [
        "\n".join(message.content for message in messages if message.role == "user")
        for messages in model.call_history[1:]
    ]
    for child_prompt in child_prompts:
        assert "invoice total = 42" in child_prompt
        assert "private unrelated notes" not in child_prompt
        assert "unrelated_notes" not in child_prompt
    spans = await persistence.list_spans("source-scope-trace")
    child_spans = [
        span
        for span in spans
        if span["entity_type"] == "agent_run"
        and span["entity_name"] in {"reviewer", "verifier"}
    ]
    assert {span["entity_name"] for span in child_spans} == {"reviewer", "verifier"}
    for child_span in child_spans:
        assert child_span["trace_id"] == "source-scope-trace"
        assert child_span["parent_span_id"] is not None
        assert any(span["span_id"] == child_span["parent_span_id"] for span in spans)


@pytest.mark.asyncio
async def test_agent_task_cancellation_interrupts_portable_child_model_call():
    import asyncio
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    child_started = threading.Event()
    release_child = threading.Event()
    parent_calls = 0

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            nonlocal parent_calls
            length = int(self.headers.get("Content-Length", "0"))
            request = json.loads(self.rfile.read(length))
            if request["model"] == "parent-cancel-model" and parent_calls == 0:
                parent_calls += 1
                response = {
                    "choices": [
                        {
                            "message": {
                                "role": "assistant",
                                "content": None,
                                "tool_calls": [
                                    {
                                        "id": "call_reviewer",
                                        "type": "function",
                                        "function": {
                                            "name": "task",
                                            "arguments": json.dumps(
                                                {
                                                    "subagent_name": "reviewer",
                                                    "prompt": "Review invoice_data",
                                                }
                                            ),
                                        },
                                    }
                                ],
                            }
                        }
                    ],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }
            elif request["model"] == "child-cancel-model":
                child_started.set()
                release_child.wait(timeout=5)
                response = {
                    "choices": [
                        {"message": {"role": "assistant", "content": "child completed"}}
                    ],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }
            else:
                response = {
                    "choices": [
                        {
                            "message": {
                                "role": "assistant",
                                "content": "parent completed",
                            }
                        }
                    ],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }
            payload = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except BrokenPipeError:
                pass

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()
    base_url = f"http://127.0.0.1:{server.server_port}/v1"
    try:
        agent = Agent(
            name="cancel-parent",
            model=OpenAICompatibleModel(
                model="parent-cancel-model",
                base_url=base_url,
                api_key="test",
                retry_attempts=0,
            ),
            subagents=[
                SubagentDefinition(
                    name="reviewer",
                    model={
                        "provider": "openai_chat",
                        "model": "child-cancel-model",
                        "base_url": base_url,
                        "api_key": "test",
                        "retry_attempts": 0,
                    },
                    tools=[],
                )
            ],
            max_turns=3,
        )
        running = asyncio.create_task(agent.run("Coordinate the review."))
        reached_child = await asyncio.to_thread(child_started.wait, 5)
        assert reached_child, "parent did not dispatch the portable child"
        running.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(running, timeout=5)
    finally:
        release_child.set()
        server.shutdown()
        server.server_close()
        server_thread.join(timeout=5)
