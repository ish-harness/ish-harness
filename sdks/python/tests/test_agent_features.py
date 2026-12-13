from ish import AgentRequest
from mock_model import host_model, host_of, with_request, MockModel
import asyncio
import pytest
from pathlib import Path
from ish import (
    Agent,
    SubagentDefinition,
    tool,
    EntityType,
    LocalSandbox,
    ModelResponse,
    ToolCall,
    filesystem_tools,
)
from ish.context import ContextStore
from ish.errors import IshError
from ish.context import _invoke_core
import ish.primitives.agent as agent_module


def test_agent_does_not_create_or_own_context_implicitly():
    implicit = host_of(Agent(request=AgentRequest(pass_by_reference=True)))
    assert implicit.context is None
    assert implicit._context_tool_names == set()

    caller_context = ContextStore()
    caller_context.set("owner", "caller")
    explicit = host_of(Agent(request=AgentRequest(pass_by_reference=True, context=caller_context)))
    explicit_tools = set(explicit._context_tool_names)
    assert explicit.context is caller_context
    assert caller_context.get("owner")["value"] == "caller"
    assert explicit_tools.issubset(explicit.primitives)

    replacement_context = ContextStore()
    replacement_context.set("owner", "caller")
    replaced = host_of(Agent(request=AgentRequest(pass_by_reference=True, context=replacement_context)))
    assert replaced.context is replacement_context
    assert replacement_context.get("owner")["value"] == "caller"

    disabled = host_of(Agent(request=AgentRequest(pass_by_reference=False)))
    assert disabled.context is None
    assert disabled.context is None

    managed = host_of(Agent(request=AgentRequest(pass_by_reference=True)))
    assert managed.context is None


def test_agent_rejects_duplicate_tool_names_at_construction():
    def first(value: str) -> str:
        return value

    def second(value: str) -> str:
        return value

    first = tool(first, name="duplicate_lookup", description="First duplicate.")
    second = tool(second, name="duplicate_lookup", description="Second duplicate.")
    with pytest.raises(IshError, match="Duplicate tool name: duplicate_lookup"):
        host_of(Agent(request=AgentRequest(tools=[first, second])))


def test_agent_context_request_plan_uses_shared_rust_context(monkeypatch):
    context = ContextStore()
    context.set("profile", {"name": "Ada", "team": "core"})
    agent = host_of(Agent(request=AgentRequest(
        agent_name="context-planner",
        context=context,
        context_keys=["profile"],
        model_provider=host_model(MockModel([ModelResponse(content="done", tool_calls=[])])),
    )))
    original = agent_module._invoke_data
    captured = {}

    def capture(operation, payload):
        if operation == "agent.request.compose":
            captured.update(payload["request"])
        return original(operation, payload)

    monkeypatch.setattr(agent_module, "_invoke_data", capture)
    prompt = agent._assemble_instructions()

    assert captured["context_handle"] == context._handle
    assert captured["context_keys"] == ["profile"]
    assert "context_tools" not in captured
    assert "context_prompt" not in captured
    assert "context_projections" not in captured
    assert "### Shared Context: `profile`" in prompt
    assert "'name': 'Ada'" in prompt

    rust_tools = _invoke_core(
        "context.agent_tools", {"handle": context._handle, "agent_name": agent.name}
    )["tools"]
    python_tools = {tool.name: tool for tool in context.agent_tools(agent_name=agent.name)}
    for descriptor in rust_tools:
        tool = python_tools[descriptor["name"]]
        assert tool.description == descriptor["description"]
        assert tool.parameters == descriptor["parameters"]
        assert tool.read_only == descriptor["read_only"]
        assert tool.mutates == descriptor["mutates"]


def test_agent_request_sends_the_inferred_tool_schema(monkeypatch):
    @tool(name="no_schema", description="Tool without a schema DTO.")
    def no_schema(value):
        return value

    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), tools=[no_schema])))
    original = agent_module._invoke_data
    captured = {}

    def capture(operation, payload):
        if operation == "agent.request.compose":
            captured.update(payload["request"])
        return original(operation, payload)

    monkeypatch.setattr(agent_module, "_invoke_data", capture)
    agent._assemble_instructions()

    assert captured["tools"][0]["parameters"] == {
        "type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"],
    }


def test_python_context_store_and_ffi_context_operations_share_one_store():
    context = ContextStore()
    context.set("first", "python")
    _invoke_core(
        "context.set",
        {
            "handle": context._handle,
            "key": "second",
            "value": "rust",
            "author": "test",
        },
    )
    assert context.get("second")["value"] == "rust"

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
    (tmp_path / "sample.txt").write_text("first\nsecond\n", encoding="utf-8", newline="")
    assert await sandbox.read_file("sample.txt", limit=0) == "(empty file)"

    directory = tmp_path / "nonempty"
    directory.mkdir()
    (directory / "keep.txt").write_text("keep", encoding="utf-8", newline="")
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
    child.write_text("keep", encoding="utf-8", newline="")
    delete_tool = next(
        item for item in filesystem_tools(root_dir=tmp_path).tools if item.name == "delete"
    )
    result = await delete_tool.func(path="nonempty-tool")
    assert result.startswith("Successfully deleted directory")
    assert not directory.exists()
    assert child.exists() is False


