import pytest
from ish import Agent, tool, ToolCall, ModelResponse, ChatMessage


class ScriptedModel:
    def __init__(self, responses):
        self.responses = list(responses)
        self.turn = 0
        self.captured_tools = []
        self.captured_messages = []

    async def generate(self, messages, tools=None):
        self.captured_messages.append(
            [ChatMessage(**m) if isinstance(m, dict) else m for m in messages]
        )
        if tools is not None:
            self.captured_tools.append(tools)
        if self.turn < len(self.responses):
            resp = self.responses[self.turn]
            self.turn += 1
            return resp
        return ModelResponse(content="Fallback completion")


def test_tool_mutation_attributes():
    @tool(name='default_query', description='Test helper for default_query.')
    def default_query() -> str:
        return "query"

    @tool(name='explicit_mutator', mutates=True, description='Test helper for explicit_mutator.')
    def explicit_mutator() -> str:
        return "mutated"

    @tool(name='explicit_read_only', read_only=True, description='Test helper for explicit_read_only.')
    def explicit_read_only() -> str:
        return "readonly"

    @tool(name='legacy_read_only_false', read_only=False, description='Test helper for legacy_read_only_false.')
    def legacy_read_only_false() -> str:
        return "legacy"

    @tool(name='mutates_false', mutates=False, description='Test helper for mutates_false.')
    def mutates_false() -> str:
        return "not mutated"

    assert default_query.read_only is True
    assert default_query.mutates is False

    assert explicit_mutator.read_only is False
    assert explicit_mutator.mutates is True

    assert explicit_read_only.read_only is True
    assert explicit_read_only.mutates is False

    assert legacy_read_only_false.read_only is False
    assert legacy_read_only_false.mutates is True

    assert mutates_false.read_only is True
    assert mutates_false.mutates is False


def test_tool_mutation_flags_are_independent_and_parallel_safe_is_overridable():
    @tool(name='conflicting_mutator', read_only=True, mutates=True, parallel_safe=True, description='Test helper for conflicting_mutator.')
    def conflicting_mutator() -> str:
        return "mutated"

    @tool(name='conflicting_reader', read_only=False, mutates=False, parallel_safe=False, description='Test helper for conflicting_reader.')
    def conflicting_reader() -> str:
        return "read"

    @tool(name='inferred_parallel_reader', description='Test helper for inferred_parallel_reader.')
    def inferred_parallel_reader() -> str:
        return "read"

    assert (conflicting_mutator.read_only, conflicting_mutator.mutates) == (True, True)
    assert conflicting_mutator.parallel_safe is True
    assert (conflicting_reader.read_only, conflicting_reader.mutates) == (False, False)
    assert conflicting_reader.parallel_safe is False
    assert inferred_parallel_reader.read_only is True
    assert inferred_parallel_reader.mutates is False
    assert inferred_parallel_reader.parallel_safe is None

    agent = Agent(
        name="metadata_agent",
        model=ScriptedModel([]),
        instructions="Inspect tool metadata.",
        tools=[conflicting_mutator, conflicting_reader, inferred_parallel_reader],
    )
    wrapped = agent.runner._wrapped_tools()
    assert (
        wrapped["conflicting_mutator"].read_only,
        wrapped["conflicting_mutator"].mutates,
    ) == (True, True)
    assert wrapped["conflicting_mutator"].parallel_safe is True
    assert (
        wrapped["conflicting_reader"].read_only,
        wrapped["conflicting_reader"].mutates,
    ) == (False, False)
    assert wrapped["conflicting_reader"].parallel_safe is False
    assert wrapped["inferred_parallel_reader"].parallel_safe is True


def test_tool_execution_flags_reject_non_boolean_values_at_rust_boundary():
    with pytest.raises(TypeError, match="read_only must be a boolean or None"):
        tool(lambda: "x", read_only="false")
    with pytest.raises(TypeError, match="mutates must be a boolean or None"):
        tool(lambda: "x", mutates=1)
    with pytest.raises(TypeError, match="parallel_safe must be a boolean or None"):
        tool(lambda: "x", parallel_safe=[])


@pytest.mark.asyncio
async def test_pure_react_immediate_termination():
    """Verify clean ReAct termination: when tool calls are empty, turn halts without synthetic continuation."""
    writes = []

    @tool(name='write_data', read_only=False, description='Test helper for write_data.')
    def write_data(text: str) -> str:
        writes.append(text)
        return "Written."

    model = ScriptedModel(
        [
            ModelResponse(
                content=None,
                tool_calls=[ToolCall(name="write_data", arguments={"text": "v1"})],
            ),
            ModelResponse(content="Single pass complete."),
        ]
    )

    instructions = (
        "You are a specialized test assistant with strict system instructions."
    )
    agent = Agent(
        name="react_agent",
        model=model,
        instructions=instructions,
        tools=[write_data],
    )

    result = await agent.run("Perform write")

    assert result.content == "Single pass complete."
    assert writes == ["v1"]
    # Check that system prompt is byte-for-byte identical
    assert agent.instructions == instructions
    # Check that only the user's write_data tool was exposed to the model
    exposed_names = [t["function"]["name"] for t in model.captured_tools[0]]
    assert exposed_names == ["write_data"]
    # No continuation messages injected
    proceed_messages = [m for m in result.history if m.content == "Proceed."]
    assert len(proceed_messages) == 0


@pytest.mark.asyncio
async def test_reasoning_tokens_telemetry():
    """Verify that reasoning_tokens from ModelResponse are preserved and aggregated on AgentResult."""
    model = ScriptedModel(
        [
            ModelResponse(
                content="Thinking completed.",
                prompt_tokens=25,
                completion_tokens=40,
                reasoning_tokens=35,
            ),
        ]
    )

    agent = Agent(
        name="reasoning_agent",
        model=model,
    )

    result = await agent.run("Solve complex logic puzzle")
    assert result.content == "Thinking completed."
    assert result.reasoning_tokens == 35
    assert result.completion_tokens == 40
    assert result.prompt_tokens == 25


def test_agent_reasoning_effort_propagation():
    """Verify that reasoning_effort passed to Agent propagates to underlying OpenAICompatibleModel."""
    agent_default = Agent(name="default_agent", model="gpt-5")
    assert agent_default.reasoning_effort is None
    assert agent_default.model.reasoning_effort is None

    agent_high = Agent(name="high_agent", model="gpt-5", reasoning_effort="high")
    assert agent_high.reasoning_effort == "high"
    assert agent_high.model.reasoning_effort == "high"
