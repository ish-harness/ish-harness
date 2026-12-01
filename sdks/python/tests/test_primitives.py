from __future__ import annotations

from typing import Optional

import pytest
from ish import (
    Agent,
    tool,
    workflow,
    InMemoryPersistence,
    MockModel,
    ModelResponse,
    ToolCall,
)
from ish.primitives.base import minify_json_schema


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
    assert minify_json_schema(schema) == {
        "properties": {"nested": {"anyOf": [{"type": "string"}, {"type": "null"}]}},
        "default": {"description": "kept"},
    }


@tool
async def add_numbers(a: int, b: int) -> int:
    """Add two numbers together."""
    return a + b


def sync_factory(value: int):
    """A synchronous adapter that returns an awaitable."""

    async def resolve():
        return value * 2

    return resolve()


@tool
def resolve_value(value: int) -> object:
    return sync_factory(value)


@tool
def optional_label(label: Optional[str] = None) -> str:
    return label or "unset"


@workflow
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


@pytest.mark.asyncio
async def test_sync_workflow_execution():
    assert sync_format.name == "sync_format"
    res = await sync_format(text="hello world")
    assert res == "HELLO WORLD"


@pytest.mark.asyncio
async def test_in_memory_persistence():
    """Verify non-SQLite InMemoryPersistence runs agent loops and captures traces/spans."""
    mem_store = InMemoryPersistence()

    @tool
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

    agent = Agent(
        name="calc_bot",
        model=mock,
        tools=[multiply],
        persistence=mem_store,
    )

    result = await agent.run("3 times 4")
    assert result.content == "Result is 12"
    assert len(mem_store.traces) == 1
    assert len(mem_store.spans) == 1
    trace_id = list(mem_store.traces.keys())[0]
    assert mem_store.traces[trace_id]["status"] == "completed"
    spans = mem_store.spans[trace_id]
    assert len(spans) == 4  # run root, model, tool, model
    root = next(span for span in spans if span["entity_name"] == "calc_bot")
    assert root["parent_span_id"] is None
    assert all(span["parent_span_id"] is not None for span in spans if span is not root)
