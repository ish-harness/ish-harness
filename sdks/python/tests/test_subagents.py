from mock_model import MockModel
import json
import pytest
from ish import (
    Agent,
    Context,
    Subagent,
    SubagentDefinition,
    tool,
    ModelResponse,
    SQLiteLogger,
    ToolCall,
)
from ish.primitives.types import (
    CircularDelegationError,
    RecursionDepthExceededError,
    current_agent_chain,
    current_agent_depth,
)


@pytest.mark.parametrize(
    "kwargs, message",
    [
        ({"name": "reviewer", "max_turns": 0}, "max_turns must be a positive integer"),
        ({"name": "reviewer", "max_turns": True}, "max_turns must be a positive integer"),
        ({"name": "reviewer", "max_depth": -1}, "max_depth must be a non-negative integer"),
        ({"name": "reviewer", "max_depth": False}, "max_depth must be a non-negative integer"),
        ({"name": "   "}, "non-empty name"),
        ({"name": "reviewer", "return_direct": "yes"}, "return_direct must be a boolean"),
    ],
)
def test_portable_subagent_definition_validation_is_owned_by_rust(kwargs, message):
    definition = SubagentDefinition(**kwargs)
    # Constructing the Python DTO only stores the descriptor. Rust validates
    # it when the runner builds the portable dispatcher for an actual run.
    agent = Agent(
        name="invalid-subagent-parent",
        model=MockModel([]),
        subagents=[definition],
    )
    with pytest.raises((RuntimeError, ValueError), match=message):
        import asyncio

        asyncio.run(agent.run("trigger dispatcher validation"))


def test_portable_subagent_definition_preserves_invalid_return_direct_value():
    definition = SubagentDefinition(name="reviewer", return_direct="yes")
    assert definition.to_dict()["return_direct"] == "yes"


def test_portable_subagent_definition_serializes_child_model_configuration():
    definition = SubagentDefinition(
        name="reviewer", model={"provider": "anthropic", "model": "claude-sonnet"}
    )
    assert definition.to_dict()["model"] == {
        "provider": "anthropic",
        "model": "claude-sonnet",
    }
    assert "return_direct" not in definition.to_dict()


def test_portable_subagent_definition_allows_rust_model_string_form():
    definition = SubagentDefinition(name="reviewer", model="gpt-4o-mini")
    assert definition.to_dict()["model"] == "gpt-4o-mini"


@pytest.mark.asyncio
async def test_portable_subagent_definition_runs_through_shared_rust_dispatch():
    model = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "reviewer",
                            "prompt": "Review invoice",
                        },
                    )
                ],
            ),
            ModelResponse(content="Child reviewed invoice.", tool_calls=[]),
            ModelResponse(content="Parent received the review.", tool_calls=[]),
        ]
    )
    agent = Agent(
        name="portable-parent",
        model=model,
        subagents=[
            SubagentDefinition(
                name="reviewer",
                description="Review invoices",
                instructions="Check totals.",
                tools=[],
            )
        ],
    )
    assert "task" not in agent.primitives
    result = await agent.run("Review the invoice")
    assert result.content == "Parent received the review."


def test_portable_and_host_subagents_are_planned_together_by_rust():
    async def host_review(prompt: str) -> str:
        return prompt

    parent = Agent(
        name="mixed-subagent-parent",
        model=MockModel([]),
        subagents=[
            SubagentDefinition(
                name="portable_child",
                description="Rust-dispatched child",
                instructions="Review the input.",
            ),
            Subagent(
                host_review,
                name="host_child",
                description="Host callback child",
            ),
        ],
    )

    assert [item["name"] for item in parent._native_subagents] == ["portable_child"]
    assert "task" in parent.primitives
    prompt = parent._assemble_instructions()
    assert "portable_child" in prompt
    assert "host_child" in prompt


@pytest.mark.asyncio
async def test_child_return_direct_is_not_inherited_by_python_task_tool():
    child_model = MockModel([ModelResponse(content="Child answer.", tool_calls=[])])
    child = Agent(name="legacy_child", model=child_model, return_direct=True)
    parent_model = MockModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "legacy_child",
                            "prompt": "Answer directly",
                        },
                    )
                ],
                ),
                ModelResponse(content="Parent final answer.", tool_calls=[]),
        ]
    )
    parent = Agent(name="legacy_parent", model=parent_model, subagents=[child])

    result = await parent.run("Delegate and return the child answer.")

    assert result.content == "Parent final answer."
    assert child_model.index == 1
    assert len(parent_model.call_history) == 2
    assert len(child_model.call_history) == 1


