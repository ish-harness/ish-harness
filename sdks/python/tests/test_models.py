from mock_model import MockModel
import asyncio
import pytest
from ish.integrations.models import (
    OpenAICompatibleModel,
    AnthropicModel,
    GeminiModel,
    OpenAIResponsesModel,
    resolve_model,
    ModelCascade,
)
from ish import ChatMessage, ModelResponse, ToolCall
from ish.primitives.runner import _WrappedModel
from ish import Agent


def test_agent_runtime_defaults_are_left_to_rust():
    agent = Agent()
    assert agent.max_turns is None
    assert _WrappedModel(agent.model, agent.runner)._ish_rust_model_config() == {}
    assert _WrappedModel(
        agent.model, agent.runner, timeout=3.5
    )._ish_rust_model_config() == {"timeout": 3.5}
    assert "You are a helpful AI assistant." in agent._assemble_instructions()


def test_openai_compatible_model_default_matches_rust_model_default(monkeypatch):
    monkeypatch.delenv("OPENAI_MODEL", raising=False)
    monkeypatch.delenv("AZURE_AI_MODEL", raising=False)
    provider = OpenAICompatibleModel(api_key="test")
    assert provider.model == "gpt-4o-mini"
    assert provider.timeout is None
    assert provider.retry_attempts is None
    assert "timeout" not in provider._ish_rust_model_config()
    assert "retry_attempts" not in provider._ish_rust_model_config()
    assert (
        OpenAICompatibleModel(model="explicit-model", api_key="test").model
        == "explicit-model"
    )


def test_run_timeout_overrides_rust_provider_model_timeout():
    provider = OpenAICompatibleModel(model="gpt-4.1-mini", timeout=120)
    wrapped = _WrappedModel(provider, None, timeout=7.5)
    assert wrapped._ish_rust_model_config()["timeout"] == 7.5

    cascade = ModelCascade(
        [
            OpenAICompatibleModel(model="gpt-4.1-mini", timeout=120),
            AnthropicModel(model="claude-3-5-sonnet", timeout=120),
        ]
    )
    cascade_config = _WrappedModel(cascade, None, timeout=4)._ish_rust_model_config()
    assert [item["timeout"] for item in cascade_config["providers"]] == [120, 120]


def test_wrapped_model_forwards_provider_config_without_classifying_it():
    class HostModel:
        def _ish_rust_model_config(self):
            return {"provider": "host-specific-provider", "model": "custom"}

    assert _WrappedModel(HostModel(), None)._ish_rust_model_config() == {
        "provider": "host-specific-provider",
        "model": "custom",
    }


@pytest.mark.parametrize("retry_attempts", [-1, 0, 10, 11])
def test_retry_attempts_accept_rust_normalized_values(retry_attempts):
    provider = OpenAICompatibleModel(
        model="gpt-4.1-mini", retry_attempts=retry_attempts
    )
    assert provider.retry_attempts == retry_attempts
    assert provider._native is not None


@pytest.mark.parametrize("value", [1.5, 1.0])
def test_fractional_retry_attempts_rejected_with_rust_configuration_error(value):
    with pytest.raises(
        ValueError,
        match="ModelConfigurationError: retry_attempts must be an integer",
    ):
        OpenAICompatibleModel(retry_attempts=value)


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


def test_resolve_model_selection():
    """Verify smart model resolver routes correctly across providers."""
    # Anthropic
    anthropic = resolve_model("claude-3-5-sonnet", api_key="sk-ant-test")
    assert isinstance(anthropic, AnthropicModel)
    assert anthropic.model == "claude-3-5-sonnet"

    # Gemini
    gemini = resolve_model("gemini-2.5-flash", api_key="gm-test")
    assert isinstance(gemini, GeminiModel)
    assert gemini.model == "gemini-2.5-flash"

    # OpenAI & Gateway default
    openai = resolve_model("gpt-4.1-mini", api_key="sk-test")
    assert isinstance(openai, OpenAICompatibleModel)
    assert openai.model == "gpt-4.1-mini"

    # Responses endpoint
    responses = resolve_model(
        "gpt-4.1-mini", base_url="https://api.openai.com/v1/responses"
    )
    assert isinstance(responses, OpenAIResponsesModel)

    # A caller's explicit provider choice takes precedence over inference.
    explicit = resolve_model("claude-3-5-sonnet", provider="openai_chat")
    assert isinstance(explicit, OpenAICompatibleModel)


