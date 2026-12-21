#!/usr/bin/env python3
"""Scripted OpenAI-compatible stub model for release smoke checks (standard library only).

Serves Chat Completions at POST /v1/chat/completions (also /chat/completions), streaming and
non-streaming. Every request gets one assistant message whose text is STUB_TEXT, no tool calls,
finish reason "stop", and usage counts. GET /health and GET /v1/models answer for readiness checks.
It reads no credentials and logs only the method, path and status. SIGTERM and SIGINT stop it cleanly.

    python3 scripts/stub_model_server.py --host 127.0.0.1 --port 8089
"""

import argparse
import json
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

STUB_TEXT = "stub answer"
STUB_MODEL = "stub-model"
CHAT_PATHS = ("/v1/chat/completions", "/chat/completions")
MODEL_PATHS = ("/v1/models", "/models")


def _words(value):
    """Rough token count: whitespace-separated words of every text part in the value."""
    if isinstance(value, str):
        return len(value.split())
    if isinstance(value, list):
        return sum(_words(item) for item in value)
    if isinstance(value, dict):
        return sum(_words(item) for key, item in value.items() if key in ("text", "content"))
    return 0


def usage_for(request):
    prompt = max(1, _words(request.get("messages", [])))
    completion = len(STUB_TEXT.split())
    return {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}


def completion_body(request, created=None):
    model = request.get("model") or STUB_MODEL
    return {
        "id": "chatcmpl-stub",
        "object": "chat.completion",
        "created": int(time.time()) if created is None else created,
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {"role": "assistant", "content": STUB_TEXT},
                "finish_reason": "stop",
            }
        ],
        "usage": usage_for(request),
    }


def stream_frames(request, created=None):
    """The SSE data payloads (dicts, then the literal [DONE]) of one streamed reply."""
    model = request.get("model") or STUB_MODEL
    created = int(time.time()) if created is None else created

    def chunk(delta, finish, usage=None, choices=True):
        body = {
            "id": "chatcmpl-stub",
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}] if choices else [],
        }
        if usage is not None:
            body["usage"] = usage
        return body

    frames = [
        chunk({"role": "assistant", "content": ""}, None),
        chunk({"content": STUB_TEXT}, None),
        chunk({}, "stop"),
    ]
    options = request.get("stream_options")
    if isinstance(options, dict) and options.get("include_usage"):
        frames.append(chunk({}, None, usage_for(request), choices=False))
    return frames


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s\n" % (self.command, self.path))

    def _send_json(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == "/health":
            self._send_json(200, {"status": "ok"})
        elif path in MODEL_PATHS:
            self._send_json(200, {"object": "list", "data": [{"id": STUB_MODEL, "object": "model"}]})
        else:
            self._send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length) if length else b""
        if path not in CHAT_PATHS:
            self._send_json(404, {"error": {"message": "not found"}})
            return
        try:
            request = json.loads(raw or b"{}")
            if not isinstance(request, dict):
                raise ValueError("body must be an object")
        except ValueError:
            self._send_json(400, {"error": {"message": "invalid JSON body"}})
            return
        if not request.get("stream"):
            self._send_json(200, completion_body(request))
            return
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        for frame in stream_frames(request):
            self.wfile.write(b"data: " + json.dumps(frame).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        self.close_connection = True


def make_server(host, port):
    return ThreadingHTTPServer((host, port), Handler)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8089)
    args = parser.parse_args(argv)
    server = make_server(args.host, args.port)
    server.daemon_threads = True

    def stop(*_):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    sys.stderr.write("stub model listening on %s:%d\n" % server.server_address[:2])
    sys.stderr.flush()
    server.serve_forever()
    server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