@pytest.mark.asyncio
async def test_host_subagent_does_not_inherit_parent_context_or_store_report():
    context = Context()
    context.set("existing", "caller-owned")
    callback_prompts = []

    async def review(prompt: str) -> str:
        callback_prompts.append(prompt)
        return "review report"

    model = MockModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={"subagent_name": "reviewer", "prompt": "Review it"},
                    )
                ],
            ),
            ModelResponse(content="Done.", tool_calls=[]),
        ]
    )
    parent = Agent(
        name="parent",
        model=model,
        context=context,
        pass_by_reference=True,
        subagents=[Subagent(review, name="reviewer", description="Review source")],
    )
    await parent.run("Delegate")

    assert callback_prompts
    assert context.get("existing") == "caller-owned"
    assert context.get("reviewer_report") is None


@tool(name='multiply', description='Multiply two numbers.', parameters_schema={'type': 'object', 'properties': {'a': {'type': 'integer'}, 'b': {'type': 'integer'}}, 'required': ['a', 'b']})
async def multiply(a: int, b: int) -> int:
    """Multiply numbers."""
    return a * b


@pytest.mark.asyncio
async def test_subagent_delegation(tmp_path):
    db_file = str(tmp_path / "subagent_traces.db")
    logger = SQLiteLogger(db_path=db_file)

    # Subagent model setup: performs calculation
    subagent_model = MockModel(
        [
            ModelResponse(
                content="Calculating 6 * 7",
                tool_calls=[ToolCall(name="multiply", arguments={"a": 6, "b": 7})],
            ),
            ModelResponse(content="42", tool_calls=[]),
        ]
    )

    sub_bot = Agent(
        name="math_specialist",
        model=subagent_model,
        tools=[multiply],
        persistence=logger,
    )

    # Parent agent model setup: calls the math_specialist subagent
    parent_model = MockModel(
        [
            ModelResponse(
                content="Delegating to math specialist.",
                tool_calls=[
                    ToolCall(
                        name="math_specialist", arguments={"task": "What is 6 * 7?"}
                    )
                ],
            ),
            ModelResponse(content="The specialist calculated 42.", tool_calls=[]),
        ]
    )

    parent_bot = Agent(
        name="lead_coordinator",
        model=parent_model,
        subagents=[sub_bot],
        persistence=logger,
    )

    result = await parent_bot.run("Compute 6 times 7 using specialist.")
    assert "42" in result.content

    # Inspect traces
    traces = await logger.list_traces()
    # There should be 2 traces: parent run and subagent run
    assert len(traces) == 2
    agent_names = {t["agent_name"] for t in traces}
    assert "lead_coordinator" in agent_names
    assert "math_specialist" in agent_names


@pytest.mark.asyncio
async def test_subagent_task_schema_and_prompt_assembly():
    sub_model = MockModel(
        [
            ModelResponse(content="Analyzed successfully.", tool_calls=[]),
        ]
    )
    sub_agent = Agent(
        name="data_analyzer",
        instructions="Analyze data and return summary.",
        model=sub_model,
    )

    lead_agent = Agent(
        name="lead_analyst",
        instructions="Coordinate analysis pipeline.",
        model=MockModel([]),
        subagents=[sub_agent],
    )

    # 1. Task tool exists with rich description listing subagents
    assert "task" in lead_agent.primitives
    task_prim = lead_agent.primitives["task"]
    schema = task_prim.to_openai_tool()
    assert "data_analyzer" in schema["function"]["description"]
    assert "subagent_name" in schema["function"]["parameters"]["properties"]
    assert "context" in schema["function"]["parameters"]["properties"]
    assert "extra" not in schema["function"]["parameters"]["properties"]
    assert schema["function"]["parameters"]["required"] == ["subagent_name", "prompt"]
    assert task_prim.parameters_schema["additionalProperties"] is False

    # 2. System prompt assembly includes subagent directory
    instructions = lead_agent._assemble_instructions()
    assert "### Available Subagents" in instructions
    assert "data_analyzer" in instructions

    # 3. Execution works via standard schema
    res = await task_prim(
        subagent_name="data_analyzer", prompt="Summarize", context="raw content 123"
    )
    assert "Analyzed successfully" in res

    # 4. Execution works via alternate schema keys (subagent_type, description)
    sub_model.queue_response(
        ModelResponse(content="Alternate key success.", tool_calls=[])
    )
    res2 = await task_prim(subagent_type="data_analyzer", description="Check numbers")
    assert "Alternate key success" in res2