@pytest.mark.asyncio
async def test_zero_process_timeout_propagates_rust_validation(tmp_path):
    sandbox = LocalSandbox(root_dir=tmp_path)
    with pytest.raises(RuntimeError, match="timeout must be a positive finite number"):
        await sandbox.execute("sleep 1", timeout=0)


@pytest.mark.asyncio
async def test_negative_sandbox_limits_are_rejected_at_rust_binding(tmp_path):
    sandbox = LocalSandbox(root_dir=tmp_path)
    (tmp_path / "sample.txt").write_text("one\ntwo\n", encoding="utf-8", newline="")
    with pytest.raises(ValueError, match="offset must be a non-negative integer"):
        await sandbox.read_file("sample.txt", offset=-1)
    with pytest.raises(ValueError, match="limit must be a non-negative integer"):
        await sandbox.read_file("sample.txt", limit=-1)


@pytest.mark.asyncio
async def test_agent_cost_rate_defaults_are_owned_by_rust():
    agent = host_of(Agent(request=AgentRequest(
        model_provider=host_model(MockModel(
            [{"content": "done", "prompt_tokens": 1, "completion_tokens": 1}]
        ))
    )))
    assert agent.prompt_cost_per_million_tokens is None
    assert agent.completion_cost_per_million_tokens is None
    result = await agent.run_async("Use the runtime default price rates.")
    assert result.total_cost_usd == pytest.approx(20 / 1_000_000)


def test_agent_constructor_does_not_apply_python_only_cost_rate_validation():
    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(MockModel()), prompt_cost_per_million_tokens=-1.0)))
    assert agent.prompt_cost_per_million_tokens == -1.0


def test_agent_does_not_accept_python_only_interceptor_or_permission_adapters():
    with pytest.raises(TypeError, match="'interceptors'"):
        host_of(Agent(request=AgentRequest(interceptors=[])))
    with pytest.raises(TypeError, match="'permissions'"):
        host_of(Agent(request=AgentRequest(permissions=[])))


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
    with pytest.raises(IshError, match="Access denied: '../../outside.txt' outside"):
        await sandbox.read_file("../../outside.txt")


@pytest.mark.asyncio
async def test_agent_with_inbuilt_filesystem_tools(tmp_path):
    tools = filesystem_tools(root_dir=tmp_path).tools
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

    agent = Agent(request=AgentRequest(
        agent_name="coding_agent",
        model_provider=host_model(mock_model),
        tools=tools,
    ))

    result = await agent.run_async("Please calculate 2+2 via python")
    assert "Calculation finished" in result.content
    assert result.tool_calls_count == 2
    assert (tmp_path / "calc.py").read_text() == "print(2 + 2)"


async def test_unified_subagent_task_delegation():
    # Define specialized subagent
    coder_model = MockModel(
        [
            ModelResponse(content="def greet(): return 'hello'", tool_calls=[]),
        ]
    )
    coder_agent = Agent(request=AgentRequest(agent_name="python_coder", model_provider=host_model(coder_model)))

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

    lead_agent = host_of(Agent(request=AgentRequest(
        agent_name="orchestrator",
        model_provider=host_model(lead_model),
        subagents=[coder_agent],
    )))

    # Rust builds the task tool from the declared host subagent
    assert [item["name"] for item in lead_agent._host_subagents] == ["python_coder"]
    assert "python_coder" in lead_agent.primitives

    res = await lead_agent.run_async("Please write a greet function")
    assert "Coder finished" in res.content
    assert res.tool_calls_count == 1


@pytest.mark.asyncio
async def test_portable_subagent_source_scoping_uses_shared_rust_dispatch():
    from ish.integrations.persistence import PersistenceStore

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
    persistence = PersistenceStore(path=":memory:")
    agent = host_of(Agent(request=AgentRequest(
        agent_name="source_scoping_parent",
        model_provider=host_model(model),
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
        persistence_handle=persistence,
    )))
    agent.runner.source_data = {
        "invoice_data": "invoice total = 42",
        "unrelated_notes": "private unrelated notes",
    }

    result = await with_request(agent, trace_id="source-scope-trace").run_async("Review invoice_data in the source document.")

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
    spans = persistence.list_spans("source-scope-trace")
    child_spans = [
        span
        for span in spans
        if span["entity_type"] == "agent_run"
        and span["name"] in {"reviewer", "verifier"}
    ]
    assert {span["name"] for span in child_spans} == {"reviewer", "verifier"}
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
        agent = Agent(request=AgentRequest(
            agent_name="cancel-parent",
            model=dict(
                provider="openai_chat",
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
        ))
        running = asyncio.create_task(agent.run_async("Coordinate the review."))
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
