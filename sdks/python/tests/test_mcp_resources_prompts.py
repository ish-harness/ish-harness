import asyncio
import base64
import io
import json

import pytest

import sys
from pathlib import Path

from ish import CancellationToken, McpClient, McpServer, McpToolSet


def rpc(id, method, **params):
    message = {"jsonrpc": "2.0", "id": id, "method": method}
    if params:
        message["params"] = params
    return message


@pytest.mark.asyncio
async def test_mcp_stdio_framing_is_rust_owned():
    server = McpServer()
    server.add_tool({"name": "echo", "inputSchema": {"type": "object"}}, lambda args: args["text"])
    output = io.BytesIO()
    lines = [
        json.dumps(rpc(1, "tools/call", name="echo", arguments={"text": "hi"})) + "\r\n",
        "\n", "   \n", "\xff\n", "not json\n",
        json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n",
    ]
    data = "".join(lines).encode("latin-1")
    handled = await server.serve_stdio_async(io.BytesIO(data), output)
    answers = [json.loads(line) for line in output.getvalue().decode().splitlines()]
    assert handled == 4
    assert answers[0]["result"]["content"][0]["text"] == "hi"
    assert answers[1:] == [
        {"jsonrpc": "2.0", "error": {"code": -32700, "message": "Parse error"}},
        {"jsonrpc": "2.0", "error": {"code": -32700, "message": "Parse error"}},
    ]


@pytest.mark.asyncio
async def test_mcp_stdio_async_streams_and_cancellation():
    reader = asyncio.StreamReader()
    reader.feed_data(json.dumps(rpc(1, "ping")).encode() + b"\n")
    reader.feed_eof()

    class Writer:
        def __init__(self):
            self.output = bytearray()

        def write(self, data):
            self.output.extend(data)

        async def drain(self):
            return None

    writer = Writer()
    assert await McpServer().serve_stdio_async(reader, writer) == 1
    assert json.loads(writer.output)["result"] == {}

    token = CancellationToken()
    token.cancel()
    with pytest.raises(Exception, match="cancel"):
        await McpServer().serve_stdio_async(io.BytesIO(b""), io.BytesIO(), cancellation=token)


@pytest.mark.asyncio
async def test_mcp_server_first_tool_name_wins():
    server = McpServer()
    server.add_tool({"name": "dup", "description": "first"}, lambda args: "first")
    server.add_tool({"name": "dup", "description": "second"}, lambda args: "second")
    listed = await server.handle_request_async(rpc(1, "tools/list"))
    assert [tool["description"] for tool in listed["result"]["tools"]] == ["first"]
    called = await server.handle_request_async(rpc(2, "tools/call", name="dup", arguments={}))
    assert called["result"]["content"][0]["text"] == "first"


@pytest.mark.asyncio
async def test_mcp_server_tool_failure_is_a_tool_error():
    def boom(args):
        raise RuntimeError("fixture failed")

    server = McpServer()
    server.add_tool({"name": "boom"}, boom)
    called = await server.handle_request_async(rpc(1, "tools/call", name="boom", arguments={}))
    assert called["result"]["isError"] is True
    assert called["result"]["content"][0]["text"] == "Error executing tool: fixture failed"


@pytest.mark.asyncio
async def test_mcp_server_lists_and_reads_resource_templates():
    calls = []

    async def read_document(args):
        calls.append(args["path"])
        return f"document:{args['path']}"

    server = McpServer()
    server.add_template({"uriTemplate": "docs://{path}", "name": "document", "description": "Read a document by path", "mimeType": "text/plain"}, read_document)
    listed = await server.handle_request_async(rpc(1, "resources/templates/list"))
    assert listed["result"]["resourceTemplates"] == [
        {"uriTemplate": "docs://{path}", "name": "document", "description": "Read a document by path", "mimeType": "text/plain"}
    ]
    read = await server.handle_request_async(rpc(2, "resources/read", uri="docs://folder/my%20guide.md"))
    assert read["result"]["contents"] == [{"uri": "docs://folder/my%20guide.md", "text": "document:folder/my guide.md"}]
    assert calls == ["folder/my guide.md"]


@pytest.mark.asyncio
async def test_mcp_server_lists_and_reads_resources():
    async def read_guide(args):
        assert args == {"uri": "docs://guide"}
        return "Welcome to ISH"

    server = McpServer()
    server.add_resource({"uri": "docs://guide", "name": "guide", "description": "ISH user guide", "mimeType": "text/plain"}, read_guide)
    listed = await server.handle_request_async(rpc(1, "resources/list"))
    assert listed["result"]["resources"] == [{"uri": "docs://guide", "name": "guide", "description": "ISH user guide", "mimeType": "text/plain"}]
    read = await server.handle_request_async(rpc(2, "resources/read", uri="docs://guide"))
    assert read["result"]["contents"] == [{"uri": "docs://guide", "text": "Welcome to ISH"}]


