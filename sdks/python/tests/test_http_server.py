"""AgentHttpServer: a handle over the Rust agent HTTP server. Every test drives the real socket Rust binds (port 0)
with raw HTTP/1.1 and checks what the adapter's callbacks see."""

import asyncio
import json

import pytest

from ish import AgentHttpServer, HttpAgentAdapter
from ish import IshClient
from ish.integrations.server import HttpServerPolicy
from ish.primitives.types import ApprovalRequiredError, ToolCall


async def _exchange(port, raw: bytes, timeout=5):
    reader, writer = await asyncio.open_connection("127.0.0.1", port)
    try:
        writer.write(raw)
        await writer.drain()
        return await asyncio.wait_for(reader.read(), timeout)
    finally:
        writer.close()


def _post(path, body, headers=""):
    payload = json.dumps(body).encode()
    head = f"POST {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n"
    return head.encode() + payload


def _split(raw):
    head, _, body = raw.partition(b"\r\n\r\n")
    return head.split(b"\r\n")[0].decode(), body


async def _echo(prompt):
    return {"echo": prompt}


class _Started:
    """An AgentHttpServer started on a free port, stopped on exit."""

    def __init__(self, adapter, options=None):
        self.server = AgentHttpServer(IshClient(), adapter, {"port": 0, **(options or {})})

    async def __aenter__(self):
        self.port = self.server.start()["port"]
        return self

    async def __aexit__(self, *_):
        await self.server.stop_async()


@pytest.mark.asyncio
async def test_run_success_auth_and_body_limit():
    async with _Started(HttpAgentAdapter(run=_echo), {"auth_token": "s3cret", "max_body_bytes": 64}) as s:
        status, body = _split(await _exchange(s.port, _post("/run", {"prompt": "hi"}, "Authorization: Bearer s3cret\r\n")))
        assert status == "HTTP/1.1 200 OK" and json.loads(body) == {"echo": "hi"}
        status, _ = _split(await _exchange(s.port, _post("/run", {"prompt": "hi"})))
        assert status == "HTTP/1.1 401 Unauthorized"
        status, body = _split(await _exchange(
            s.port, b"POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 100\r\n\r\n"))
        assert status == "HTTP/1.1 413 Payload Too Large"
        assert json.loads(body) == {"error": "Request body too large"}


@pytest.mark.asyncio
async def test_sync_run_callback_and_pydantic_results():
    async with _Started(HttpAgentAdapter(run=lambda prompt: ToolCall(name=prompt, arguments={}))) as s:
        status, body = _split(await _exchange(s.port, _post("/run", {"prompt": "t"})))
        assert status == "HTTP/1.1 200 OK" and json.loads(body)["name"] == "t"


@pytest.mark.asyncio
async def test_approval_with_snapshot_is_202_and_notifies():
    notified = asyncio.get_running_loop().create_future()

    async def run(_prompt):
        raise ApprovalRequiredError("Approval required: needs review", {"reason": "needs review", "snapshot_id": "snap-1", "action": {"name": "deploy", "arguments": {}}})

    adapter = HttpAgentAdapter(run=run, on_approval_required=lambda sig: notified.set_result(sig))
    async with _Started(adapter, {"public_base_url": "https://example.test/agent///"}) as s:
        status, body = _split(await _exchange(s.port, _post("/run", {"prompt": "p"})))
        assert status == "HTTP/1.1 202 Accepted"
        data = json.loads(body)
        assert data["snapshot_id"] == "snap-1"
        assert data["resume_url"] == "https://example.test/agent/v1/approvals/snap-1"
        sig = await asyncio.wait_for(notified, 5)
        assert (sig.snapshot_id, sig.reason) == ("snap-1", "needs review")


@pytest.mark.asyncio
async def test_approval_without_snapshot_is_500():
    async def run(_prompt):
        return {"approval_required": {"reason": "needs review", "action": {"tool": "t"}}}

    async with _Started(HttpAgentAdapter(run=run)) as s:
        status, body = _split(await _exchange(s.port, _post("/run", {"prompt": "p"})))
        assert status == "HTTP/1.1 500 Internal Server Error"
        assert json.loads(body) == {"error": "approval request is missing snapshot_id"}


