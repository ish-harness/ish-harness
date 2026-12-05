"""Test-only host model fixture. This is not part of the Python SDK API."""

from typing import Any

from ish.primitives.types import ChatMessage, ModelResponse


class MockModel:
    def __init__(self, responses=None):
        self.responses = list(responses or [])
        self.index = 0
        self.call_history = []

    def queue_response(self, response):
        self.responses.append(response)

    def _generate_sync(self, messages: list[ChatMessage], **kwargs: Any) -> ModelResponse:
        self.call_history.append(messages)
        response = (
            self.responses[self.index]
            if self.index < len(self.responses)
            else {"content": "Mock default response"}
        )
        if self.index < len(self.responses):
            self.index += 1
        if isinstance(response, dict):
            response = ModelResponse(
                content=response.get("content", ""),
                tool_calls=response.get("tool_calls", []),
                prompt_tokens=response.get("prompt_tokens", 0),
                completion_tokens=response.get("completion_tokens", 0),
                reasoning_tokens=response.get("reasoning_tokens", 0),
                cached_prompt_tokens=response.get("cached_prompt_tokens", 0),
                cache_write_tokens=response.get("cache_write_tokens", 0),
                estimated_cost_usd=response.get("estimated_cost_usd"),
                cost_rate_provenance=response.get("cost_rate_provenance"),
            )
        on_chunk = kwargs.get("on_chunk")
        if on_chunk and response.content:
            on_chunk(response.content)
        return response

    async def generate(
        self, messages: list[ChatMessage], **kwargs: Any
    ) -> ModelResponse:
        return self._generate_sync(messages, **kwargs)