@pytest.mark.asyncio
async def test_mcp_server_encodes_binary_resource_contents():
    server = McpServer()
    server.add_resource({"uri": "asset://logo", "name": "logo", "mimeType": "image/png"}, lambda _: b"\x89PNG\r\n")
    response = await server.handle_request_async(rpc(1, "resources/read", uri="asset://logo"))
    content = response["result"]["contents"][0]
    assert content["mimeType"] == "image/png"
    assert base64.b64decode(content["blob"]) == b"\x89PNG\r\n"
    assert McpServer.binary_content(b"\x01", "a/b") == {"base64": "AQ==", "mime_type": "a/b"}


@pytest.mark.asyncio
async def test_mcp_server_rejects_malformed_callback_result_with_protocol_error():
    server = McpServer()
    server.add_resource({"uri": "docs://bad", "name": "bad"}, lambda _: {"contents": [{"uri": "docs://bad", "text": 4}]})
    response = await server.handle_request_async(rpc(1, "resources/read", uri="docs://bad"))
    assert response["error"]["code"] == -32603
    assert response["error"]["message"] == "Resource read failed"


@pytest.mark.asyncio
async def test_mcp_server_validates_and_gets_prompts():
    async def build_prompt(args):
        return [{"role": "user", "content": {"type": "text", "text": f"Review: {args['code']}"}}]

    server = McpServer()
    server.add_prompt({"name": "review-code", "description": "Review source code", "arguments": [{"name": "code", "description": "Source", "required": True}]}, build_prompt)
    listed = await server.handle_request_async(rpc(1, "prompts/list"))
    assert listed["result"]["prompts"][0]["name"] == "review-code"
    invalid = await server.handle_request_async(rpc(2, "prompts/get", name="review-code", arguments={}))
    assert invalid["error"]["code"] == -32602
    result = await server.handle_request_async(rpc(3, "prompts/get", name="review-code", arguments={"code": "x = 1"}))
    assert result["result"]["description"] == "Review source code"
    assert result["result"]["messages"][0]["content"]["text"] == "Review: x = 1"


@pytest.mark.asyncio
async def test_mcp_completion_dispatches_to_async_provider():
    received = {}

    async def complete(args):
        received.update(args)
        return {"completion": {"values": ["rust", "ruby"], "total": 2}}

    server = McpServer()
    server.add_prompt({"name": "search", "arguments": [{"name": "query"}]}, lambda args: [])
    server.set_completion(complete)
    response = await server.handle_request_async(rpc(1, "completion/complete", ref={"type": "ref/prompt", "name": "search"},
                                                argument={"name": "query", "value": "ru"}, context={"arguments": {"scope": "all"}}))
    assert response["result"]["completion"] == {"values": ["rust", "ruby"], "total": 2}
    assert received["argument"]["value"] == "ru"
    assert received["context"]["arguments"]["scope"] == "all"


@pytest.mark.asyncio
async def test_mcp_completion_rejects_bad_refs_and_callback_result():
    server = McpServer()
    server.add_prompt({"name": "search", "arguments": [{"name": "query"}]}, lambda args: [])
    server.set_completion(lambda args: {"completion": {"values": [1]}})
    bad_ref = await server.handle_request_async(rpc(1, "completion/complete", ref={"type": "ref/prompt", "name": "missing"}, argument={"name": "query", "value": "x"}))
    assert bad_ref["error"]["code"] == -32602
    bad_result = await server.handle_request_async(rpc(2, "completion/complete", ref={"type": "ref/prompt", "name": "search"}, argument={"name": "query", "value": "x"}))
    assert bad_result["error"]["code"] == -32603
    assert bad_result["error"]["message"] == "Completion provider failed"


@pytest.mark.asyncio
async def test_mcp_server_validates_tool_schema_and_structured_output_in_rust():
    calls = []
    server = McpServer()
    server.add_tool({"name": "lookup", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}},
                    lambda args: calls.append(args["query"]) or f"found:{args['query']}")
    invalid = await server.handle_request_async(rpc(1, "tools/call", name="lookup", arguments={}))
    assert calls == [] and (invalid.get("error") or invalid["result"]["isError"])
    count = {"value": 2}
    server.add_tool({"name": "count_items", "inputSchema": {"type": "object"},
                     "outputSchema": {"type": "object", "properties": {"count": {"type": "integer"}}, "required": ["count"]}},
                    lambda args: {"count": count["value"]})
    valid = await server.handle_request_async(rpc(2, "tools/call", name="count_items", arguments={}))
    assert valid["result"]["structuredContent"] == {"count": 2}
    count["value"] = "two"
    bad = await server.handle_request_async(rpc(3, "tools/call", name="count_items", arguments={}))
    assert bad["result"]["isError"] is True
    assert "failed validation" in bad["result"]["content"][0]["text"]


