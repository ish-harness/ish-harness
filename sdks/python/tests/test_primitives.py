from __future__ import annotations
from ish import AgentRequest
from mock_model import host_model, MockModel

from typing import Optional

import pytest
from ish import (
    Agent,
    tool,
    workflow,
    PersistenceStore,
    ModelResponse,
    ToolCall,
    Tool,
)
from ish.functions import minify_json_schema


def test_json_schema_minification_is_recursive_and_preserves_nonempty_metadata():
    schema = {
        "$schema": "draft",
        "title": "Root",
        "description": "",
        "properties": {
            "nested": {
                "title": "Nested",
                "additionalProperties": False,
                "anyOf": [
                    {"type": "string", "title": "Variant"},
                    {"type": "null", "description": []},
                ],
            }
        },
        "default": {"title": "A value", "description": "kept"},
    }
    assert minify_json_schema(schema=schema) == {
        "properties": {"nested": {"anyOf": [{"type": "string"}, {"type": "null"}]}},
        "default": {"description": "kept"},
    }


@tool(parameters={'type': 'object', 'properties': {'a': {'type': 'integer'}, 'b': {'type': 'integer'}}, 'required': ['a', 'b']}, name='add_numbers', description='Add two numbers together.')
async def add_numbers(a: int, b: int) -> int:
    """Add two numbers together."""
    return a + b


def sync_factory(value: int):
    """A synchronous adapter that returns an awaitable."""

    async def resolve():
        return value * 2

    return resolve()


@tool(name='resolve_value', description='Test helper for resolve_value.')
def resolve_value(value: int) -> object:
    return sync_factory(value)


@tool(parameters={'type': 'object', 'properties': {'label': {'anyOf': [{'type': 'string'}, {'type': 'null'}], 'default': None}}}, name='optional_label', description='Test helper for optional_label.')
def optional_label(label: Optional[str] = None) -> str:
    return label or "unset"


@workflow(name='sync_format', description='Uppercase text synchronously.')
def sync_format(text: str) -> str:
    """Uppercase text synchronously."""
    return text.upper()


@pytest.mark.asyncio
async def test_tool_schema_and_execution():
    assert add_numbers.name == "add_numbers"
    assert "Add two numbers" in add_numbers.description

    schema = add_numbers.to_openai_tool()
    assert schema["type"] == "function"
    assert schema["function"]["name"] == "add_numbers"
    props = schema["function"]["parameters"]["properties"]
    assert "a" in props
    assert "b" in props
    assert props["a"]["type"] == "integer"

    # Call directly
    res = await add_numbers(a=5, b=7)
    assert res == 12


@pytest.mark.asyncio
async def test_sync_tool_returning_awaitable_is_awaited():
    assert await resolve_value(value=21) == 42


def test_optional_tool_argument_schema_allows_null():
    schema = optional_label.to_openai_tool()["function"]["parameters"]
    label = schema["properties"]["label"]
    assert label["anyOf"] == [{"type": "string"}, {"type": "null"}]


def test_tool_schema_is_inferred_from_python_signature():
    @tool(name='parameterized', description='Test helper for parameterized.')
    def parameterized(value: int, enabled: bool = False):
        return value, enabled

    assert parameterized.parameters == {
        "type": "object",
        "properties": {"value": {"type": "integer"}, "enabled": {"type": "boolean", "default": False}},
        "required": ["value"],
    }
    assert parameterized.to_openai_tool()["function"]["parameters"]["required"] == ["value"]


def test_tool_descriptor_infers_identity_but_not_execution_metadata():
    def callback(token: str) -> str:
        """A docstring that is not treated as descriptor metadata."""
        return token

    callback.unfoldable = True
    callback.unfold_strategy = "zip"
    callback.secret_inputs = ["token"]
    callback.read_only = False
    callback.mutates = True
    callback.parallel_safe = False
    descriptor = Tool(callback)

    assert descriptor.name == "callback"
    assert descriptor.description == "A docstring that is not treated as descriptor metadata."
    assert descriptor.unfoldable is False
    assert descriptor.unfold_strategy is None
    assert descriptor.secret_inputs == []
    assert descriptor.read_only is True
    assert descriptor.mutates is False
    assert descriptor.parallel_safe is None
    assert descriptor.parameters == {
        "type": "object",
        "properties": {"token": {"type": "string", "x-ish-secret-input": True}},
        "required": ["token"],
    }


def test_tool_options_do_not_mutate_the_explicit_schema():
    schema = {
        "type": "object",
        "properties": {"token": {"type": "string"}, "items": {"type": "array"}},
    }

    @tool(
        name="schema_options",
        parameters=schema,
        secret_inputs=["token"],
        unfoldable=True,
        unfold_strategy="zip",
    )
    def schema_options(token: str, items: list[str]):
        return token, items

    assert schema_options.parameters == schema
    assert "x-ish-unfoldable" not in schema_options.parameters
    assert "x-ish-unfold-strategy" not in schema_options.parameters
    assert "x-ish-secret-input" not in schema["properties"]["token"]


@pytest.mark.asyncio
async def test_sync_workflow_execution():
    assert sync_format.name == "sync_format"
    res = await sync_format(text="hello world")
    assert res == "HELLO WORLD"


@pytest.mark.asyncio
async def test_in_memory_sqlite_logger():
    """Verify PersistenceStore in memory captures agent traces and spans."""
    mem_store = PersistenceStore(path=":memory:")

    @tool(name='multiply', description='Test helper for multiply.')
    async def multiply(a: int, b: int) -> int:
        return a * b

    mock = MockModel(
        [
            ModelResponse(
                content="",
                tool_calls=[ToolCall(name="multiply", arguments={"a": 3, "b": 4})],
            ),
            ModelResponse(content="Result is 12", tool_calls=[]),
        ]
    )

    agent = Agent(request=AgentRequest(
        agent_name="calc_bot",
        model_provider=host_model(mock),
        tools=[multiply],
        persistence_handle=mem_store,
    ))

    result = await agent.run_async("3 times 4")
    assert result.content == "Result is 12"
    traces = mem_store.list_traces()
    assert len(traces) == 1
    trace_id = traces[0]["trace_id"]
    assert traces[0]["status"] == "completed"
    spans = mem_store.list_spans(trace_id)
    assert len(spans) == 4  # run root, model, tool, model
    root = next(span for span in spans if span["name"] == "calc_bot")
    assert root["parent_span_id"] is None
    assert all(span["parent_span_id"] is not None for span in spans if span is not root)
