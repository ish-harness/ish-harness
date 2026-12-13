from ish import AgentRequest
from mock_model import host_model, host_of, MockModel
import pytest
from types import SimpleNamespace
from ish import Agent, ChatMessage, IshClient, ModelCascade, ModelConfig, ModelProviders, ModelResponse, ToolCall
from ish.errors import InvalidArgumentError, IshError

# A model is the agent.run `model` configuration every SDK takes (provider, model, base_url, api_key, ...): a mapping
# in Python. Rust resolves an omitted provider, validates the configuration (model.provider.normalize) and runs it
# (model.generate); the typed client reaches each operation, as in Go, C#, Java and TypeScript.


def test_agent_runtime_defaults_are_left_to_rust():
    agent = host_of(Agent())
    assert agent.max_turns is None
    assert agent._model == {}
    assert "You are a helpful AI assistant." in agent._assemble_instructions()


def test_agent_model_name_and_mapping_are_the_rust_configuration():
    assert host_of(Agent(request=AgentRequest(model="claude-3-5-sonnet")))._model == "claude-3-5-sonnet"  # Rust resolves a name
    assert ModelConfig.from_name("claude-3-5-sonnet") == {"name": "claude-3-5-sonnet"}
    config = {"provider": "anthropic", "model": "claude-test", "timeout": 120}
    agent = host_of(Agent(request=AgentRequest(model=config, reasoning_effort="high")))  # an agent.run field Rust applies, not part of the model
    assert agent._model == config
    assert config == {"provider": "anthropic", "model": "claude-test", "timeout": 120}



async def test_a_model_given_by_name_runs_as_the_configuration_rust_resolves():
    for model in ("gpt-4o-mini", ModelConfig.from_name("gpt-4o-mini")):
        agent = Agent(request=AgentRequest(model=model, model_provider=host_model(MockModel([{"content": "named"}]))))
        assert (await agent.run_async("go")).content == "named"


async def test_a_draft_model_given_by_name_runs_as_the_configuration_rust_resolves():
    for draft in ("small", ModelConfig.from_name("small")):
        agent = Agent(request=AgentRequest(model="gpt-4o-mini", speculative_draft_model=draft,
                                           model_provider=host_model(MockModel([{"content": "named"}]))))
        assert (await agent.run_async("go")).content == "named"


def test_model_providers_build_a_typed_model_config_the_agent_takes():
    config = ModelProviders().openai_chat(model="gpt-4.1-mini", retry_attempts=2)
    assert isinstance(config, ModelConfig)
    assert (config.provider, config.name, config.retry_attempts) == ("openai_chat", "gpt-4.1-mini", 2)
    assert ModelProviders().resolve(model="claude-3-5-haiku").provider == "anthropic"
    Agent(request=AgentRequest(model=config))

@pytest.mark.asyncio
async def test_mock_model_behavior():
    """Verify MockModel deterministic queueing and chunk streaming."""
    chunks = []
    sink = SimpleNamespace(send=chunks.append)

    mock = MockModel(
        [
            ModelResponse(content="First response", tool_calls=[]),
            ModelResponse(
                content="Second response",
                tool_calls=[ToolCall(name="foo", arguments={"x": 1})],
            ),
        ]
    )

    # First turn
    r1 = await mock.generate_async([ChatMessage(role="user", content="hi")], None, sink)
    assert r1.content == "First response"
    assert chunks == ["First response"]

    # Second turn
    r2 = await mock.generate_async([ChatMessage(role="user", content="next")])
    assert r2.content == "Second response"
    assert len(r2.tool_calls) == 1
    assert r2.tool_calls[0].name == "foo"
    assert r2.tool_calls[0].arguments == {"x": 1}

    # Queue exhausted
    r3 = await mock.generate_async([ChatMessage(role="user", content="empty")])
    assert r3.content == "Mock default response"
    assert len(mock.call_history) == 3


