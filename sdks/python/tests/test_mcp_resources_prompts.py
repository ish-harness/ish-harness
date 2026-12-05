import asyncio
import base64
import json

import pytest

from ish.integrations.protocols.mcp import (
    MCPPromptDefinition,
    MCPResourceDefinition,
    MCPServer,
    MCPToolSet,
    _MCPClientProtocol,
)
from ish import MCPResourceTemplateDefinition, tool


@pytest.mark.asyncio
async def test_mcp_stdio_invalid_utf8_uses_rust_parse_error():
    reader = asyncio.StreamReader()
    reader.feed_data(b"\xff\n")
    reader.feed_eof()

    class Writer:
        def __init__(self):
            self.output = bytearray()

        def write(self, data):
            self.output.extend(data)

        async def drain(self):
            return None

    writer = Writer()
    await MCPServer().run_stdio(reader=reader, writer=writer)
    assert json.loads(writer.output) == {
        "jsonrpc": "2.0",
        "error": {"code": -32700, "message": "Parse error"},
    }


@pytest.mark.asyncio
async def test_mcp_server_lists_and_reads_resource_templates():
    calls = []

    async def read_document(path: str) -> str:
        calls.append(path)
        return f"document:{path}"

    server = MCPServer(
        resource_templates=[
            MCPResourceTemplateDefinition(
                uriTemplate="docs://{path}",
                name="document",
                description="Read a document by path",
                mimeType="text/plain",
                read=read_document,
            )
        ]
    )

    listed = await server.handle_request(
        {"jsonrpc": "2.0", "id": 1, "method": "resources/templates/list"}
    )
    assert listed["result"]["resourceTemplates"] == [
        {
            "uriTemplate": "docs://{path}",
            "name": "document",
            "description": "Read a document by path",
            "mimeType": "text/plain",
        }
    ]

    read = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "docs://folder/my%20guide.md"},
        }
    )
    assert read["result"]["contents"] == [
        {"uri": "docs://folder/my%20guide.md", "text": "document:folder/my guide.md"}
    ]
    assert calls == ["folder/my guide.md"]


@pytest.mark.asyncio
async def test_mcp_server_lists_and_reads_resources():
    async def read_guide(uri: str) -> str:
        assert uri == "docs://guide"
        return "Welcome to ISH"

    server = MCPServer(
        resources=[
            MCPResourceDefinition(
                uri="docs://guide",
                name="guide",
                description="ISH user guide",
                mimeType="text/plain",
                read=read_guide,
            )
        ]
    )

    listed = await server.handle_request(
        {"jsonrpc": "2.0", "id": 1, "method": "resources/list"}
    )
    assert listed["result"]["resources"] == [
        {
            "uri": "docs://guide",
            "name": "guide",
            "description": "ISH user guide",
            "mimeType": "text/plain",
        }
    ]
    read = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "docs://guide"},
        }
    )
    assert read["result"]["contents"] == [
        {"uri": "docs://guide", "text": "Welcome to ISH"}
    ]


@pytest.mark.asyncio
async def test_mcp_server_encodes_binary_resource_contents():
    server = MCPServer(
        resources=[
            MCPResourceDefinition(
                uri="asset://logo",
                name="logo",
                mimeType="image/png",
                read=lambda _: b"\x89PNG\r\n",
            )
        ]
    )
    response = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/read",
            "params": {"uri": "asset://logo"},
        }
    )
    content = response["result"]["contents"][0]
    assert content["mimeType"] == "image/png"
    assert base64.b64decode(content["blob"]) == b"\x89PNG\r\n"


@pytest.mark.asyncio
async def test_mcp_server_rejects_malformed_callback_result_with_protocol_error():
    server = MCPServer(
        resources=[
            MCPResourceDefinition(
                uri="docs://bad",
                name="bad",
                read=lambda _: {"contents": [{"uri": "docs://bad", "text": 4}]},
            )
        ]
    )
    response = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/read",
            "params": {"uri": "docs://bad"},
        }
    )
    assert response["error"]["code"] == -32603
    assert response["error"]["message"] == "Resource read failed"


@pytest.mark.asyncio
async def test_mcp_server_validates_and_gets_prompts():
    async def build_prompt(code: str) -> list[dict]:
        return [
            {"role": "user", "content": {"type": "text", "text": f"Review: {code}"}}
        ]

    server = MCPServer(
        prompts=[
            MCPPromptDefinition(
                name="review-code",
                description="Review source code",
                arguments=[{"name": "code", "description": "Source", "required": True}],
                handler=build_prompt,
            )
        ]
    )
    listed = await server.handle_request(
        {"jsonrpc": "2.0", "id": 1, "method": "prompts/list"}
    )
    assert listed["result"]["prompts"][0]["name"] == "review-code"
    assert "handler" not in listed["result"]["prompts"][0]

    invalid = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "prompts/get",
            "params": {"name": "review-code", "arguments": {}},
        }
    )
    assert invalid["error"]["code"] == -32602

    result = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "prompts/get",
            "params": {"name": "review-code", "arguments": {"code": "x = 1"}},
        }
    )
    assert result["result"]["description"] == "Review source code"
    assert result["result"]["messages"][0]["content"]["text"] == "Review: x = 1"


