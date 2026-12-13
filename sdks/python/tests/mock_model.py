"""Test-only host model fixture. This is not part of the Python SDK API."""

import functools
from typing import Any

from ish.primitives.types import ChatMessage, ModelResponse


class MockModel:
    def __init__(self, responses=None):
        self.responses = list(responses or [])
        self.index = 0
        self.call_history = []

    def queue_response(self, response):
        self.responses.append(response)

    def generate(self, messages: list[ChatMessage], tools=None, chunks=None, **kwargs: Any) -> ModelResponse:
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
        if chunks and response.content:
            chunks.send(response.content)
        return response

    async def generate_async(self, messages: list[ChatMessage], tools=None, chunks=None) -> ModelResponse:
        return self.generate(messages, tools, chunks)


def with_request(agent: Any, **fields: Any) -> Any:
    """`agent` with `fields` over its request (an Agent call takes only its prompt; per-run fields are the request's)."""
    from ish import Agent, AgentRequest

    if not isinstance(agent, Agent):  # a host agent (host_of) takes them per call
        return _Bound(agent, fields)
    return Agent(agent._client, AgentRequest({**agent._request, **fields}))


def host_of(agent: Any) -> Any:
    """The host agent an Agent's request describes (the Python host implementation the run uses), for the tests of its
    internals."""
    host, _prompt, run = agent._request._host()
    return _Bound(host, run) if run else host


class _Bound:
    """A host agent whose run forms take the request's per-run fields."""

    def __init__(self, host: Any, run: dict) -> None:
        self._host, self._run = host, run

    def __getattr__(self, name: str) -> Any:
        value = getattr(self._host, name)
        forms = ("run", "stream")
        return functools.partial(value, **self._run) if name.startswith(forms) and callable(value) else value


def host_model(model: Any) -> Any:
    """A test model as the HostModelProvider a run takes: a HostModelProvider as it is, a message-based model wrapped
    (kept as `test_model`)."""
    from ish import HostModelProvider

    if model is None or isinstance(model, HostModelProvider):
        return model
    provider = HostModelProvider.of(model)
    provider.test_model = model  # the wrapped test model, for assertions on what it was shown
    return provider
