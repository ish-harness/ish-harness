from ish import AgentRequest
import pytest
from ish import Agent, tool, ToolCall, ModelResponse, ChatMessage
from ish.errors import IshError
from mock_model import host_model, host_of


class ScriptedModel:
    def __init__(self, responses):
        self.responses = list(responses)
        self.turn = 0
        self.captured_tools = []
        self.captured_messages = []

    async def generate_async(self, messages, tools=None, chunks=None):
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

    agent = host_of(Agent(request=AgentRequest(
        agent_name="metadata_agent",
        model_provider=host_model(ScriptedModel([])),
        instructions="Inspect tool metadata.",
        tools=[conflicting_mutator, conflicting_reader, inferred_parallel_reader],
    )))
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
    with pytest.raises(IshError, match="read_only must be a boolean or None"):
        tool(lambda: "x", read_only="false")
    with pytest.raises(IshError, match="mutates must be a boolean or None"):
        tool(lambda: "x", mutates=1)
    with pytest.raises(IshError, match="parallel_safe must be a boolean or None"):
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
    agent = host_of(Agent(request=AgentRequest(
        agent_name="react_agent",
        model_provider=host_model(model),
        instructions=instructions,
        tools=[write_data],
    )))

    result = await agent.run_async("Perform write")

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

    agent = Agent(request=AgentRequest(
        agent_name="reasoning_agent",
        model_provider=host_model(model),
    ))

    result = await agent.run_async("Solve complex logic puzzle")
    assert result.content == "Thinking completed."
    assert result.reasoning_tokens == 35
    assert result.completion_tokens == 40
    assert result.prompt_tokens == 25


@pytest.mark.asyncio
async def test_agent_reasoning_effort_is_a_run_field_rust_applies_over_the_model():
    """reasoning_effort is the agent.run field: the model configuration stays as given, and Rust's value for the run
    (what a host model sees in its options) is the agent's, over the model's own."""
    from ish import HostModelProvider

    agent_default = host_of(Agent(request=AgentRequest(agent_name="default_agent", model="gpt-5")))
    assert agent_default.reasoning_effort is None
    assert agent_default._model == "gpt-5"  # a name: Rust resolves it
    assert host_of(Agent(request=AgentRequest(agent_name="high_agent", model="gpt-5", reasoning_effort="high")))._model == "gpt-5"

    seen = []

    async def generate(request):
        seen.append(dict(request.options))
        return ModelResponse(content="ok")

    model = HostModelProvider(generate, options={"reasoning_effort": "low"})
    await Agent(request=AgentRequest(agent_name="effort", model_provider=host_model(model), reasoning_effort="high")).run_async("go")
    await Agent(request=AgentRequest(agent_name="own", model_provider=host_model(model))).run_async("go")
    assert [options.get("reasoning_effort") for options in seen] == ["high", "low"]
    with pytest.raises(IshError, match="reasoning_effort must be a string or None"):
        await Agent(request=AgentRequest(agent_name="bad", model_provider=host_model(model), reasoning_effort=3)).run_async("go")