@pytest.mark.asyncio
async def test_mcp_server_adds_prompt_description_to_object_callback_result():
    server = MCPServer(
        prompts=[
            MCPPromptDefinition(
                name="review",
                description="Review the supplied topic",
                arguments=[{"name": "topic", "required": True}],
                handler=lambda topic: {
                    "messages": [
                        {"role": "user", "content": {"type": "text", "text": topic}}
                    ]
                },
            )
        ]
    )
    result = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "prompts/get",
            "params": {"name": "review", "arguments": {"topic": "parity"}},
        }
    )
    assert result["result"]["description"] == "Review the supplied topic"
    assert result["result"]["messages"][0]["content"]["text"] == "parity"


@pytest.mark.asyncio
async def test_mcp_completion_dispatches_to_async_python_provider():
    received = {}

    async def complete(*, reference, argument, context):
        received.update(reference=reference, argument=argument, context=context)
        return {"completion": {"values": ["rust", "ruby"], "total": 2}}

    server = MCPServer(
        prompts=[
            MCPPromptDefinition(
                name="search",
                handler=lambda query: [],
                arguments=[{"name": "query"}],
            )
        ],
        completion_handler=complete,
    )
    response = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "completion/complete",
            "params": {
                "ref": {"type": "ref/prompt", "name": "search"},
                "argument": {"name": "query", "value": "ru"},
                "context": {"arguments": {"scope": "all"}},
            },
        }
    )
    assert response["result"]["completion"] == {"values": ["rust", "ruby"], "total": 2}
    assert received["argument"]["value"] == "ru"
    assert received["context"]["arguments"]["scope"] == "all"


@pytest.mark.asyncio
async def test_mcp_completion_rejects_bad_refs_and_callback_result():
    server = MCPServer(
        prompts=[
            MCPPromptDefinition(
                name="search", handler=lambda query: [], arguments=[{"name": "query"}]
            )
        ],
        completion_handler=lambda **_: {"completion": {"values": [1]}},
    )
    bad_ref = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "completion/complete",
            "params": {
                "ref": {"type": "ref/prompt", "name": "missing"},
                "argument": {"name": "query", "value": "x"},
            },
        }
    )
    assert bad_ref["error"]["code"] == -32602
    bad_result = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "completion/complete",
            "params": {
                "ref": {"type": "ref/prompt", "name": "search"},
                "argument": {"name": "query", "value": "x"},
            },
        }
    )
    assert bad_result["error"]["code"] == -32603
    assert bad_result["error"]["message"] == "Completion provider failed"


@pytest.mark.asyncio
async def test_mcp_server_validates_tool_schema_before_python_callback():
    calls = []

    @tool(parameters_schema={'type': 'object', 'properties': {'query': {'type': 'string'}}, 'required': ['query']}, name='lookup', description='Test helper for lookup.')
    async def lookup(query: str) -> str:
        calls.append(query)
        return f"found:{query}"

    server = MCPServer(tools=[lookup])
    invalid = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "lookup", "arguments": {}},
        }
    )
    assert invalid["error"]["code"] == -32602
    assert invalid["error"]["message"].startswith("Invalid tool arguments:")
    assert calls == []

    valid = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "lookup", "arguments": {"query": "rust"}},
        }
    )
    assert valid["result"]["content"] == [{"type": "text", "text": "found:rust"}]
    assert calls == ["rust"]


@pytest.mark.asyncio
async def test_mcp_server_validates_structured_tool_output_in_rust():
    schema = {
        "type": "object",
        "properties": {"count": {"type": "integer"}},
        "required": ["count"],
    }

    @tool(output_schema=schema, name='count_items', description='Test helper for count_items.')
    async def count_items() -> dict:
        return {"count": 2}

    server = MCPServer(tools=[count_items])
    listed = await server.handle_request(
        {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
    )
    assert listed["result"]["tools"][0]["outputSchema"] == schema

    valid = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "count_items", "arguments": {}},
        }
    )
    assert valid["result"]["structuredContent"] == {"count": 2}
    assert valid["result"].get("isError") is not True

    count_items.func = lambda: {"count": "two"}
    invalid = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "count_items", "arguments": {}},
        }
    )
    assert invalid["result"]["isError"] is True
    assert "failed validation" in invalid["result"]["content"][0]["text"]
    assert "properties" not in str(invalid)


