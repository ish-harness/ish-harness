import asyncio, json, urllib.parse


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


def _w(cm, fn):
    with cm:
        return fn()


from typing import Any, Optional, TYPE_CHECKING
from ish import _ish_core

if TYPE_CHECKING:
    from ish.primitives.agent import Agent
from ish.primitives.types import ApprovalRequired


class HTTPServerPolicy:
    """Rust-owned bind and request checks shared by the HTTP server adapters."""

    @staticmethod
    def _invoke(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)
            )
        )
        if not response.get("ok"):
            raise ValueError(response.get("error", f"{operation} failed"))
        return response["data"]

    def validate_bind(
        self, host: str = "127.0.0.1", has_auth_token: bool = False
    ) -> None:
        self._invoke("server.validate_bind", {"host": host, "has_auth_token": has_auth_token})

    def _normalize_request_timeout(self, host: str, has_auth_token: bool, timeout_seconds: float) -> float:
        result = self._invoke(
            "server.validate_bind",
            {"host": host, "has_auth_token": has_auth_token, "request_timeout_seconds": timeout_seconds},
        )
        return float(result["request_timeout_seconds"])

    def validate_request(
        self,
        authorization: str = "",
        auth_token: Optional[str] = None,
        content_length: int = 0,
        max_body_bytes: int = 1048576,
        transfer_encoding: str = "",
        has_content_length: bool = False,
    ) -> tuple[bool, int, Optional[str]]:
        result = self._invoke(
            "server.validate_request",
            {
                "authorization": authorization,
                "auth_token": auth_token,
                "content_length": content_length,
                "max_body_bytes": max_body_bytes,
                "transfer_encoding": transfer_encoding,
                "has_content_length": has_content_length,
            },
        )
        return bool(result["allowed"]), int(result["status"]), result.get("error")

    def plan_route(
        self, method: str, target: str, body: bytes = b"", accept: str = ""
    ) -> dict[str, Any]:
        return self._invoke(
            "server.route",
            {
                "method": method,
                "target": target,
                "body": body.decode("utf-8"),
                "accept": accept,
            },
        )

    def encode_sse(self, data: Any, event_type: Optional[str] = None) -> str:
        return self._invoke(
            "server.sse_frame", {"event_type": event_type, "data": data}
        )["frame"]

    def encode_sse_comment(self, comment: str) -> str:
        return self._invoke("server.sse_frame", {"comment": comment})["frame"]

    def _encode_stream_record(
        self,
        format: str,
        data: Any,
        event_type: Optional[str] = None,
        event_source: Optional[str] = None,
        comment: Optional[str] = None,
    ) -> str:
        return self._invoke(
            "server.stream_record",
            {
                "format": format,
                "data": data,
                "event_type": event_type,
                "event_source": event_source,
                "comment": comment,
            },
        )["record"]

    def json_body(self, value: Any) -> str:
        return self._invoke("server.json_body", {"data": value})["body"]