def test_provider_resolution_is_rust_owned():
    client = IshClient()
    assert client.model_provider_resolve(model="claude-3-5-sonnet")["provider"] == "anthropic"
    assert client.model_provider_resolve(model="gemini-2.5-flash")["provider"] == "gemini"
    assert client.model_provider_resolve(model="gpt-4.1-mini")["provider"] == "openai_chat"
    responses = client.model_provider_resolve(model="gpt-4.1-mini", base_url="https://api.openai.com/v1/responses")
    assert responses["provider"] == "openai_responses"
    assert client.model_provider_resolve(model="claude-3-5-sonnet", provider="openai_chat")["provider"] == "openai_chat"


def test_provider_defaults_and_aliases_are_normalized_in_rust():
    client = IshClient()
    anthropic = client.model_provider_normalize(provider="anthropic", model="claude-3-5-sonnet")
    assert anthropic["base_url"].startswith("https://api.anthropic.com")
    gemini = client.model_provider_normalize(provider="gemini", model="gemini-2.5-flash")
    assert gemini["base_url"].startswith("https://generativelanguage.googleapis.com")
    assert client.model_provider_normalize(provider="openai_chat", model="gpt-test", max_output_tokens=123)["max_output_tokens"] == 123


@pytest.mark.parametrize(
    "fields, message",
    [
        ({"retry_attempts": 1.5}, "retry_attempts must be an integer"),
        ({"max_output_tokens": 0}, "max_output_tokens must be a positive 32-bit integer"),
        ({"temperature": "nan"}, "temperature must be finite"),
        ({"store": 1}, "store must be a boolean"),
        ({"cached_prompt_cost_per_million_tokens": -0.1}, "must be non-negative"),
    ],
)
def test_invalid_provider_configuration_is_refused_by_rust(fields, message):
    with pytest.raises(IshError, match=message):
        IshClient().model_provider_normalize(provider="openai_chat", **fields)


def test_max_tokens_is_not_a_model_option():
    with pytest.raises(TypeError, match="max_tokens"):
        IshClient().model_provider_normalize(provider="openai_chat", max_tokens=100)


@pytest.mark.parametrize("temperature", [float("nan"), float("inf"), float("-inf")])
def test_non_finite_temperature_is_refused_by_rust(temperature):
    with pytest.raises(InvalidArgumentError, match=r"payload contains a non-finite number \(NaN or Infinity\)"):
        IshClient().model_provider_normalize(provider="openai_chat", temperature=temperature)


def test_provider_feature_compatibility_errors_come_from_rust():
    message = [{"role": "user", "content": "hello"}]
    cases = [
        ({"provider": "openai_chat", "model": "gpt-test", "anthropic_prompt_caching": True},
         "anthropic_prompt_caching is supported only by the Anthropic provider"),
        ({"provider": "anthropic", "model": "claude-test", "store": True}, "store is supported only by openai_responses"),
    ]
    for config, reason in cases:
        with pytest.raises(IshError, match=reason):
            IshClient().model_generate(model=config, messages=message)


def test_cascade_members_are_model_configurations():
    provenance = {"source": "internal-rate-card", "revision": "2026-11", "expires_at_unix": 1_900_000_000.0}
    first = {"provider": "openai_chat", "model": "gpt-test", "timeout": 120, "cost_rate_provenance": provenance,
             "cached_prompt_cost_per_million_tokens": 0.25, "extra_headers": {"x-tenant": "blue"}}
    second = {"provider": "anthropic", "model": "claude-test", "anthropic_prompt_caching": True}
    cascade = ModelCascade([first, second])
    providers = cascade._ish_rust_model_config()["providers"]
    assert [item["timeout"] for item in providers if "timeout" in item] == [120]
    assert providers[0]["cost_rate_provenance"] == provenance
    assert providers[0]["cached_prompt_cost_per_million_tokens"] == 0.25
    assert providers[0]["extra_headers"] == {"x-tenant": "blue"}
    assert providers[1]["anthropic_prompt_caching"] is True