@pytest.mark.asyncio
async def test_approval_webhook_carries_the_rust_resume_url():
    received = asyncio.get_running_loop().create_future()

    async def receive(reader, writer):
        await reader.readline()
        headers = {}
        while (line := await reader.readline()) not in (b"\r\n", b"\n", b""):
            name, _, value = line.decode("latin-1").partition(":")
            headers[name.lower()] = value.strip()
        received.set_result(json.loads(await reader.readexactly(int(headers.get("content-length", "0")))))
        writer.write(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
        await writer.drain()
        writer.close()

    async def run(_prompt):
        raise ApprovalRequiredError("Approval required: Confirm deployment", {"reason": "Confirm deployment", "snapshot_id": "snapshot-1", "action": {"name": "deploy", "arguments": {}}})

    listener = await asyncio.start_server(receive, "127.0.0.1", 0)
    hook = f"http://127.0.0.1:{listener.sockets[0].getsockname()[1]}"
    try:
        async with _Started(HttpAgentAdapter(run=run), {"webhook_url": hook, "allow_private_webhooks": True}) as s:
            status, _ = _split(await _exchange(s.port, _post("/run", {"prompt": "p"})))
            assert status == "HTTP/1.1 202 Accepted"
            payload = await asyncio.wait_for(received, 5)
            assert payload["resume_url"] == f"http://127.0.0.1:{s.port}/v1/approvals/snapshot-1"
    finally:
        listener.close()


@pytest.mark.asyncio
async def test_sse_stream_with_a_producer_error_frame_and_its_release():
    closed = []

    async def stream(prompt):
        try:
            yield {"n": 1, "prompt": prompt}
            raise RuntimeError("producer failed")
        finally:
            closed.append(True)

    async with _Started(HttpAgentAdapter(run=_echo, stream=stream)) as s:
        raw = await _exchange(s.port, b"GET /stream?prompt=p HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        status, body = _split(raw)
        assert status == "HTTP/1.1 200 OK"
        assert body == b'data: {"n":1,"prompt":"p"}\n\nevent: error\ndata: {"error":"producer failed"}\n\n'
    assert closed == [True]


@pytest.mark.asyncio
async def test_events_producer_and_events_without_a_handler():
    async def events(topic):
        yield {"topic": topic, "data": {"c": 3}}

    async with _Started(HttpAgentAdapter(run=_echo)) as s:
        raw = await _exchange(s.port, b"GET /events?topic=t HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        assert raw == b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
    async with _Started(HttpAgentAdapter(run=_echo, events=events)) as s:
        raw = await _exchange(s.port, b"GET /events?topic=sensor HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        assert b'"c":3' in raw and b"sensor" in raw


@pytest.mark.asyncio
async def test_client_disconnect_cancels_the_running_handler():
    started, cancelled = asyncio.Event(), asyncio.Event()

    async def run(_prompt):
        started.set()
        try:
            await asyncio.Event().wait()
        except asyncio.CancelledError:
            cancelled.set()
            raise

    async with _Started(HttpAgentAdapter(run=run)) as s:
        reader, writer = await asyncio.open_connection("127.0.0.1", s.port)
        writer.write(_post("/run", {"prompt": "slow"}))
        await writer.drain()
        await asyncio.wait_for(started.wait(), 5)
        writer.close()
        await asyncio.wait_for(cancelled.wait(), 5)


@pytest.mark.asyncio
async def test_the_default_deadline_and_the_hard_handler_timeout():
    async def run(_prompt):
        await asyncio.sleep(60)

    async with _Started(HttpAgentAdapter(run=run), {"request_timeout_seconds": 0.3}) as s:
        status, body = _split(await _exchange(s.port, _post("/run", {"prompt": "p"})))
        assert status.startswith("HTTP/1.1 500") and json.loads(body) == {"error": "context deadline exceeded"}
    async with _Started(HttpAgentAdapter(run=run), {"handler_timeout_ms": 300}) as s:
        status, _ = _split(await _exchange(s.port, _post("/run", {"prompt": "p"})))
        assert status.startswith("HTTP/1.1 504")


@pytest.mark.asyncio
async def test_lookup_and_resume_callbacks():
    calls = []

    async def resume(snapshot_id, approved, feedback):
        calls.append((snapshot_id, approved, feedback))
        if snapshot_id == "again":
            raise ApprovalRequiredError("Approval required: again", {"reason": "again", "snapshot_id": "s2", "action": {"name": "t", "arguments": {}}})
        if snapshot_id == "gone":
            raise RuntimeError("snapshot is gone")
        return {"content": "resumed", "snapshot_id": snapshot_id}

    async with _Started(HttpAgentAdapter(run=_echo)) as s:
        status, body = _split(await _exchange(s.port, b"GET /v1/approvals/s1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"))
        assert status.startswith("HTTP/1.1 501") and json.loads(body) == {"error": "Approval lookup is not configured"}
        status, body = _split(await _exchange(s.port, _post("/resume/s1", {"approved": True})))
        assert status.startswith("HTTP/1.1 501") and json.loads(body) == {"error": "Approval resume is not configured"}
    adapter = HttpAgentAdapter(run=_echo, lookup_approval=lambda snapshot_id: {"snapshot_id": snapshot_id}, resume=resume)
    async with _Started(adapter) as s:
        status, body = _split(await _exchange(s.port, b"GET /v1/approvals/s1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"))
        assert status == "HTTP/1.1 200 OK" and json.loads(body) == {"snapshot_id": "s1"}
        status, body = _split(await _exchange(s.port, _post("/resume/snap-1", {"approved": False, "feedback": "use the sandbox"})))
        assert status == "HTTP/1.1 200 OK" and json.loads(body) == {"content": "resumed", "snapshot_id": "snap-1"}
        status, body = _split(await _exchange(s.port, _post("/resume/again", {})))
        assert status.startswith("HTTP/1.1 202") and json.loads(body)["snapshot_id"] == "s2"
        status, body = _split(await _exchange(s.port, _post("/resume/gone", {"approved": True})))
        assert status.startswith("HTTP/1.1 500") and json.loads(body) == {"error": "snapshot is gone"}
    assert calls == [("snap-1", False, "use the sandbox"), ("again", True, None), ("gone", True, None)]


@pytest.mark.asyncio
async def test_settings_address_and_idempotent_stop():
    server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=_echo))
    assert (server.settings["host"], server.settings["port"], server.settings["max_body_bytes"]) == ("127.0.0.1", 8000, 1048576)
    assert server.handle == server.settings["handle"]
    assert server.address()["listening"] is False
    assert (await server.stop_async())["stopped"] is True
    assert (await server.stop_async())["stopped"] is True


def test_open_refuses_what_rust_refuses():
    with pytest.raises(ValueError):
        AgentHttpServer(IshClient(), HttpAgentAdapter(run=_echo), {"host": "0.0.0.0"})
    with pytest.raises(ValueError):
        AgentHttpServer(IshClient(), HttpAgentAdapter(run=_echo), {"max_body_bytes": -1})


def test_validate_bind_takes_and_returns_the_full_operation():
    policy = HttpServerPolicy()
    resolved = policy.validate_bind()
    assert (resolved["host"], resolved["port"], resolved["request_timeout_seconds"]) == ("127.0.0.1", 8000, 15)
    assert policy.validate_bind(host="0.0.0.0", has_auth_token=True)["allowed"] is True
    with pytest.raises(ValueError):
        policy.validate_bind(host="0.0.0.0", has_auth_token=False)


def test_policy_plans_take_and_return_the_full_operation():
    policy = HttpServerPolicy()
    plan = policy.response_plan(outcome="approval_required", snapshot_id="s1", public_base_url="https://example.test/agent///")
    assert plan["status"] == 202
    assert json.loads(plan["body"])["resume_url"] == "https://example.test/agent/v1/approvals/s1"
    assert "text/event-stream" in json.dumps(policy.stream_plan("sse"))
    with pytest.raises(ValueError):
        policy.notify_webhook("http://127.0.0.1:1/hook", "s1", "r", {})