@pytest.mark.asyncio
async def test_data_handle_resolves_across_parent_subagent_boundary():
    """A child runner must resolve large payload handles stored by its parent."""
    raw_payload = "FULL_TELEMETRY_PAYLOAD:" + ("x" * 1600)
    received: list[str] = []

    @tool(name='fetch_telemetry', description='Test helper for fetch_telemetry.')
    async def fetch_telemetry() -> str:
        return raw_payload

    @tool(name='inspect_telemetry', description='Test helper for inspect_telemetry.')
    async def inspect_telemetry(payload: str) -> str:
        received.append(payload)
        return f"inspected {len(payload)} chars"

    class ParentModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            tool_results = [m for m in messages if m.role == "tool"]
            if not tool_results:
                return ModelResponse(
                    tool_calls=[ToolCall(name="fetch_telemetry", arguments={})]
                )
            if len(tool_results) == 1:
                stored = json.loads(tool_results[0].content)
                handle = stored["handle"]
                assert handle.startswith("$DATA:")
                return ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="task",
                            arguments={
                                "subagent_name": "analyst",
                                "prompt": "Inspect the provided telemetry.",
                                "context": f"Telemetry handle: {handle}",
                            },
                        )
                    ]
                )
            return ModelResponse(content="delegated")

    class ChildModel:
        async def generate(self, messages, tools=None, on_chunk=None):
            user_msg = next(m.content for m in messages if m.role == "user")
            handle = user_msg.split("$DATA:", 1)[1].split()[0].rstrip("`.")
            return (
                ModelResponse(
                    tool_calls=[
                        ToolCall(
                            name="inspect_telemetry",
                            arguments={"payload": f"$DATA:{handle}"},
                        )
                    ]
                )
                if not any(m.role == "tool" for m in messages)
                else ModelResponse(content="done")
            )

    from ish import Agent

    child = Agent(name="analyst", model=ChildModel(), tools=[inspect_telemetry])
    parent_ref = {}

    async def run_child(task: str, context: str | None = None) -> str:
        # This is application callback policy: the SDK passes context as a
        # separate value and does not splice it into the child's prompt.
        parent = parent_ref["parent"]
        child.runner.inherited_source_data = parent.runner.source_data
        prompt = f"{task}\n\n[Context Data]:\n{context}" if context else task
        return (await child.run(prompt)).content

    parent = Agent(
        name="coordinator",
        model=ParentModel(),
        tools=[fetch_telemetry],
        subagents=[Subagent(run_child, name="analyst")],
        auto_virtualize=True,
        virtualize_threshold=600,
    )
    parent_ref["parent"] = parent

    result = await parent.run("Fetch and delegate telemetry analysis")
    assert result.content == "delegated"
    assert received == [raw_payload]






@pytest.mark.asyncio
async def test_agent_run_and_stream_forward_explicit_worker_id():
    from ish.primitives.agent import Agent
    from ish.primitives.types import AgentResult, StreamEvent

    agent = Agent(name="worker-forwarding", model=object())
    captured = {}

    async def run_stub(**kwargs):
        captured["run"] = kwargs
        return AgentResult(trace_id="trace", content="done", history=[])

    async def stream_stub(**kwargs):
        captured["stream"] = kwargs
        yield StreamEvent(event_type="done", data={})

    agent.runner.run = run_stub
    agent.runner.stream = stream_stub

    await agent.run("ordinary prompt", worker_id=41)
    events = [event async for event in agent.stream("ordinary prompt", worker_id=42)]

    assert captured["run"]["worker_id"] == 41
    assert captured["stream"]["worker_id"] == 42
    assert len(events) == 1




@pytest.mark.asyncio
async def test_recursion_and_cycle_guard_decisions_are_rust_backed():
    cyclical = Agent(name="parent", model=MockModel([]), max_depth=5)
    depth_limited = Agent(name="child", model=MockModel([]), max_depth=1)

    chain_token = current_agent_chain.set(("parent", "worker"))
    depth_token = current_agent_depth.set(1)
    try:
        with pytest.raises(CircularDelegationError) as cycle:
            async with cyclical._depth_guard():
                pytest.fail("cycle guard should reject before entering the subagent")
        assert cycle.value.chain == ("parent", "worker")

        with pytest.raises(RecursionDepthExceededError) as depth:
            async with depth_limited._depth_guard():
                pytest.fail("depth guard should reject before entering the subagent")
        assert depth.value.depth == 2
        assert depth.value.max_depth == 1
        assert depth.value.chain == ("parent", "worker", "child")
    finally:
        current_agent_depth.reset(depth_token)
        current_agent_chain.reset(chain_token)
