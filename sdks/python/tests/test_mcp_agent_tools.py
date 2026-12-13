"""McpToolSet.tools() builds its tools from Rust's mcp.transport.agent_tools descriptors: Tool objects (name,
description, schemas, text results) whose calls run the descriptor's mcp.transport.call."""
from ish import AgentRequest

import asyncio
import json
import sys
import time

import pytest
from mock_model import host_model, MockModel

from ish import Agent, McpToolSet, ModelResponse, ToolCall

SERVER = r"""import json, sys
TOOLS = [
    {"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]}},
    {"name": "nodesc", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "handle": {"type": "string"}}}},
    {"name": "emptydesc", "description": "", "inputSchema": {"type": "object"}},
    {"name": "noschema", "description": "No schema"},
    {"name": "badschema", "description": "Bad", "inputSchema": "x"},
    {"name": "structured", "description": "S", "inputSchema": {"type": "object", "properties": {}}, "outputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}}},
    {"name": "fails", "description": "F", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "slow", "description": "Slow", "inputSchema": {"type": "object", "properties": {}}},
]
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    meth = m.get("method")
    if meth == "initialize":
        r = {"result": {"protocolVersion": m["params"].get("protocolVersion", "2025-06-18"), "capabilities": {"tools": {}}, "serverInfo": {"name": "x", "version": "1"}}}
    elif meth == "tools/list":
        r = {"result": {"tools": TOOLS}}
    elif meth == "tools/call":
        p = m["params"]
        if p["name"] == "fails":
            r = {"result": {"content": [{"type": "text", "text": "boom"}], "isError": True}}
        elif p["name"] == "structured":
            r = {"result": {"content": [{"type": "text", "text": "{\"n\": 1}"}], "structuredContent": {"n": 1}}}
        elif p["name"] == "slow":
            import time; time.sleep(30); r = {"result": {"content": []}}
        else:
            r = {"result": {"content": [{"type": "text", "text": json.dumps({"tool": p["name"], "args": p.get("arguments")})}, {"type": "text", "text": "second"}]}}
    else:
        r = {"error": {"code": -32601, "message": "nope"}}
    r.update({"jsonrpc": "2.0", "id": m["id"]})
    sys.stdout.write(json.dumps(r) + "\n"); sys.stdout.flush()
"""


@pytest.fixture
def server(tmp_path):
    path = tmp_path / "mcp_server.py"
    path.write_text(SERVER)
    return [sys.executable, str(path)]


@pytest.mark.asyncio
async def test_mcp_tool_set_tools_are_tool_objects(server):
    tool_set = McpToolSet(command=server)
    tools = tool_set.tools()
    try:
        by_name = {tool.name: tool for tool in tools}
        assert list(by_name) == ["echo", "nodesc", "emptydesc", "noschema", "badschema", "structured", "fails", "slow"]
        echo = by_name["echo"]
        assert echo.description == "Echo" and echo.func.__name__ == "echo" and echo.func.__doc__ == "Echo"
        assert echo.parameters == {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]}
        assert echo.output_schema is None
        assert by_name["nodesc"].description == by_name["nodesc"].func.__doc__ == "MCP tool nodesc"
        assert by_name["emptydesc"].description == "MCP tool emptydesc"
        assert by_name["structured"].output_schema == {"type": "object", "properties": {"n": {"type": "integer"}}}
        assert echo.to_openai_tool()["function"]["parameters"] == echo.parameters

        # Text results: every text content block joined; structured content as its text; an isError result's text.
        result = json.loads((await echo(value=1, name="n", handle="h")).split("\n")[0])
        assert result == {"tool": "echo", "args": {"value": 1, "name": "n", "handle": "h"}}
        assert (await echo(value=2)).endswith("\nsecond")
        assert await by_name["structured"]() == '{"n": 1}'
        assert await by_name["fails"]() == "boom"
    finally:
        tool_set.close()
    with pytest.raises(Exception, match="Invalid MCP client handle"):
        await echo(value=1)


@pytest.mark.asyncio
async def test_an_agent_runs_loaded_mcp_tools(server):
    tool_set = McpToolSet(command=server)
    tools = tool_set.tools()
    try:
        model = MockModel([
            ModelResponse(content="", tool_calls=[ToolCall(name="echo", arguments={"value": 7})]),
            ModelResponse(content="done", tool_calls=[]),
        ])
        result = await Agent(request=AgentRequest(agent_name="mcp_agent", model_provider=host_model(model), tools=tools)).run_async("echo 7")
        assert result.content == "done" and result.tool_calls_count == 1
        tool_message = next(m for m in result.history if m.role == "tool")
        assert '"value": 7' in tool_message.content
    finally:
        tool_set.close()


@pytest.mark.asyncio
async def test_cancelling_a_loaded_mcp_tool_call_returns_at_once(server):
    tool_set = McpToolSet(command=server)
    tools = tool_set.tools()
    try:
        slow = next(tool for tool in tools if tool.name == "slow")
        started = time.monotonic()
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(slow(), 0.3)
        assert time.monotonic() - started < 5
    finally:
        tool_set.close()
