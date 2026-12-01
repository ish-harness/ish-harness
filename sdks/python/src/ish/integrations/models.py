import asyncio, json
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Optional, Protocol, Union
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


class MockModel:
    __init__ = lambda self, responses=None: (
        (
            setattr(self, "responses", list(responses or [])),
            setattr(self, "index", 0),
            setattr(self, "call_history", []),
        ),
        None,
    )[-1]
    queue_response = lambda self, response: (self.responses.append(response), None)[-1]

    def _generate_sync(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        self.call_history.append(messages)
        r = (
            self.responses[self.index]
            if self.index < len(self.responses)
            else {"content": "Mock default response"}
        )
        self.index += self.index < len(self.responses)
        r = (
            ModelResponse(
                content=r.get("content", ""),
                tool_calls=r.get("tool_calls", []),
                prompt_tokens=r.get("prompt_tokens", 0),
                completion_tokens=r.get("completion_tokens", 0),
                reasoning_tokens=r.get("reasoning_tokens", 0),
                cached_prompt_tokens=r.get("cached_prompt_tokens", 0),
                cache_write_tokens=r.get("cache_write_tokens", 0),
                estimated_cost_usd=r.get("estimated_cost_usd"),
                cost_rate_provenance=r.get("cost_rate_provenance"),
            )
            if isinstance(r, dict)
            else r
        )
        ((on_chunk := kwargs.get("on_chunk")) and r.content) and on_chunk(r.content)
        return r

    async def generate(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        return self._generate_sync(messages, **kwargs)


class OpenAICompatibleModel:
    rust_provider = "openai_chat"
    def __init__(
        self, model=None, base_url=None, api_key=None, temperature=None, timeout=120.0,
        retry_attempts=3, prompt_cost_per_million_tokens=None,
        completion_cost_per_million_tokens=None, cost_rate_provenance=None,
        max_output_tokens=None, cached_prompt_cost_per_million_tokens=None,
        cache_write_cost_per_million_tokens=None, extra_headers=None, extra_body=None,
        stream_options_include_usage=None, anthropic_prompt_caching=False,
        reasoning_effort=None, store=False, **kwargs,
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
        self._native = _ish_core.NativeProviderModel(
            self.rust_provider, self.model, self.base_url, self.api_key, temperature,
            timeout, retry_attempts, prompt_cost_per_million_tokens,
            completion_cost_per_million_tokens, max_output_tokens,
            encode(cost_rate_provenance), cached_prompt_cost_per_million_tokens,
            cache_write_cost_per_million_tokens, encode(extra_headers), encode(extra_body),
            stream_options_include_usage, self.anthropic_prompt_caching,
            reasoning_effort, store,
        )
    _ish_rust_model_config = lambda self: {
        "provider": self.rust_provider,
        "model": self.model,
        "base_url": self.base_url,
        "api_key": self.api_key,
        **({"temperature": self.temperature} if self.temperature is not None else {}),
        "timeout": self.timeout,
        "retry_attempts": self.retry_attempts,
        "prompt_cost_per_million_tokens": self.prompt_cost_per_million_tokens,
        "completion_cost_per_million_tokens": self.completion_cost_per_million_tokens,
        "cached_prompt_cost_per_million_tokens": self.cached_prompt_cost_per_million_tokens,
        "cache_write_cost_per_million_tokens": self.cache_write_cost_per_million_tokens,
        "cost_rate_provenance": self.cost_rate_provenance,
        "max_output_tokens": self.max_output_tokens,
        "extra_headers": self.extra_headers,
        "extra_body": self.extra_body,
        "stream_options_include_usage": self.stream_options_include_usage,
        "anthropic_prompt_caching": self.anthropic_prompt_caching,
        "reasoning_effort": self.reasoning_effort,
        "store": self.store,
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
        ((on_chunk := kwargs.get("on_chunk")) and res.content) and on_chunk(res.content)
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


class LocalModel(OpenAICompatibleModel):
    def __init__(
        self,
        model: str = "llama3.2",
        endpoint: str = "http://localhost:11434/v1",
        temperature: Optional[float] = None,
        max_tokens: Optional[int] = None,
        timeout: float = 30.0,
        **kwargs: Any,
    ):
        (
            max_tokens := kwargs.pop("max_output_tokens", None)
        ) if max_tokens is None else "max_output_tokens" in kwargs and (
            _ for _ in ()
        ).throw(TypeError("Specify only one of max_output_tokens or max_tokens"))
        self.max_tokens = self.max_output_tokens = max_tokens
        super().__init__(
            model,
            endpoint,
            "",
            temperature,
            timeout,
            max_output_tokens=max_tokens,
            **kwargs,
        )


class ReplayModel:
    __init__ = lambda self, recorder=None, fixtures=None: (
        (
            setattr(self, "recorder", recorder),
            setattr(self, "recorded", []),
            setattr(self, "_fixtures", []),
            setattr(self, "_cursor", 0),
        ),
        [
            self._fixtures.append(
                item
                if isinstance(item, ModelResponse)
                else ModelResponse(
                    content=item.get("content", ""),
                    tool_calls=item.get("tool_calls", []),
                    model=item.get("model", "replay"),
                    prompt_tokens=item.get("prompt_tokens", 0),
                    completion_tokens=item.get("completion_tokens", 0),
                )
            )
            for item in fixtures or []
        ],
        None,
    )[-1]
    queue_response = lambda self, response: (self._fixtures.append(response), None)[-1]

    async def generate(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        on_chunk = kwargs.get("on_chunk")
        if self.recorder:
            res = self.recorder.generate(messages, **kwargs)
            resp = await res if asyncio.iscoroutine(res) else res
            self.recorded.append(resp)
            return resp
        if self._cursor < len(self._fixtures):
            resp = self._fixtures[self._cursor]
            self._cursor += 1
            if on_chunk and resp.content:
                res = on_chunk(resp.content)
                if asyncio.iscoroutine(res):
                    await res
            return resp
        return ModelResponse(
            content="[ReplayModel: End of fixture stream reached]",
            tool_calls=[],
            model="replay",
        )

    save_fixtures = lambda self, path: (
        (target := Path(path)),
        target.parent.mkdir(parents=True, exist_ok=True),
        target.write_text(
            json.dumps(
                [r.model_dump() for r in self.recorded or self._fixtures],
                indent=2,
                default=str,
            ),
            encoding="utf-8",
        ),
        None,
    )[-1]

    @classmethod
    def load_fixtures(cls, path: Union[str, Path]) -> "ReplayModel":
        return cls(fixtures=json.loads(Path(path).read_text(encoding="utf-8")))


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
        lower = model.lower()
        if lower in ("mock", "replay", "test"):
            return MockModel()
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