@pytest.mark.asyncio
async def test_mcp_capabilities_are_advertised_only_for_registered_features():
    server = MCPServer(
        resources=[
            MCPResourceDefinition(uri="docs://guide", name="guide", read=lambda _: "x")
        ],
        prompts=[MCPPromptDefinition(name="hello", handler=lambda: [])],
    )
    response = await server.handle_request(
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}
    )
    capabilities = response["result"]["capabilities"]
    assert "resources" in capabilities
    assert "prompts" in capabilities
    assert "tools" in capabilities

    modern_read = await server.handle_request(
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {
                "uri": "docs://guide",
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        }
    )
    modern_result = modern_read["result"]
    assert modern_result["ttlMs"] == 0
    assert modern_result["cacheScope"] == "private"
    assert modern_result["resultType"] == "complete"


@pytest.mark.asyncio
async def test_mcp_client_uses_rust_catalog_normalization_for_resources_and_prompts():
    class CatalogClient(_MCPClientProtocol):
        async def _send_request(self, method, params):
            if method == "resources/list":
                return {"resources": [{"uri": "docs://guide"}]}
            if method == "prompts/list":
                return {"prompts": [{"name": "review"}]}
            if method == "resources/read":
                return {"contents": [{"uri": params["uri"], "text": "guide"}]}
            return {"messages": []}

        async def _send_notification(self, method, params):
            return None

    client = CatalogClient()
    assert await client.list_resources() == [{"uri": "docs://guide"}]
    assert await client.list_prompts() == [{"name": "review"}]
    assert (await client.read_resource("docs://guide"))["contents"][0][
        "text"
    ] == "guide"
    assert await client.get_prompt("review") == {"messages": []}
    await client.close()
    await client.close()
    with pytest.raises(RuntimeError, match="MCP transport client is closed"):
        await client.list_tools()


@pytest.mark.asyncio
async def test_mcp_client_exposes_generic_request_and_notification():
    notifications = []

    class GenericClient(_MCPClientProtocol):
        async def _send_request(self, method, params):
            return {"method": method, "params": params}

        async def _send_notification(self, method, params):
            notifications.append({"method": method, "params": params})

    client = GenericClient()
    assert await client.request("resources/read", {"uri": "docs://guide"}) == {
        "method": "resources/read",
        "params": {"uri": "docs://guide"},
    }
    assert await client.request("ping") == {"method": "ping", "params": {}}
    await client.notify("notifications/initialized")
    await client.notify("notifications/progress", {"token": "step-1"})
    assert notifications == [
        {"method": "notifications/initialized", "params": {}},
        {"method": "notifications/progress", "params": {"token": "step-1"}},
    ]
    await client.close()
    with pytest.raises(RuntimeError, match="MCP transport client is closed"):
        await client.request("ping")


@pytest.mark.asyncio
async def test_mcp_client_follows_catalog_cursors_for_all_list_methods():
    class PagedClient(_MCPClientProtocol):
        async def _send_request(self, method, params):
            cursor = params.get("cursor")
            if method == "tools/list":
                if cursor is None:
                    return {"tools": [{"name": "a"}], "nextCursor": "page-2"}
                return {"tools": [{"name": "b"}]}
            if method == "resources/list":
                return {
                    "resources": [{"uri": cursor or "docs://a"}],
                    **({"nextCursor": "page-2"} if cursor is None else {}),
                }
            if method == "prompts/list":
                return {
                    "prompts": [{"name": cursor or "first"}],
                    **({"nextCursor": "page-2"} if cursor is None else {}),
                }
            raise AssertionError(method)

        async def _send_notification(self, method, params):
            return None

    client = PagedClient()
    assert [tool.name for tool in await client.list_tools()] == ["a", "b"]
    assert await client.list_resources() == [{"uri": "docs://a"}, {"uri": "page-2"}]
    assert await client.list_prompts() == [{"name": "first"}, {"name": "page-2"}]


@pytest.mark.asyncio
async def test_mcp_client_rejects_repeated_catalog_cursor():
    class RepeatingClient(_MCPClientProtocol):
        async def _send_request(self, method, params):
            return {"tools": [], "nextCursor": "same"}

        async def _send_notification(self, method, params):
            return None

    with pytest.raises(RuntimeError, match="repeated pagination cursor"):
        await RepeatingClient().list_tools()


@pytest.mark.asyncio
async def test_mcp_client_caps_catalog_pages_from_nonconverging_server():
    class NonConvergingClient(_MCPClientProtocol):
        async def _send_request(self, method, params):
            page = int(params.get("cursor", "0")) + 1
            return {"tools": [], "nextCursor": str(page)}

        async def _send_notification(self, method, params):
            return None

    with pytest.raises(RuntimeError, match="64-page limit"):
        await NonConvergingClient().list_tools()


@pytest.mark.asyncio
async def test_loaded_mcp_tool_set_owns_and_closes_transport():
    class Client:
        closed = False

        async def close(self):
            self.closed = True

    client = Client()
    tools = MCPToolSet([], client)
    async with tools as loaded:
        assert loaded is tools
        assert not client.closed
    assert client.closed
