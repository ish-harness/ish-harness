"""Plain-function tools infer their name, description and parameters schema (Rust's tool.schema_from_signature
applies the rules to the facts Python reads off the function); explicit @tool arguments win."""
from ish import AgentRequest

from typing import Literal, Optional

import pytest

from ish import Agent, ModelResponse, tool
from mock_model import host_model, host_of


def get_weather(city: str, days: int = 3, units: Literal["c", "f"] = "c", api_key: Optional[str] = None) -> str:
    """Get weather for a city."""
    return f"{city}: sunny for {days} days"


WEATHER_TOOL = {
    "type": "function",
    "function": {
        "name": "get_weather",
        "description": "Get weather for a city.",
        "parameters": {
            "type": "object",
            "properties": {
                "city": {"type": "string"},
                "days": {"type": "integer", "default": 3},
                "units": {"type": "string", "enum": ["c", "f"], "default": "c"},
                "api_key": {"anyOf": [{"type": "string"}, {"type": "null"}], "x-ish-secret-input": True},
            },
            "required": ["city"],
        },
    },
}


class _ToolRecordingModel:
    def __init__(self):
        self.tools = []

    def generate(self, messages, tools=None, chunks=None, **kwargs):
        self.tools.append(tools)
        return ModelResponse(content="done")


async def _tools_sent_to_model(tools):
    model = _ToolRecordingModel()
    agent = Agent(request=AgentRequest(model_provider=host_model(model), tools=tools))
    await agent.run_async("weather in Paris?")
    return model.tools[0]


@pytest.mark.asyncio
async def test_plain_function_tool_sends_its_inferred_schema_to_the_model():
    agent = host_of(Agent(request=AgentRequest(model_provider=host_model(_ToolRecordingModel()), tools=[get_weather])))
    assert agent._user_tool_names == {"get_weather"}
    assert await _tools_sent_to_model([get_weather]) == [WEATHER_TOOL]


@pytest.mark.asyncio
async def test_tool_call_on_a_plain_function_infers_name_description_and_schema():
    wrapped = tool(get_weather)
    assert wrapped.name == "get_weather"
    assert wrapped.description == "Get weather for a city."
    assert wrapped.parameters == WEATHER_TOOL["function"]["parameters"]
    assert await _tools_sent_to_model([wrapped]) == [WEATHER_TOOL]


@pytest.mark.asyncio
async def test_bare_tool_decorator_infers_and_explicit_arguments_win():
    @tool
    def lookup(query: str, limit: int = 5, auth_token: str = "") -> str:
        """Look something up."""
        return query

    assert lookup.name == "lookup"
    assert lookup.description == "Look something up."
    assert await _tools_sent_to_model([lookup]) == [{
        "type": "function",
        "function": {
            "name": "lookup",
            "description": "Look something up.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "default": 5},
                    "auth_token": {"type": "string", "x-ish-secret-input": True, "default": ""},
                },
                "required": ["query"],
            },
        },
    }]

    schema = {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]}

    @tool(name="search", description="Explicit.", parameters=schema)
    def explicit(query: str) -> str:
        """Ignored docstring."""
        return query

    assert (explicit.name, explicit.description, explicit.parameters) == ("search", "Explicit.", schema)


def test_function_without_docstring_falls_back_to_the_entity_description():
    def bare(x: list[float], mode: "int | None" = None):
        return x

    wrapped = tool(bare)
    assert wrapped.description == "tool: bare"
    assert wrapped.parameters == {
        "type": "object",
        "properties": {
            "x": {"type": "array", "items": {"type": "number"}},
            "mode": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
        },
        "required": ["x"],
    }
