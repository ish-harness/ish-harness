from mock_model import MockModel
import pytest
from ish import Agent, ChatMessage, IshClient, ModelCascade, ModelConfig, ModelProviders, ModelResponse, ToolCall
from ish.errors import InvalidArgumentError, IshError
from ish.primitives.runner import _WrappedModel

# A model is the agent.run `model` configuration every SDK takes (provider, model, base_url, api_key, ...): a mapping
# in Python. Rust resolves an omitted provider, validates the configuration (model.provider.normalize) and runs it
# (model.generate); the typed client reaches each operation, as in Go, C#, Java and TypeScript.


def test_agent_runtime_defaults_are_left_to_rust():
    agent = Agent()
    assert agent.max_turns is None
    assert agent.model == {}
    assert "You are a helpful AI assistant." in agent._assemble_instructions()


def test_agent_model_name_and_mapping_are_the_rust_configuration():
    assert Agent(model="claude-3-5-sonnet").model == {"model": "claude-3-5-sonnet"}
    config = {"provider": "anthropic", "model": "claude-test", "timeout": 120}
    agent = Agent(model=config, reasoning_effort="high")  # an agent.run field Rust applies, not part of the model
    assert agent.model == config
    assert config == {"provider": "anthropic", "model": "claude-test", "timeout": 120}



def test_model_providers_build_a_typed_model_config_the_agent_takes():
    config = ModelProviders().openai_chat(model="gpt-4.1-mini", retry_attempts=2)
    assert isinstance(config, ModelConfig)
    assert (config.provider, config.name, config.retry_attempts) == ("openai_chat", "gpt-4.1-mini", 2)
    assert ModelProviders().resolve(model="claude-3-5-haiku").provider == "anthropic"
    Agent(model=config)

def test_wrapped_model_forwards_provider_config_without_classifying_it():
    class HostModel:
        def _ish_rust_model_config(self):
            return {"provider": "host-specific-provider", "model": "custom"}

    assert _WrappedModel(HostModel(), None)._ish_rust_model_config() == {
        "provider": "host-specific-provider",
        "model": "custom",
    }


@pytest.mark.asyncio
async def test_mock_model_behavior():
    """Verify MockModel deterministic queueing and chunk streaming."""
    chunks = []

    def on_chunk(text: str):
        chunks.append(text)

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
    r1 = await mock.generate(
        [ChatMessage(role="user", content="hi")], on_chunk=on_chunk
    )
    assert r1.content == "First response"
    assert chunks == ["First response"]

    # Second turn
    r2 = await mock.generate([ChatMessage(role="user", content="next")])
    assert r2.content == "Second response"
    assert len(r2.tool_calls) == 1
    assert r2.tool_calls[0].name == "foo"
    assert r2.tool_calls[0].arguments == {"x": 1}

    # Queue exhausted
    r3 = await mock.generate([ChatMessage(role="user", content="empty")])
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
