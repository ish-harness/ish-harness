from mock_model import MockModel
import json
import pytest
from ish import (
    Agent,
    ContextStore,
    Subagent,
    SubagentDefinition,
    tool,
    ModelResponse,
    PersistenceStore,
    ToolCall,
)
from ish.primitives.types import (
    CircularDelegationError,
    RecursionDepthExceededError,
    current_delegation,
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
    result = await agent.run_async("Review the invoice")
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
    # Rust builds the `task` tool from host_subagents; the SDK registers no tool of its own for it.
    assert [item["name"] for item in parent._host_subagents] == ["host_child"]
    assert "task" not in parent.primitives
    prompt = parent._assemble_instructions()
    assert "portable_child" in prompt
    assert "host_child" in prompt


@pytest.mark.asyncio
async def test_an_agent_declared_as_a_subagent_does_not_return_directly():
    """return_direct is a subagent declaration's option (Subagent(agent_instance=..., return_direct=True)), never an
    Agent's: an Agent passed in `subagents` answers its parent, which writes the final answer."""
    child_model = MockModel([ModelResponse(content="Child answer.", tool_calls=[])])
    child = Agent(name="legacy_child", model=child_model)
    with pytest.raises(TypeError):
        Agent(name="legacy_child", model=child_model, return_direct=True)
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

    result = await parent.run_async("Delegate and return the child answer.")

    assert result.content == "Parent final answer."
    assert child_model.index == 1
    assert len(parent_model.call_history) == 2
    assert len(child_model.call_history) == 1


@pytest.mark.asyncio
async def test_host_subagent_does_not_inherit_parent_context_or_store_report():
    context = ContextStore()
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
    await parent.run_async("Delegate")

    assert callback_prompts
    assert context.get("existing")["value"] == "caller-owned"
    assert context.get("reviewer_report") is None


@tool(name='multiply', description='Multiply two numbers.', parameters_schema={'type': 'object', 'properties': {'a': {'type': 'integer'}, 'b': {'type': 'integer'}}, 'required': ['a', 'b']})
async def multiply(a: int, b: int) -> int:
    """Multiply numbers."""
    return a * b


@pytest.mark.asyncio
async def test_subagent_delegation(tmp_path):
    db_file = str(tmp_path / "subagent_traces.db")
    logger = PersistenceStore(path=db_file)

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

    result = await parent_bot.run_async("Compute 6 times 7 using specialist.")
    assert "42" in result.content

    # Inspect traces
    traces = logger.list_traces()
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

    # 1. Rust builds the task tool from host_subagents (the SDK registers none)
    assert "task" not in lead_agent.primitives
    assert [item["name"] for item in lead_agent._host_subagents] == ["data_analyzer"]

    # 2. System prompt assembly includes subagent directory
    instructions = lead_agent._assemble_instructions()
    assert "### Available Subagents" in instructions
    assert "data_analyzer" in instructions

    # 3. The model's task call (standard keys, then alternate keys) runs the host subagent through Rust
    sub_model.queue_response(ModelResponse(content="Alternate key success.", tool_calls=[]))
    lead_agent.model.queue_response(ModelResponse(content=None, tool_calls=[ToolCall(name="task", arguments={
        "subagent_name": "data_analyzer", "prompt": "Summarize", "context": "raw content 123"})]))
    lead_agent.model.queue_response(ModelResponse(content=None, tool_calls=[ToolCall(name="task", arguments={
        "subagent_type": "data_analyzer", "description": "Check numbers"})]))
    lead_agent.model.queue_response(ModelResponse(content="done", tool_calls=[]))
    result = await lead_agent.run_async("analyze")
    assert result.content == "done"
    tool_results = [m.content for m in lead_agent.model.call_history[-1] if getattr(m, "role", None) == "tool"]
    assert "Analyzed successfully" in tool_results[0]
    assert "Alternate key success" in tool_results[1]






@pytest.mark.asyncio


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

    agent.runner.run_async = run_stub
    agent.runner.stream_async = stream_stub

    await agent.run_async("ordinary prompt", worker_id=41)
    events = [event async for event in agent.stream_async("ordinary prompt", worker_id=42)]

    assert captured["run"]["worker_id"] == 41
    assert captured["stream"]["worker_id"] == 42
    assert len(events) == 1




@pytest.mark.asyncio
async def test_recursion_and_cycle_decisions_on_a_forwarded_delegation_are_rust_owned():
    """A run started with (or under) a delegation state is checked by Rust's agent.run, not by the SDK."""
    cyclical = Agent(name="parent", model=MockModel([]), max_depth=5)
    depth_limited = Agent(name="child", model=MockModel([]), max_depth=1)
    delegation = {"depth": 1, "chain": ["parent", "worker"]}

    with pytest.raises(CircularDelegationError):
        await cyclical.run_async("go", delegation=delegation)
    assert cyclical.model.call_history == []

    token = current_delegation.set(delegation)
    try:
        with pytest.raises(RecursionDepthExceededError):
            await depth_limited.run_async("go")
    finally:
        current_delegation.reset(token)
    assert depth_limited.model.call_history == []


def _delegating_model(subagent_name, final):
    return MockModel([
        ModelResponse(content=None, tool_calls=[ToolCall(name="task", arguments={"subagent_name": subagent_name, "prompt": "go"})]),
        ModelResponse(content=final, tool_calls=[]),
    ])


def _tool_results(model):
    return [message.content for call in model.call_history for message in call if getattr(message, "role", None) == "tool"]


@pytest.mark.asyncio
async def test_a_delegation_cycle_is_refused_before_the_repeated_agent_runs():
    inner_alpha = Agent(name="alpha", model=_delegating_model("beta", "inner alpha"))
    beta = Agent(name="beta", model=_delegating_model("alpha", "beta done"), subagents=[inner_alpha])
    alpha = Agent(name="alpha", model=_delegating_model("beta", "alpha done"), subagents=[beta])

    # A delegation refusal (code subagent_cycle) is a fatal host tool failure: Rust ends every enclosing run with it.
    with pytest.raises(
        CircularDelegationError,
        match=r"^Circular subagent delegation detected: alpha -> beta$",
    ) as raised:
        await alpha.run_async("delegate in a circle")

    assert raised.value.code == "subagent_cycle"
    assert raised.value.chain == ["alpha", "beta"]
    assert inner_alpha.model.call_history == []
    assert _tool_results(beta.model) == []


@pytest.mark.asyncio
async def test_a_delegation_past_max_depth_is_refused_before_the_child_runs():
    leaf = Agent(name="leaf", model=MockModel([ModelResponse(content="leaf done", tool_calls=[])]), max_depth=1)
    middle = Agent(name="middle", model=_delegating_model("leaf", "middle done"), subagents=[leaf])
    root = Agent(name="root", model=_delegating_model("middle", "root done"), subagents=[middle])

    # A delegation refusal (code subagent_depth_exceeded) is a fatal host tool failure: Rust ends every enclosing run.
    with pytest.raises(
        RecursionDepthExceededError,
        match=r"^Subagent recursion depth 3 exceeded max_depth=1\. Delegation chain: root -> middle -> leaf$",
    ) as raised:
        await root.run_async("delegate twice")

    assert raised.value.code == "subagent_depth_exceeded"
    assert raised.value.depth == 3
    assert raised.value.max_depth == 1
    assert leaf.model.call_history == []
    assert _tool_results(middle.model) == []
