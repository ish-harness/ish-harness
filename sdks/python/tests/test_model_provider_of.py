"""HostModelProvider.of serves a message-based model (ModelProvider or AsyncModelProvider); a streaming request gives it
the ModelChunks whose chunks become the run's token events."""

import pytest
from ish import Agent, AgentRequest, HostModelProvider, ModelResponse
from ish.errors import InvalidArgumentError


class Streaming:
    def __init__(self):
        self.seen = []

    def generate(self, messages, tools, chunks=None):
        self.seen.append((len(messages), tools, chunks is not None))
        if chunks:
            chunks.send("he")
            chunks.send("llo")
        return ModelResponse(content="hello")


class AsyncStreaming(Streaming):
    async def generate_async(self, messages, tools, chunks=None):
        return self.generate(messages, tools, chunks)


def _tokens(events):
    return "".join(str(event.data) for event in events if event.event_type == "token")


@pytest.mark.asyncio
async def test_of_streams_chunks_of_a_blocking_and_an_asynchronous_model():
    for model in (Streaming(), AsyncStreaming()):
        agent = Agent(request=AgentRequest(agent_name="of", model_provider=HostModelProvider.of(model, {"temperature": 0})))
        events = [event async for event in agent.stream_async("hi")]
        assert "llo" in _tokens(events)
        assert (await agent.run_async("hi")).content == "hello"
        assert [seen[2] for seen in model.seen] == [True, False]


def test_of_streams_chunks_in_a_blocking_stream():
    model = Streaming()
    agent = Agent(request=AgentRequest(agent_name="of", model_provider=HostModelProvider.of(model)))
    assert "llo" in _tokens(list(agent.stream("hi")))


def test_a_model_provider_must_be_a_host_model_provider():
    with pytest.raises(InvalidArgumentError, match="HostModelProvider"):
        Agent(request=AgentRequest(agent_name="bare", model_provider=Streaming())).run("hi")