@pytest.mark.asyncio
async def test_mcp_capabilities_are_advertised_only_for_registered_features():
    server = McpServer()
    server.add_resource({"uri": "docs://guide", "name": "guide"}, lambda _: "x")
    server.add_prompt({"name": "hello"}, lambda args: [])
    response = await server.handle_request_async(rpc(1, "initialize"))
    capabilities = response["result"]["capabilities"]
    assert "resources" in capabilities and "prompts" in capabilities and "tools" in capabilities



FIXTURE = Path(__file__).resolve().parents[2] / "conformance" / "fixtures" / "mcp_stdio_server.py"


def test_mcp_client_reaches_every_transport_action():
    with McpClient(command=[sys.executable, str(FIXTURE)], timeout=10) as client:
        assert client.transport == "stdio"
        assert [tool["name"] for tool in client.list_tools()] == ["echo"]
        assert client.call_tool("echo", arguments={"value": 3}) == "transport:3"
        assert client.list_resources() == [{"uri": "memo://greeting", "name": "greeting", "mimeType": "text/plain"}]
        assert client.read_resource("memo://greeting")["contents"][0]["text"] == "resource:memo://greeting"
        assert [prompt["name"] for prompt in client.list_prompts()] == ["greet"]
        prompt = client.get_prompt("greet", arguments={"who": "ada"})
        assert prompt["messages"][0]["content"]["text"] == "greet:ada"
        assert client.request("ping") == {"pong": True}
        client.notify("notifications/progress", params={"token": "step-1"})
    with pytest.raises(Exception, match="Invalid MCP client handle"):
        client.list_tools()


def test_mcp_client_takes_exactly_one_transport():
    from ish._kernel import IshError

    with pytest.raises(IshError, match="requires command"):
        McpClient()
    with pytest.raises(IshError, match="not both"):
        McpClient(command=[sys.executable, str(FIXTURE)], url="http://127.0.0.1:9/mcp")


def test_mcp_tool_set_borrows_or_owns_the_transport():
    with McpClient(command=[sys.executable, str(FIXTURE)], timeout=10) as client:
        borrowed = McpToolSet.with_mcp_client(client)
        assert [tool.name for tool in borrowed.tools()] == ["echo"]
        borrowed.close()
        assert client.request("ping") == {"pong": True}
    with McpToolSet(command=[sys.executable, str(FIXTURE)], timeout=10) as owned:
        (echo,) = owned.tools()
        assert echo.parameters_schema["required"] == ["value"]


def test_mcp_client_protocol_helpers_page_catalogs_and_join_tool_text():
    from ish import IshClient
    from ish._kernel import IshError

    client = IshClient()
    page = client.mcp_client_catalog_page(result={"tools": [{"name": "a"}], "nextCursor": "c2"}, kind="tools")
    assert page["items"] == [{"name": "a"}] and page["next_cursor"] == "c2"
    assert client.mcp_client_catalog_continue(next_cursor="c2", seen_cursors=["c1"], pages_returned=1)["continue"] is True
    with pytest.raises(IshError, match="repeated pagination cursor"):
        client.mcp_client_catalog_continue(next_cursor="c2", seen_cursors=["c2"], pages_returned=1)
    text = client.mcp_client_tool_text(result={"content": [{"type": "text", "text": "hello"}, {"type": "text", "text": "world"}]})
    assert text["text"] == "hello\nworld"


def test_mcp_transport_start_http_reaches_a_streamable_http_server():
    import http.server
    import threading

    from ish import IshClient

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["content-length"])))
            if "id" not in request:
                self.send_response(202)
                self.end_headers()
                return
            result = {"protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": {"name": "s", "version": "1"}} \
                if request["method"] == "initialize" else {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}
            body = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        client = IshClient()
        handle = client.mcp_transport_start_http(url=f"http://127.0.0.1:{server.server_port}/mcp", timeout=5)["handle"]
        with McpClient.from_handle(handle) as mcp:
            assert [tool["name"] for tool in mcp.list_tools()] == ["echo"]
    finally:
        server.shutdown()


@pytest.mark.asyncio
async def test_mcp_catalog_page_size_is_a_setter_used_by_both_entry_points():
    server = McpServer()
    for name in ("a", "b"):
        server.add_tool({"name": name, "inputSchema": {"type": "object"}}, lambda args: "ok")
    server.set_catalog_page_size(1)
    listed = (await server.handle_request_async(rpc(1, "tools/list")))["result"]
    assert [tool["name"] for tool in listed["tools"]] == ["a"] and listed["nextCursor"]
    output = io.BytesIO()
    await server.serve_stdio_async(io.BytesIO((json.dumps(rpc(2, "tools/list")) + "\n").encode()), output)
    assert len(json.loads(output.getvalue().decode())["result"]["tools"]) == 1