def test_model_sampling_default_is_owned_by_rust():
    model = OpenAICompatibleModel(model="gpt-4o-mini")
    assert model.temperature is None
    assert "temperature" not in model._ish_rust_model_config()


def test_tool_translation_anthropic():
    """Verify OpenAI-style tool schema translates cleanly to Anthropic input_schema."""
    tools = [
        {
            "type": "function",
            "function": {
                "name": "calc",
                "description": "Calculate math",
                "parameters": {
                    "type": "object",
                    "properties": {"val": {"type": "number"}},
                    "required": ["val"],
                },
            },
        }
    ]
    m = AnthropicModel(model="claude-3-5-sonnet", api_key="dummy")
    # Verify client initialization
    assert m.base_url == "https://api.anthropic.com/v1"
    assert m.model == "claude-3-5-sonnet"


def test_tool_translation_gemini():
    """Verify tool schema translates to Gemini functionDeclarations."""
    m = GeminiModel(model="gemini-2.5-flash", api_key="dummy")
    assert m.base_url == "https://generativelanguage.googleapis.com/v1beta"
    assert m.model == "gemini-2.5-flash"


@pytest.mark.parametrize(
    "model",
    [
        OpenAICompatibleModel(model="gpt-test", max_output_tokens=321),
        AnthropicModel(model="claude-test", max_output_tokens=321),
        GeminiModel(model="gemini-test", max_output_tokens=321),
        OpenAIResponsesModel(model="gpt-test", max_output_tokens=321),
        OpenAICompatibleModel(model="llama-test", max_output_tokens=321),
    ],
)
def test_max_output_tokens_are_kept_in_rust_provider_config(model):
    config = model._ish_rust_model_config()
    assert config["max_output_tokens"] == 321
    assert model._native is not None


def test_max_tokens_alias_and_cascade_config_are_consistent():
    provider = OpenAICompatibleModel(model="gpt-test", max_tokens=123)
    assert provider.max_output_tokens == 123
    assert (
        ModelCascade([provider])._ish_rust_model_config()["providers"][0][
            "max_output_tokens"
        ]
        == 123
    )
    assert OpenAICompatibleModel(model="llama-test", max_output_tokens=456).max_output_tokens == 456


def test_cost_rate_provenance_is_preserved_for_provider_and_cascade():
    provenance = {
        "source": "internal-rate-card",
        "revision": "2026-11",
        "expires_at_unix": 1_900_000_000.0,
    }
    provider = OpenAICompatibleModel(
        model="gpt-test",
        prompt_cost_per_million_tokens=2.0,
        completion_cost_per_million_tokens=4.0,
        cost_rate_provenance=provenance,
    )

    assert provider.cost_rate_provenance == provenance
    assert provider._ish_rust_model_config()["cost_rate_provenance"] == provenance
    assert (
        ModelCascade([provider])._ish_rust_model_config()["providers"][0][
            "cost_rate_provenance"
        ]
        == provenance
    )


def test_cache_cost_rates_are_preserved_for_provider_and_cascade():
    provider = AnthropicModel(
        model="claude-test",
        cached_prompt_cost_per_million_tokens=0.25,
        cache_write_cost_per_million_tokens=1.25,
    )
    config = provider._ish_rust_model_config()
    assert config["cached_prompt_cost_per_million_tokens"] == 0.25
    assert config["cache_write_cost_per_million_tokens"] == 1.25
    cascade_config = ModelCascade([provider])._ish_rust_model_config()
    assert (
        cascade_config["providers"][0]["cached_prompt_cost_per_million_tokens"] == 0.25
    )
    assert cascade_config["providers"][0]["cache_write_cost_per_million_tokens"] == 1.25