class HTTPServer:
    def __init__(
        self,
        agent,
        host="127.0.0.1",
        port=8000,
        webhook_url=None,
        auth_token=None,
        max_body_bytes=1048576,
        request_timeout=None,
        public_base_url=None,
        webhook_timeout=None,
        sse_keepalive_timeout=15.0,
    ):
        self.agent = agent
        self.host = host
        self.port = port
        self.webhook_url = webhook_url
        self.server = None
        self.auth_token = auth_token
        self.max_body_bytes = max_body_bytes
        self.request_timeout = request_timeout
        self.public_base_url = public_base_url.rstrip("/") if public_base_url else None
        self.webhook_timeout = webhook_timeout
        self.sse_keepalive_timeout = max(0.1, sse_keepalive_timeout)

    def _notify_webhook(self, sig: ApprovalRequired) -> None:
        if not self.webhook_url:
            return
        try:
            HTTPServerPolicy._invoke(
                "server.notify_webhook",
                {
                    "url": self.webhook_url,
                    "host": self.host,
                    "port": self.port,
                    "public_base_url": self.public_base_url,
                    "snapshot_id": sig.snapshot_id,
                    "reason": sig.reason,
                    "action": sig.action.model_dump(),
                    "timeout_seconds": self.webhook_timeout,
                    "allow_private_hosts": getattr(
                        self, "_allow_private_webhooks", False
                    ),
                },
            )
        except Exception:
            # Webhook delivery is best-effort and must not interrupt approval handling.
            pass

    async def start(self) -> None:
        policy = HTTPServerPolicy()
        self.request_timeout = policy._normalize_request_timeout(
            self.host, bool(self.auth_token), self.request_timeout
        )
        self.server = await asyncio.start_server(
            self._handle_client, self.host, self.port
        )
        sockets = self.server.sockets or ()
        sockets and setattr(self, "port", int(sockets[0].getsockname()[1]))

    async def serve_forever(self) -> None:
        not self.server and await self.start()
        async with self.server:
            await self.server.serve_forever()

    async def close(self) -> None:
        (self.server.close(), await self.server.wait_closed()) if self.server else None

    async def stop(self) -> None:
        await self.close()

    async def _handle_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            line = await asyncio.wait_for(
                reader.readline(), timeout=self.request_timeout
            )
            if not line:
                return
            parts = line.decode("utf-8").strip().split(" ")
            if len(parts) < 2:
                return
            method, full_path, headers, content_length = (
                parts[0].upper(),
                parts[1],
                {},
                0,
            )
            while (
                hdr := (
                    await asyncio.wait_for(
                        reader.readline(), timeout=self.request_timeout
                    )
                )
            ) and hdr not in (b"\r\n", b"\n"):
                if ":" in (d := hdr.decode("utf-8").strip()):
                    k, v = d.split(":", 1)
                    key = k.strip().lower()
                    value = v.strip()
                    if key == "content-length" and key in headers:
                        self._send_json(
                            writer, 400, json.dumps({"error": "Invalid Content-Length"})
                        )
                        return
                    if key in headers:
                        headers[key] += "," + value
                    else:
                        headers[key] = value
                    if k.strip().lower() == "content-length":
                        try:
                            content_length = int(value)
                        except ValueError:
                            self._send_json(
                                writer,
                                400,
                                json.dumps({"error": "Invalid Content-Length"}),
                            )
                            return
            transfer_encoding = headers.get("transfer-encoding", "")
            chunked = bool(transfer_encoding)
            allowed, status, error = HTTPServerPolicy().validate_request(
                headers.get("authorization", ""),
                self.auth_token,
                content_length,
                self.max_body_bytes,
                transfer_encoding,
                "content-length" in headers,
            )
            if not allowed:
                self._send_json(writer, status, json.dumps({"error": error}))
                return
            if chunked:
                body = await asyncio.wait_for(
                    self._read_chunked_body(reader), timeout=self.request_timeout
                )
            else:
                body = (
                    await asyncio.wait_for(
                        reader.readexactly(content_length), timeout=self.request_timeout
                    )
                    if content_length > 0
                    else b""
                )
            route = HTTPServerPolicy().plan_route(
                method, full_path, body, headers.get("accept", "")
            )
            action = route["action"]
            path = route.get("path", urllib.parse.urlparse(full_path).path)
            if action == "health":
                self._send_outcome(writer, "health")
                return
            if action == "run":
                try:
                    res = await self.agent.run(route.get("prompt", ""))
                    if hasattr(res, "model_dump"):
                        result_data = res.model_dump()
                    elif hasattr(res, "model_dump_json"):
                        result_data = json.loads(res.model_dump_json())
                    else:
                        result_data = res
                    self._send_outcome(writer, "ok", data=result_data)
                except ApprovalRequired as sig:
                    self._notify_webhook(sig)
                    self._send_outcome(
                        writer,
                        "approval_required",
                        snapshot_id=sig.snapshot_id,
                        reason=sig.reason,
                        action=sig.action.model_dump(),
                    )
                except Exception as e:
                    self._send_outcome(writer, "server_error", error=str(e))
                return
            if action == "stream":
                prompt, is_nd = route["prompt"], route["ndjson"]
                stream_plan = HTTPServerPolicy()._invoke(
                    "server.stream_plan", {"format": "ndjson" if is_nd else "sse"}
                )
                response_headers = [
                    f"HTTP/1.1 {stream_plan['status']} {stream_plan['reason_phrase']}",
                    f"Content-Type: {stream_plan['content_type']}",
                    f"Cache-Control: {stream_plan['cache_control']}",
                    f"Connection: {stream_plan['connection']}",
                ]
                if is_nd:
                    response_headers.append("Transfer-Encoding: chunked")
                writer.write(("\r\n".join(response_headers) + "\r\n\r\n").encode("ascii"))
                await writer.drain()
                try:
                    if is_nd:
                        async for event in self.agent.stream(prompt):
                            dl = HTTPServerPolicy()._encode_stream_record(
                                "ndjson", event.model_dump()
                            )
                            writer.write(f"{len(dl):x}\r\n{dl}\r\n".encode("utf-8"))
                            await writer.drain()
                        writer.write(b"0\r\n\r\n")
                        await writer.drain()
                    else:
                        async for chunk in self.agent.stream_sse(prompt):
                            writer.write(chunk.encode("utf-8"))
                            await writer.drain()
                except Exception as err:
                    if is_nd:
                        dl = HTTPServerPolicy()._encode_stream_record(
                            "ndjson", {"error": str(err)}, event_source="error"
                        )
                        writer.write(f"{len(dl):x}\r\n{dl}\r\n0\r\n\r\n".encode("utf-8"))
                    else:
                        writer.write(
                            HTTPServerPolicy()
                            ._encode_stream_record(
                                "sse", {"error": str(err)}, event_source="error"
                            )
                            .encode("utf-8")
                        )
                    await writer.drain()
                finally:
                    writer.close()
                    await writer.wait_closed()
                return
            if action == "events":
                stream_plan = HTTPServerPolicy()._invoke(
                    "server.stream_plan", {"format": "sse"}
                )
                writer.write(
                    (
                        f"HTTP/1.1 {stream_plan['status']} {stream_plan['reason_phrase']}\r\n"
                        f"Content-Type: {stream_plan['content_type']}\r\n"
                        f"Cache-Control: {stream_plan['cache_control']}\r\n"
                        f"Connection: {stream_plan['connection']}\r\n\r\n"
                    ).encode("ascii")
                )
                await writer.drain()
                qu = asyncio.Queue()
                unsub = (
                    getattr(self.agent, "event_bus", None)
                    or __import__(
                        "ish.events", fromlist=["get_global_event_bus"]
                    ).get_global_event_bus()
                ).subscribe(route["topic"], qu.put_nowait)
                try:
                    while True:
                        try:
                            evt = await asyncio.wait_for(
                                qu.get(), timeout=self.sse_keepalive_timeout
                            )
                            writer.write(
                                HTTPServerPolicy()
                                ._encode_stream_record(
                                    "sse",
                                    {
                                        "topic": getattr(evt, "topic", "event"),
                                        "data": getattr(evt, "payload", evt),
                                    },
                                    event_source="bus",
                                )
                                .encode("utf-8")
                            )
                            await writer.drain()
                        except asyncio.TimeoutError:
                            writer.write(
                                HTTPServerPolicy()
                                ._encode_stream_record("sse", None, comment="keepalive")
                                .encode("utf-8")
                            )
                            await writer.drain()
                except Exception:
                    pass
                finally:
                    unsub()
                    writer.close()
                    await writer.wait_closed()
                return
            if action in ("approval_lookup", "approval_resume"):
                sid = route["snapshot_id"]
                if action == "approval_lookup":
                    if not (snap := (await self.agent.persistence.get_snapshot(sid))):
                        self._send_outcome(
                            writer, "lookup_error", error=f"Snapshot '{sid}' not found"
                        )
                        return
                    self._send_outcome(
                        writer,
                        "ok",
                        data={
                            "snapshot_id": sid,
                            "status": snap.get("status", "pending_approval"),
                            "pending_actions": json.loads(snap.get("pending_actions_json") or "[]"),
                            "environment_fingerprint": json.loads(snap.get("environment_json") or "{}"),
                        },
                    )
                    return
                if action == "approval_resume":
                    try:
                        res = await self.agent.resume(
                            snapshot_id=sid,
                            approved=route["approved"],
                            feedback=route["feedback"]
                            if route["feedback"] is not None
                            else None,
                        )
                        self._send_outcome(writer, "ok", data=res.model_dump())
                    except Exception as e:
                        self._send_outcome(writer, "resume_error", error=str(e))
                    return
            self._send_outcome(writer, "not_found", path=path)
        except asyncio.TimeoutError:
            _tc(
                lambda: self._send_outcome(writer, "timeout"),
                lambda _e: None,
                Exception,
            )
        except asyncio.IncompleteReadError:
            _tc(
                lambda: self._send_outcome(writer, "timeout"),
                lambda _e: None,
                Exception,
            )
        except ValueError as e:
            _tc(
                lambda: self._send_outcome(writer, "bad_request", error=str(e)),
                lambda _e: None,
                Exception,
            )
        except OverflowError:
            _tc(
                lambda: self._send_outcome(writer, "request_too_large"),
                lambda _e: None,
                Exception,
            )
        except Exception as e:
            _tc(
                lambda: self._send_outcome(writer, "server_error", error=str(e)),
                lambda _e: None,
                Exception,
            )
        finally:
            try:
                not writer.is_closing() and (writer.close(), await writer.wait_closed())
            except Exception:
                pass

    async def _read_chunked_body(self, reader: asyncio.StreamReader) -> bytes:
        chunks = []
        total = 0
        while True:
            line = await reader.readline()
            if not line.endswith(b"\r\n"):
                raise ValueError("Invalid chunked request body")
            size_text = line[:-2].split(b";", 1)[0].strip()
            try:
                size = int(size_text, 16)
            except ValueError as error:
                raise ValueError("Invalid chunked request body") from error
            if not size_text or any(
                byte not in b"0123456789abcdefABCDEF" for byte in size_text
            ):
                raise ValueError("Invalid chunked request body")
            if size == 0:
                while (trailer := await reader.readline()) != b"\r\n":
                    if not trailer.endswith(b"\r\n") or not trailer.strip():
                        raise ValueError("Invalid chunked request body")
                return b"".join(chunks)
            total += size
            if total > self.max_body_bytes:
                raise OverflowError
            chunk = await reader.readexactly(size)
            if await reader.readexactly(2) != b"\r\n":
                raise ValueError("Invalid chunked request body")
            chunks.append(chunk)

    def _write_json_response(self, writer, status, reason, content_type, connection, body):
        writer.write(
            f"HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {len(body)}\r\nConnection: {connection}\r\n\r\n".encode(
                "utf-8"
            )
            + body
        )

    def _send_outcome(self, writer, outcome, **payload):
        if outcome == "approval_required":
            public_base_url = self.public_base_url
            if not public_base_url:
                port = self.port
                if self.server and self.server.sockets:
                    port = self.server.sockets[0].getsockname()[1]
                host = f"[{self.host}]" if ":" in self.host and not self.host.startswith("[") else self.host
                public_base_url = f"http://{host}:{port}"
            payload.setdefault("public_base_url", public_base_url)
        plan = HTTPServerPolicy._invoke(
            "server.response_plan", {"outcome": outcome, **payload}
        )
        self._write_json_response(
            writer,
            plan["status"],
            plan["reason_phrase"],
            plan["content_type"],
            plan["connection"],
            plan["body"].encode("utf-8"),
        )

    def _send_json(self, writer, status, json_str):
        payload = json.loads(json_str) if isinstance(json_str, str) else json_str
        plan = HTTPServerPolicy._invoke(
            "server.response_plan", {"status": status, "data": payload}
        )
        self._write_json_response(
            writer,
            plan["status"],
            plan["reason_phrase"],
            plan["content_type"],
            plan["connection"],
            plan["body"].encode("utf-8"),
        )


serve = lambda agent, host="127.0.0.1", port=8000, **kwargs: HTTPServer(
    agent=agent, host=host, port=port, **kwargs
)
