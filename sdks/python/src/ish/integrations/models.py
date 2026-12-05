import json
from dataclasses import dataclass
from typing import Any, Callable, Optional, Protocol
from ish import _ish_core
from ish.primitives.types import ChatMessage, ModelResponse


class ModelProvider(Protocol):
    async def generate(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse: ...


@dataclass
class HostModelRequest:
    """The shared Rust-prepared request for a host-defined model provider."""

    messages: list[ChatMessage]
    tools: list[dict[str, Any]]
    output_schema: Optional[dict[str, Any]]
    options: dict[str, Any]


class HostModelProvider:
    """Opt into the cross-SDK host-model request contract.

    Existing ModelProvider implementations keep receiving messages and keyword
    arguments. This adapter receives the complete Rust-built request, including
    tool schemas, structured-output schema, and caller-supplied model options.
    """

    __ish_host_model_provider__ = True

    def __init__(
        self,
        generate: Callable[[HostModelRequest], Any],
        options: Optional[dict[str, Any]] = None,
    ):
        if not callable(generate):
            raise TypeError("generate must be callable")
        self._generate = generate
        self.options = dict(options or {})

    def generate(self, request: HostModelRequest) -> Any:
        return self._generate(request)


class _RustDefaultModel:
    """Defer the default provider, model name, and credentials to Rust."""

    _ish_rust_model_config = lambda self: {}

    def _generate_sync(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        raise RuntimeError(
            "The Rust default model must be executed by the native runner"
        )

    async def generate(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        return self._generate_sync(messages, **kwargs)


class OpenAICompatibleModel:
    rust_provider = "openai_chat"
    def __init__(
        self, model=None, base_url=None, api_key=None, temperature=None, timeout=None,
        retry_attempts=None, prompt_cost_per_million_tokens=None,
        completion_cost_per_million_tokens=None, cost_rate_provenance=None,
        max_output_tokens=None, cached_prompt_cost_per_million_tokens=None,
        cache_write_cost_per_million_tokens=None, extra_headers=None, extra_body=None,
        stream_options_include_usage=None, anthropic_prompt_caching=None,
        reasoning_effort=None, store=None, **kwargs,
    ):
        legacy_max_tokens = kwargs.pop("max_tokens", None)
        normalized = json.loads(_ish_core.ish_invoke_json_py(
            "model.provider.normalize", json.dumps({
                "provider": self.rust_provider, "model": model, "base_url": base_url,
                "api_key": api_key, "max_output_tokens": max_output_tokens,
                "max_tokens": legacy_max_tokens,
                "retry_attempts": retry_attempts,
                "prompt_cost_per_million_tokens": prompt_cost_per_million_tokens,
                "completion_cost_per_million_tokens": completion_cost_per_million_tokens,
                "cached_prompt_cost_per_million_tokens": cached_prompt_cost_per_million_tokens,
                "cache_write_cost_per_million_tokens": cache_write_cost_per_million_tokens,
            }, allow_nan=False)
        ))
        if not normalized.get("ok"):
            error = normalized.get("error", "Model configuration is invalid")
            if error.startswith("TypeError:"):
                raise TypeError(error.removeprefix("TypeError:").strip())
            raise ValueError(error)
        config = normalized["data"]
        max_output_tokens = config.get("max_output_tokens")
        self.model, self.base_url, self.api_key = config["model"], config["base_url"], config["api_key"]
        self.temperature, self.timeout, self.retry_attempts = temperature, timeout, retry_attempts
        self.prompt_cost_per_million_tokens = prompt_cost_per_million_tokens
        self.completion_cost_per_million_tokens = completion_cost_per_million_tokens
        self.cached_prompt_cost_per_million_tokens = cached_prompt_cost_per_million_tokens
        self.cache_write_cost_per_million_tokens = cache_write_cost_per_million_tokens
        self.cost_rate_provenance = cost_rate_provenance
        self.max_output_tokens = max_output_tokens
        self.extra_headers, self.extra_body = extra_headers, extra_body
        self.stream_options_include_usage = stream_options_include_usage
        self.anthropic_prompt_caching = anthropic_prompt_caching
        self.reasoning_effort, self.store = reasoning_effort, store
        encode = lambda value: json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False) if value is not None else None
        native_options = {
            "prompt_cost_per_million_tokens": prompt_cost_per_million_tokens,
            "completion_cost_per_million_tokens": completion_cost_per_million_tokens,
            "max_output_tokens": max_output_tokens,
            "cost_rate_provenance_json": encode(cost_rate_provenance),
            "cached_prompt_cost_per_million_tokens": cached_prompt_cost_per_million_tokens,
            "cache_write_cost_per_million_tokens": cache_write_cost_per_million_tokens,
            "extra_headers_json": encode(extra_headers),
            "extra_body_json": encode(extra_body),
            "stream_options_include_usage": stream_options_include_usage,
            "reasoning_effort": reasoning_effort,
        }
        for key, value in (
            ("timeout", timeout),
            ("retry_attempts", retry_attempts),
            ("anthropic_prompt_caching", anthropic_prompt_caching),
            ("store", store),
        ):
            if value is not None:
                native_options[key] = value
        self._native = _ish_core.NativeProviderModel(
            self.rust_provider, self.model, self.base_url, self.api_key,
            temperature, **native_options,
        )
    _ish_rust_model_config = lambda self: {
        "provider": self.rust_provider,
        "model": self.model,
        "base_url": self.base_url,
        "api_key": self.api_key,
        **({"temperature": self.temperature} if self.temperature is not None else {}),
        **({"timeout": self.timeout} if self.timeout is not None else {}),
        **({"retry_attempts": self.retry_attempts} if self.retry_attempts is not None else {}),
        "prompt_cost_per_million_tokens": self.prompt_cost_per_million_tokens,
        "completion_cost_per_million_tokens": self.completion_cost_per_million_tokens,
        "cached_prompt_cost_per_million_tokens": self.cached_prompt_cost_per_million_tokens,
        "cache_write_cost_per_million_tokens": self.cache_write_cost_per_million_tokens,
        "cost_rate_provenance": self.cost_rate_provenance,
        "max_output_tokens": self.max_output_tokens,
        "extra_headers": self.extra_headers,
        "extra_body": self.extra_body,
        "stream_options_include_usage": self.stream_options_include_usage,
        **({"anthropic_prompt_caching": self.anthropic_prompt_caching} if self.anthropic_prompt_caching is not None else {}),
        "reasoning_effort": self.reasoning_effort,
        **({"store": self.store} if self.store is not None else {}),
    }

    async def aclose(self) -> None:
        return None

    queue_response = lambda self, response: None

    async def generate(
        self,
        messages: list[ChatMessage],
        tools: Optional[list[Any]] = None,
        **kwargs: Any,
    ) -> ModelResponse:
        nt = [
            i.to_openai_tool() if hasattr(i, "to_openai_tool") else i
            for i in tools or []
            if isinstance(i, dict) or hasattr(i, "to_openai_tool")
        ]
        raw = json.loads(
            await self._native.generate_json(
                json.dumps([m.model_dump() for m in messages], default=str),
                json.dumps(nt, default=str),
            )
        )
        res = ModelResponse(
            content=raw.get("content"),
            tool_calls=raw.get("tool_calls", []),
            prompt_tokens=raw.get("prompt_tokens", 0),
            cached_prompt_tokens=raw.get("cached_prompt_tokens", 0),
            cache_write_tokens=raw.get("cache_write_tokens", 0),
            completion_tokens=raw.get("completion_tokens", 0),
            reasoning_tokens=raw.get("reasoning_tokens", 0),
            model=raw.get("model") or self.model,
            provider=raw.get("provider") or self.rust_provider,
            estimated_cost_usd=raw.get("estimated_cost_usd"),
            cost_rate_provenance=raw.get("cost_rate_provenance"),
        )
        return res


class AnthropicModel(OpenAICompatibleModel):
    rust_provider = "anthropic"

    def __init__(
        self,
        model: Optional[str] = None,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        **kwargs: Any,
    ):
        super().__init__(
            model, base_url, api_key, **kwargs
        )


class GeminiModel(OpenAICompatibleModel):
    rust_provider = "gemini"

    def __init__(
        self,
        model: Optional[str] = None,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        **kwargs: Any,
    ):
        super().__init__(
            model, base_url, api_key, **kwargs
        )


class OpenAIResponsesModel(OpenAICompatibleModel):
    rust_provider = "openai_responses"


class ModelCascade:
    def __init__(self, providers):
        configs = [provider._ish_rust_model_config() for provider in providers]
        if any(config is None for config in configs):
            raise TypeError("ModelCascade members must be Rust-backed provider models")
        normalized = json.loads(_ish_core.ish_invoke_json_py(
            "model.cascade.normalize", json.dumps({"providers": configs})
        ))
        if not normalized.get("ok"):
            raise ValueError(normalized.get("error", "ModelCascade normalization failed"))
        # Preserve the SDK objects and read their current DTOs when the runner
        # is built. Provider options remain mutable after cascade construction.
        self.providers = list(providers)
        self.model_name = "cascade"

    def _ish_rust_model_config(self):
        configs = [provider._ish_rust_model_config() for provider in self.providers]
        normalized = json.loads(_ish_core.ish_invoke_json_py(
            "model.cascade.normalize", json.dumps({"providers": configs})
        ))
        if not normalized.get("ok"):
            raise ValueError(normalized.get("error", "ModelCascade normalization failed"))
        return {"providers": normalized["data"]["providers"]}


def resolve_model(model: Any, **kwargs: Any) -> Any:
    if model is None:
        return _RustDefaultModel()
    if isinstance(model, str):
        provider = _ish_core.resolve_model_provider_py(
            model,
            kwargs.get("base_url"),
            kwargs.pop("provider", None),
        )
        adapter = {
            "openai_chat": OpenAICompatibleModel,
            "openai_responses": OpenAIResponsesModel,
            "anthropic": AnthropicModel,
            "gemini": GeminiModel,
        }[provider]
        return adapter(model=model, **kwargs)
    return model