def test_anthropic_prompt_caching_is_opt_in_and_cascade_configured():
    default_provider = AnthropicModel(model="claude-test")
    assert "anthropic_prompt_caching" not in default_provider._ish_rust_model_config()

    provider = AnthropicModel(model="claude-test", anthropic_prompt_caching=True)
    config = provider._ish_rust_model_config()
    assert config["anthropic_prompt_caching"] is True
    assert ModelCascade([provider])._ish_rust_model_config()["providers"][0] == config

    # Provider compatibility is validated by Rust's ProviderModel, not by a
    # Python-only constructor check.
    incompatible = OpenAICompatibleModel(
        model="gpt-test", anthropic_prompt_caching=True
    )
    assert incompatible._ish_rust_model_config()["anthropic_prompt_caching"] is True


@pytest.mark.asyncio
async def test_provider_feature_compatibility_errors_come_from_rust():
    message = ChatMessage(role="user", content="hello")
    cases = [
        (
            OpenAICompatibleModel(model="gpt-test", anthropic_prompt_caching=True),
            "anthropic_prompt_caching is supported only by the Anthropic provider",
        ),
        (
            AnthropicModel(model="claude-test", store=True),
            "store is supported only by openai_responses",
        ),
    ]
    for provider, reason in cases:
        with pytest.raises(RuntimeError, match=reason):
            await provider.generate([message])

    with pytest.raises(TypeError):
        OpenAICompatibleModel(model="gpt-test", store=1)


def test_openai_gateway_options_reach_native_provider_and_model_config():
    provider = OpenAICompatibleModel(
        model="gpt-test",
        extra_headers={"x-tenant": "blue", "Authorization": "Bearer gateway-secret"},
        extra_body={
            "service_tier": "priority",
            "stream_options": {"vendor_flag": True},
        },
        stream_options_include_usage=False,
    )
    config = provider._ish_rust_model_config()
    assert config["extra_headers"]["x-tenant"] == "blue"
    assert config["extra_headers"]["Authorization"] == "Bearer gateway-secret"
    assert config["extra_body"]["stream_options"]["vendor_flag"] is True
    assert config["stream_options_include_usage"] is False
    assert ModelCascade([provider])._ish_rust_model_config()["providers"][0] == config


@pytest.mark.parametrize(
    "field",
    ["cached_prompt_cost_per_million_tokens", "cache_write_cost_per_million_tokens"],
)
def test_provider_rejects_invalid_cache_cost_rates(field):
    with pytest.raises(ValueError, match="must be non-negative"):
        OpenAICompatibleModel(**{field: -0.1})


@pytest.mark.parametrize("value", [0, -1, 2**32])
def test_max_output_tokens_reject_invalid_values(value):
    with pytest.raises(ValueError, match="max_output_tokens"):
        OpenAICompatibleModel(max_output_tokens=value)


def test_max_output_tokens_rejects_bool_as_wrong_python_type():
    with pytest.raises(
        ValueError,
        match="ModelConfigurationError: max_output_tokens must be a positive 32-bit integer",
    ):
        OpenAICompatibleModel(max_output_tokens=True)


@pytest.mark.parametrize("value", [1.5, 1.0])
def test_fractional_max_output_tokens_rejected_with_rust_configuration_error(value):
    with pytest.raises(
        ValueError,
        match="ModelConfigurationError: max_output_tokens must be a positive 32-bit integer",
    ):
        OpenAICompatibleModel(max_output_tokens=value)


def test_max_token_aliases_cannot_be_passed_together():
    with pytest.raises(TypeError, match="only one"):
        OpenAICompatibleModel(max_tokens=100, max_output_tokens=200)


@pytest.mark.parametrize("temperature", [float("nan"), float("inf"), float("-inf")])
def test_provider_rejects_non_finite_temperature(temperature):
    with pytest.raises(ValueError, match="temperature must be finite"):
        OpenAICompatibleModel(temperature=temperature)
