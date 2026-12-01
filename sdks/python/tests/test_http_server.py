import asyncio
import json

import pytest

from ish.integrations.server import HTTPServer, HTTPServerPolicy
from ish.primitives.types import ApprovalRequired, ToolCall


class _Agent:
    name = "timeout-test-agent"

    async def run(self, _prompt):
        raise AssertionError(
            "An incomplete request must time out before agent execution"
        )


class _RunResult:
    def model_dump_json(self):
        return '{"content":"ok"}'


class _ChunkedAgent:
    name = "chunked-test-agent"

    def __init__(self):
        self.prompts = []

    async def run(self, prompt):
        self.prompts.append(prompt)
        return _RunResult()


@pytest.mark.asyncio
async def test_approval_webhook_includes_rust_planned_resume_url():
    requests = []
    received = asyncio.Event()

    async def receive(reader, writer):
        try:
            await reader.readline()
            headers = {}
            while (line := await reader.readline()) not in (b"\r\n", b"\n", b""):
                name, _, value = line.decode("latin-1").partition(":")
                headers[name.lower()] = value.strip()
            body = await reader.readexactly(int(headers.get("content-length", "0")))
            requests.append(json.loads(body))
            received.set()
            writer.write(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    listener = await asyncio.start_server(receive, "127.0.0.1", 0)
    hook_port = listener.sockets[0].getsockname()[1]
    server = HTTPServer(
        _Agent(), host="127.0.0.1", port=8123,
        webhook_url=f"http://127.0.0.1:{hook_port}",
    )
    # The production default rejects private webhook destinations. This test
    # opts in through the internal FFI-only switch to exercise delivery locally.
    server._allow_private_webhooks = True
    try:
        server._notify_webhook(
            ApprovalRequired("Confirm deployment", "snapshot-1", ToolCall(name="deploy", arguments={}))
        )
        await asyncio.wait_for(received.wait(), timeout=2)
    finally:
        listener.close()
        await listener.wait_closed()

    assert len(requests) == 1
    payload = requests[0]
    assert payload["resume_url"] == "http://127.0.0.1:8123/v1/approvals/snapshot-1"


def test_http_server_preserves_negative_body_limit_for_rust_policy():
    server = HTTPServer(_Agent(), max_body_bytes=-1)
    assert server.max_body_bytes == -1
    with pytest.raises(
        ValueError, match="max_body_bytes must be a non-negative integer"
    ):
        HTTPServerPolicy().validate_request(max_body_bytes=server.max_body_bytes)


@pytest.mark.asyncio
async def test_http_server_returns_408_for_incomplete_request_body():
    server = HTTPServer(_Agent(), host="127.0.0.1", port=0, request_timeout=0.2)
    await server.start()
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", server.port)
        writer.write(
            b"POST /run HTTP/1.1\r\n"
            b"Host: 127.0.0.1\r\n"
            b"Content-Length: 20\r\n"
            b"Connection: close\r\n\r\n"
            b"{}"
        )
        await writer.drain()

        status = await asyncio.wait_for(reader.readline(), timeout=2)
        headers = {}
        while (line := await asyncio.wait_for(reader.readline(), timeout=2)) not in (
            b"\r\n",
            b"\n",
            b"",
        ):
            name, value = line.decode("ascii").split(":", 1)
            headers[name.lower()] = value.strip()
        body = await asyncio.wait_for(
            reader.readexactly(int(headers["content-length"])), timeout=2
        )

        assert status.startswith(b"HTTP/1.1 408")
        assert json.loads(body) == {"error": "Request timed out"}
    finally:
        if writer is not None:
            writer.close()
            await writer.wait_closed()
        await server.close()


@pytest.mark.asyncio
async def test_http_server_decodes_chunked_request_body():
    agent = _ChunkedAgent()
    server = HTTPServer(agent, host="127.0.0.1", port=0, request_timeout=1)
    await server.start()
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", server.port)
        body = b'{"prompt":"chunked request"}'
        request = (
            b"POST /run HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            b"Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            + f"{len(body):x}\r\n".encode("ascii")
            + body
            + b"\r\n0\r\n\r\n"
        )
        writer.write(request)
        await writer.drain()
        status = await asyncio.wait_for(reader.readline(), timeout=2)
        assert status.startswith(b"HTTP/1.1 200")
        assert agent.prompts == ["chunked request"]
    finally:
        if writer is not None:
            writer.close()
            await writer.wait_closed()
        await server.close()


@pytest.mark.asyncio
async def test_http_server_returns_408_for_incomplete_chunked_body():
    server = HTTPServer(_Agent(), host="127.0.0.1", port=0, request_timeout=0.2)
    await server.start()
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", server.port)
        writer.write(
            b"POST /run HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            b"Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            b"5\r\n{}"
        )
        await writer.drain()
        status = await asyncio.wait_for(reader.readline(), timeout=2)
        headers = {}
        while (line := await asyncio.wait_for(reader.readline(), timeout=2)) not in (
            b"\r\n",
            b"\n",
            b"",
        ):
            name, value = line.decode("ascii").split(":", 1)
            headers[name.lower()] = value.strip()
        body = await asyncio.wait_for(
            reader.readexactly(int(headers["content-length"])), timeout=2
        )
        assert status.startswith(b"HTTP/1.1 408")
        assert json.loads(body) == {"error": "Request timed out"}
    finally:
        if writer is not None:
            writer.close()
            await writer.wait_closed()
        await server.close()


@pytest.mark.asyncio
async def test_http_server_rejects_oversized_chunked_body():
    server = HTTPServer(
        _Agent(), host="127.0.0.1", port=0, max_body_bytes=4, request_timeout=1
    )
    await server.start()
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", server.port)
        writer.write(
            b"POST /run HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            b"Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            b"5\r\n12345\r\n0\r\n\r\n"
        )
        await writer.drain()
        status = await asyncio.wait_for(reader.readline(), timeout=2)
        assert status.startswith(b"HTTP/1.1 413")
    finally:
        if writer is not None:
            writer.close()
            await writer.wait_closed()
        await server.close()


@pytest.mark.asyncio
async def test_http_server_uses_rust_policy_for_transfer_framing():
    agent = _ChunkedAgent()
    server = HTTPServer(agent, host="127.0.0.1", port=0, request_timeout=1)
    await server.start()
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", server.port)
        body = b'{"prompt":"must not run"}'
        writer.write(
            b"POST /run HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            b"Transfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n"
            + f"{len(body):x}\r\n".encode("ascii")
            + body
            + b"\r\n0\r\n\r\n"
        )
        await writer.drain()
        response = await asyncio.wait_for(reader.read(), timeout=2)
        assert response.startswith(b"HTTP/1.1 400 Bad Request")
        assert agent.prompts == []
    finally:
        if writer is not None:
            writer.close()
            await writer.wait_closed()
        await server.close()
