#!/usr/bin/env python3
"""Run deterministic agent conformance cases through each language SDK."""

from __future__ import annotations

import argparse
import contextlib
import atexit
import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import socketserver
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import check_conformance_coverage
import hooked_library
import operation_exercise
import rust_api_links
import rust_test_platforms
import session_entries
import shards
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import own_home  # noqa: E402


ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
LIBRARY_CANDIDATES = [
    Path(os.environ["ISH_NATIVE_LIBRARY"]) if os.environ.get("ISH_NATIVE_LIBRARY") else None,
    ROOT / "target" / "release" / "libish_core.dylib",
    ROOT / "target" / "release" / "libish_core.so",
    ROOT / "target" / "release" / "ish_core.dll",
]
DEFAULT_LIBRARY = ROOT / "target" / "release" / (
    "ish_core.dll" if os.name == "nt" else "libish_core.dylib" if sys.platform == "darwin" else "libish_core.so"
)
SDK_LIB = next((path for path in LIBRARY_CANDIDATES if path is not None and path.is_file()), DEFAULT_LIBRARY)
RESULTS = HERE / "last-results.json"
# The conformance runner workspace builds into its own target directory so it can never clobber the shared target's libish_core.
RUST_RUNNER_TARGET_DIR = HERE / "rust" / "target"
RUSTDOC_TARGET_DIR = ROOT / "target" / "rustdoc-json"
# Set by use_hooked_library: the runs of this process load the library with the fault-injection and mutation hooks.
HOOKED = False
PREBUILT_COMMANDS = {}
# The file Maven writes the Java dependency classpath to, private to this run (prepare_managed_runners creates it).
JAVA_CLASSPATH_FILE = None



# Definition cases whose mock model first answers with a call of the definition's first tool.
DEFINITION_TOOL_CALL_KINDS = ("stream_result_early",)

class FastThreadingHTTPServer(ThreadingHTTPServer):
    """Avoid reverse DNS lookups in socketserver.TCPServer.server_bind."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

    def handle_error(self, request, client_address):
        """A client that went away before its answer (a cancelled turn) is no error of the server."""
        if not isinstance(sys.exc_info()[1], (BrokenPipeError, ConnectionResetError)):
            super().handle_error(request, client_address)


def _resolve_tool(args):
    """Windows installs npm, npx and mvn as .cmd files, which CreateProcess finds only by full path."""
    if isinstance(args, (list, tuple)) and args:
        return [shutil.which(str(args[0])) or args[0], *args[1:]]
    return args


def _tool_run(args, *rest, **kwargs):
    return subprocess.run(_resolve_tool(args), *rest, **kwargs)


def _tool_Popen(args, *rest, **kwargs):
    return subprocess.Popen(_resolve_tool(args), *rest, **kwargs)


def _tool_check_output(args, *rest, **kwargs):
    return subprocess.check_output(_resolve_tool(args), *rest, **kwargs)


def _tool_check_call(args, *rest, **kwargs):
    return subprocess.check_call(_resolve_tool(args), *rest, **kwargs)



def normalize_otel_spans(value):
    """Remove clock noise and stabilize Rust's map-backed attribute ordering."""
    if isinstance(value, list):
        return [normalize_otel_spans(item) for item in value]
    if isinstance(value, dict):
        normalized = {
            key: normalize_otel_spans(item)
            for key, item in value.items()
            if key not in ("startTimeUnixNano", "endTimeUnixNano")
        }
        if isinstance(normalized.get("attributes"), list):
            normalized["attributes"].sort(key=lambda item: item.get("key", ""))
        return normalized
    return value


def chat_stream_frames(body):
    """The Server-Sent Events of a scripted Chat Completions answer (`{"choices": [{"message": ...}], "usage": ...}`), for a request that
    asks for a stream: the text as one delta, each tool call as one delta with its index, the finish reason and the usage chunk. Bodies
    of other shapes (error bodies, other providers) are sent as they are: `None`."""
    choices = body.get("choices") if isinstance(body, dict) else None
    if not choices or "message" not in choices[0]:
        return None
    message = choices[0]["message"]
    frames = []
    if message.get("content"):
        frames.append({"choices": [{"index": 0, "delta": {"role": "assistant", "content": message["content"]}}]})
    calls = message.get("tool_calls") or []
    for index, call in enumerate(calls):
        frames.append({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": index, **call}]}}]})
    finish = choices[0].get("finish_reason") or ("tool_calls" if calls else "stop")
    last = {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}
    if "usage" in body:
        last["usage"] = body["usage"]
    frames.append(last)
    text = "".join("data: " + json.dumps(frame, separators=(",", ":")) + "\n\n" for frame in frames) + "data: [DONE]\n\n"
    return text.encode()


def sse_frame(event, data):
    head = f"event: {event}\n" if event else ""
    return f"{head}data: {json.dumps(data, separators=(',', ':'))}\n\n"


def wants_stream(provider, path, body):
    """Whether a request asks for a stream: Gemini streams by URL (`:streamGenerateContent`), the other providers by `stream` in the body."""
    if provider == "gemini":
        return ":streamGenerateContent" in path
    return bool(body.get("stream"))


def stream_frames(provider, body):
    """The Server-Sent Events of the reply `body` (the JSON body a provider answers a non-streaming request with) for a request that asks
    for a stream: every agent call streams, so a case's scripted reply is sent in its provider's own stream form. `None` when `body` is
    not a reply of `provider` (an error body)."""
    if provider == "openai_chat":
        return chat_stream_frames(body)
    if provider == "openai_responses" and "output" in body:
        frames = []
        calls = []
        for item in body["output"]:
            if item.get("type") == "message":
                for part in item.get("content", []):
                    if part.get("type") == "output_text":
                        frames.append(sse_frame("response.output_text.delta", {"type": "response.output_text.delta", "delta": part["text"]}))
            elif item.get("type") == "function_call":
                calls.append(item)
        frames.append(sse_frame("response.completed", {"type": "response.completed", "response": {"usage": body.get("usage", {}), "output": calls}}))
        return "".join(frames).encode()
    if provider == "anthropic" and "content" in body:
        usage = dict(body.get("usage", {}))
        output_tokens = usage.pop("output_tokens", 0)
        frames = [sse_frame("message_start", {"type": "message_start", "message": {"usage": usage}})]
        stop = "end_turn"
        for index, block in enumerate(body["content"]):
            if block.get("type") == "tool_use":
                stop = "tool_use"
                frames.append(sse_frame("content_block_start", {"type": "content_block_start", "index": index, "content_block": {
                    "type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}}))
                frames.append(sse_frame("content_block_delta", {"type": "content_block_delta", "index": index, "delta": {
                    "type": "input_json_delta", "partial_json": json.dumps(block.get("input", {}), separators=(",", ":"))}}))
            else:
                frames.append(sse_frame("content_block_start", {"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}))
                frames.append(sse_frame("content_block_delta", {"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": block.get("text", "")}}))
            frames.append(sse_frame("content_block_stop", {"type": "content_block_stop", "index": index}))
        frames.append(sse_frame("message_delta", {"type": "message_delta", "delta": {"stop_reason": body.get("stop_reason", stop)}, "usage": {"output_tokens": output_tokens}}))
        frames.append(sse_frame("message_stop", {"type": "message_stop"}))
        return "".join(frames).encode()
    if provider == "gemini" and "candidates" in body:
        candidates = [{**candidate, "finishReason": candidate.get("finishReason", "STOP")} for candidate in body["candidates"]]
        return sse_frame(None, {**body, "candidates": candidates}).encode()
    return None


class MockState:
    def __init__(self, case):
        self.case = case
        self.requests = []
        self.request_bodies = []  # the same requests as the text they were sent as
        self.request_meta = []
        self.mcp_http_notifications = []
        self.otel_requests = []
        self.otel_event = threading.Event()
        self.lock = threading.Lock()
        self.signals = {}
        self.answered = {}  # how many requests each entry of the case's mock_script answered

    def signal(self, name):
        with self.lock:
            return self.signals.setdefault(name, threading.Event())


class MockHandler(BaseHTTPRequestHandler):
    state: MockState

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        sent = self.rfile.read(length)
        body = json.loads(sent)
        if self.path in ("/v1/mcp", "/v1/mcp-annotated", "/v1/mcp-read-only"):
            method = body.get("method")
            if "id" not in body:
                with self.state.lock:
                    self.state.mcp_http_notifications.append({
                        "method": method,
                        "params": body.get("params", {}),
                    })
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if method == "server/discover":
                result = {"supportedVersions": ["2026-07-28"]}
            elif method == "ping":
                with self.state.lock:
                    notifications = list(self.state.mcp_http_notifications)
                result = {
                    "pong": True,
                    "notifications": notifications,
                    "customHeaderReceived": self.headers.get("X-ISH-Conformance") == "mcp-http",
                }
            elif method == "tools/list":
                result = {"tools": [{"name": "echo", "description": "Echo a value", "inputSchema": {"type": "object"}}]}
                if self.path == "/v1/mcp-annotated":
                    # revision 2026-07-28 allows `x-mcp-header` on a string, integer or boolean only: `ratio` breaks that
                    result = {"tools": [
                        {"name": name, "description": name, "inputSchema": {"type": "object", "properties": {
                            "argument": {"type": kind, "x-mcp-header": "Argument"}}}}
                        for name, kind in (("annotated", "string"), ("invalid", "number"))]}
                elif self.path == "/v1/mcp-read-only":
                    result["tools"][0]["annotations"] = {"readOnlyHint": True}
            elif method == "tools/call":
                value = body.get("params", {}).get("arguments", {}).get("value")
                result = {"content": [{"type": "text", "text": f"http:{value}"}]}
            else:
                result = {}
            response = json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": result}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if self.path.startswith("/v1/refusing/"):  # a provider that takes no request for an hour; not a call of the case's own run
            response = b'{"error":{"message":"too many requests"}}'
            self.send_response(429)
            self.send_header("Content-Type", "application/json")
            self.send_header("Retry-After", "3600")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if b"ish-hang-until-cancelled" in sent:  # a provider that answers only long after its caller has cancelled
            time.sleep(20)
            self.close_connection = True
            return
        if self.path == "/v1/traces":
            with self.state.lock:
                self.state.otel_requests.append({
                    "body": body,
                    "headers": {name.lower(): value for name, value in self.headers.items()},
                })
                self.state.otel_event.set()
            response = b"{}"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        with self.state.lock:
            self.state.requests.append(body)
            self.state.request_bodies.append(sent.decode())
            self.state.request_meta.append({
                "received_at": time.monotonic(),
                "path": self.path,
                "headers": {
                    name.lower(): value
                    for name, value in self.headers.items()
                    if name.lower() in ("content-type", "authorization", "x-api-key", "anthropic-version")
                    or name.lower().startswith("x-")
                },
            })
            call = len(self.state.requests)
        case = self.state.case
        script = case.get("mock_script")
        step = None
        if script:  # a case may script the model endpoint: an entry with "match" answers the requests whose JSON contains that text
            # (so the answer does not depend on how many calls came before); otherwise the `call`-th POST gets script[call - 1] (the last entry repeats)
            text = json.dumps(body)
            if any("match" in entry for entry in script):
                # `times`: the entry answers that many requests, the next one falls through to the entries after it
                with self.state.lock:
                    step = next((entry for index, entry in enumerate(script) if entry.get("match") and entry["match"] in text
                                 and self.state.answered.get(index, 0) < entry.get("times", float("inf"))), None)
                    if step is not None:
                        index = next(index for index, entry in enumerate(script) if entry is step)
                        self.state.answered[index] = self.state.answered.get(index, 0) + 1
            else:
                step = script[min(call, len(script)) - 1]
        if step is not None:
            # `wait_for_signal`: the answer waits (30 s at most) until the runner has sent GET <mock>/__signal/<name>, so a
            # case can hold a model answer until something else has happened.
            if step.get("wait_for_signal") and not self.state.signal(step["wait_for_signal"]).wait(timeout=30):
                self.send_error(504, f"signal {step['wait_for_signal']} never came")
                return
            status = step.get("status", 200)
            if "sse" in step:
                # `sse`: these Server-Sent Events, as they are ([event name or null, data]), for a stream that breaks off.
                response = "".join(sse_frame(name, data) for name, data in step["sse"]).encode()
                self.send_response(status)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                self.wfile.write(response)
                return
            if "repeats" in step:
                # `repeats`: `$repeated` in the body is the first text of the request that matches (the model names something ish made up)
                found = re.search(step["repeats"], text)
                step = {**step, "body": json.loads(json.dumps(step["body"]).replace("$repeated", found.group() if found else ""))}
            provider = step.get("provider") or case.get("provider", "openai_chat")  # a step may answer for another provider than the case's
            streamed = stream_frames(provider, step["body"]) if wants_stream(provider, self.path, body) and status == 200 else None
            response = streamed if streamed is not None else json.dumps(step["body"]).encode()
            self.send_response(status)
            self.send_header("Content-Type", "text/event-stream" if streamed is not None else "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if case["kind"] == "speculative_prefetch":
            if body.get("model") == "draft-model":
                message = {"role": "assistant", "content": None, "tool_calls": [{
                    "id": "conformance-draft-read", "type": "function",
                    "function": {"name": "read_metrics", "arguments": "{}"},
                }]}
            else:
                message = {"role": "assistant", "content": "primary answer"}
            reply = {"choices": [{"message": message}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}
            streamed = stream_frames("openai_chat", reply) if body.get("stream") else None
            response = streamed if streamed is not None else json.dumps(reply).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if streamed is not None else "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if case["kind"] == "model_decisions_api":
            if case.get("retry_failures", 0) >= call:
                response = b"{\"error\":{\"message\":\"temporary unavailable\"}}"
                self.send_response(500)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                try:
                    self.wfile.write(response)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                return
            if case.get("response_delay_seconds"):
                time.sleep(case["response_delay_seconds"])
            provider = case["provider"]
            provider = {"claude": "anthropic", "typesafe": "jev"}.get(provider, provider)
            answers = {"is_open": True, "priority": "high", "severity": "critical"}
            if provider == "anthropic":
                body = {
                    "content": [{"type": "tool_use", "name": "submit_decisions", "input": answers}],
                    "usage": {"input_tokens": 9, "output_tokens": 3},
                }
            elif provider == "gemini":
                body = {
                    "candidates": [{"content": {"parts": [{"text": json.dumps(answers, separators=(",", ":"))}]}}],
                    "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 3},
                }
            elif provider in ("jev", "typesafe"):
                body = {
                    "answers": {
                        "is_open": {"noul": True},
                        "priority": {"choice": "high"},
                        "severity": {"score": "critical"},
                    },
                    "usage": {"input_tokens": 9, "output_tokens": 3},
                }
            else:
                body = {
                    "answers": [
                        {"name": "is_open", "probability": True, "confidence": 0.95},
                        {"name": "priority", "choice": "high", "confidence": 0.7,
                         "probabilities": [
                             {"value": "high", "probability": 0.7},
                             {"value": "low", "probability": 0.3},
                         ]},
                        {"name": "severity", "score": "critical"},
                    ],
                    "usage": {"input_tokens": 9, "output_tokens": 3},
                }
            response = json.dumps(body, separators=(",", ":")).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            try:
                self.wfile.write(response)
            except (BrokenPipeError, ConnectionResetError):
                pass
            return
        definition_tools = (case.get("agent_definition") or {}).get("tools") or []
        if definition_tools and case["kind"] in DEFINITION_TOOL_CALL_KINDS and call == 1:
            # The first model answer of a definition case calls the first declared tool, so the run has a tool turn before `done`.
            tool_call = {"id": "conformance-definition-tool", "type": "function",
                         "function": {"name": definition_tools[0]["name"], "arguments": '{"city":"x"}'}}
            if body.get("stream"):
                frames = [
                    "data: " + json.dumps({"choices": [{"delta": {"tool_calls": [{"index": 0, **tool_call}]}}]}, separators=(",", ":")) + "\n\n",
                    'data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}\n\n',
                    "data: [DONE]\n\n",
                ]
                response = "".join(frames).encode()
                content_type = "text/event-stream"
            else:
                response = json.dumps({"choices": [{"message": {"role": "assistant", "content": None, "tool_calls": [tool_call]}, "finish_reason": "tool_calls"}],
                                       "usage": {"prompt_tokens": 3, "completion_tokens": 2}}, separators=(",", ":")).encode()
                content_type = "application/json"
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if case["kind"] in ("provider_streaming", "agent_checkpoint_stream"):  # the kinds whose answer is the streamed text "stream-ok"
            provider = case.get("provider", "openai_chat")
            if provider == "anthropic":
                frames = [
                    'event: message_start\ndata: {"type":"message_start","message":{"usage":{"input_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}\n\n',
                    'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"stream-"}}\n\n',
                    'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}\n\n',
                    'event: message_delta\ndata: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}\n\n',
                    'event: message_stop\ndata: {"type":"message_stop"}\n\n',
                ]
            elif provider == "gemini":
                frames = [
                    'data: {"candidates":[{"content":{"parts":[{"text":"stream-"}]}}]}\n\n',
                    'data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}\n\n',
                ]
            elif provider == "openai_responses":
                frames = [
                    'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"stream-"}\n\n',
                    'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"ok"}\n\n',
                    'event: response.completed\ndata: {"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}\n\n',
                ]
            else:
                frames = [
                    'data: {"choices":[{"delta":{"content":"stream-"}}]}\n\n',
                    'data: {"choices":[{"delta":{"content":"ok"}}]}\n\n',
                    'data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}\n\n',
                    'data: [DONE]\n\n',
                ]
            response = "".join(frames).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        should_retry = (
            case["kind"] == "provider_retry" and call <= case.get("retry_failures", 3)
        ) or (
            case["kind"] == "provider_cascade_fallback" and call == 1
        )
        if should_retry:
            response = b"{\"error\":{\"message\":\"temporary unavailable\"}}"
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            if case.get("retry_after_seconds") is not None:
                self.send_header("Retry-After", str(case["retry_after_seconds"]))
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if case["kind"] == "provider_cascade_exhaustion":
            response = b"{\"error\":{\"message\":\"all providers unavailable\"}}"
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
            return
        if case["kind"] in ("agent_checkpoint", "agent_checkpoint_stream"):
            message = {"role": "assistant", "content": "ok"}
        elif case["kind"] == "plan_agent_tool" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-plan-update", "type": "function",
                "function": {"name": "update_plan", "arguments": '{"steps":[{"id":"inspect","title":"Inspect","status":"completed","notes":"evidence checked"},{"id":"implement","title":"Implement","status":"in_progress","notes":"patch pending"}]}'}},
            ]}
        elif case["kind"] == "plan_agent_tool":
            message = {"role": "assistant", "content": "Plan updated and verified."}
        elif case["kind"] == "provider_tool_call" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-provider-tool", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"via-provider"}'},
            }]}
        elif case["kind"] == "tool_number_kinds" and call == 1:
            # The literals a provider wrote, exactly. A whole number written with a fraction part (150.0) is not part of the shared check:
            # a JavaScript number cannot tell it from 150, so the TypeScript SDK cannot report its kind.
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-number-kinds", "type": "function",
                "function": {"name": "echo", "arguments": case["model_arguments"]},
            }]}
        elif case["kind"] == "tool_number_kinds":
            message = {"role": "assistant", "content": "Numbers observed."}
        elif case["kind"] == "approved_action_tool" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-approved-action", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"approved"}'},
            }]}
        elif case["kind"] == "approved_action_tool":
            message = {"role": "assistant", "content": "Approved action completed."}
        elif case["kind"] == "context_result_publication" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-context-publication", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"publish-me"}'},
            }]}
        elif case["kind"] == "context_result_publication":
            message = {"role": "assistant", "content": "Publication verified."}
        elif case["kind"] == "tool_metadata_batch" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [
                {"id": "conformance-metadata-a", "type": "function",
                 "function": {"name": "metadata_a", "arguments": '{"value":"a"}'}},
                {"id": "conformance-metadata-b", "type": "function",
                 "function": {"name": "metadata_b", "arguments": '{"value":"b"}'}},
            ]}
        elif case["kind"] == "tool_metadata_batch":
            message = {"role": "assistant", "content": "Tool metadata verified."}
        elif case["kind"] in ("skill_tool_activation", "skill_tool_roundtrip") and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-skill-first", "type": "function",
                "function": ({"name": "search_skills", "arguments": '{"query":"incident","limit":5}'}
                             if case["kind"] == "skill_tool_roundtrip" else
                             {"name": "activate_skill", "arguments": '{"name":"incident-review"}'}),
            }]}
        elif case["kind"] == "skill_bundle_tool_activation" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-bundle-activate", "type": "function",
                "function": {"name": "activate_skill", "arguments": '{"name":"incident-review"}'},
            }]}
        elif case["kind"] == "skill_bundle_tool_activation" and call == 2:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-bundle-tool", "type": "function",
                "function": {"name": "review_document", "arguments": '{"case_id":"case-17"}'},
            }]}
        elif case["kind"] == "skill_bundle_tool_activation":
            message = {"role": "assistant", "content": "Bundle tool worked."}
        elif case["kind"] == "skill_tool_roundtrip" and call == 2:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-skill-read", "type": "function",
                "function": {"name": "read_skill", "arguments": '{"name":"incident-review"}'},
            }]}
        elif case["kind"] == "skill_tool_roundtrip" and call == 3:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-skill-reference", "type": "function",
                "function": {"name": "read_skill", "arguments": '{"name":"field-guide","file_path":"references/trace.md"}'},
            }]}
        elif case["kind"] == "skill_tool_roundtrip" and call == 4:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-skill-activate", "type": "function",
                "function": {"name": "activate_skill", "arguments": '{"name":"incident-review"}'},
            }]}
        elif (case["kind"] == "tool_array_strategies" and call in (1, 2)) or (
            case["kind"] == "tool_array_zip_unequal" and call == 1
        ):
            is_zip = call == 1
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-array-zip" if is_zip else "conformance-array-cartesian",
                "type": "function",
                "function": {
                    "name": "zip_pairs" if is_zip else "cartesian_pairs",
                    "arguments": ('{"left":["L1","L2","L3"],"right":["R1","R2"]}'
                                   if case["kind"] == "tool_array_zip_unequal" else
                                   '{"left":["L1","L2"],"right":["R1","R2"]}') if is_zip else
                                 '{"left":["L1","L2"],"right":["R1","R2","R3"]}',
                },
            }]}
        elif case["kind"] == "tool_array_empty" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-array-empty",
                "type": "function",
                "function": {
                    "name": "zip_pairs",
                    "arguments": '{"left":[],"right":["R1"]}',
                },
            }]}
        elif case["kind"] == "tool_array_invalid_strategy" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-array-invalid-strategy", "type": "function",
                "function": {"name": "invalid_pairs",
                             "arguments": '{"left":["L1","L2"],"right":["R1","R2"]}'},
            }]}
        elif case["kind"] == "tool_errors" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-tool-error", "type": "function",
                "function": {"name": "failing_lookup", "arguments": '{"value":"bad"}'},
            }]}
        elif case["kind"] in ("tool_array_fanout", "tool_array_fanout_limit") and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-array-fanout", "type": "function",
                "function": {"name": "batch_lookup", "arguments": '{"items":["A-17","B-29"]}'},
            }]}
        elif case["kind"] == "memory_store" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-memory-persist", "type": "function",
                "function": {"name": "persist_memory", "arguments": '{"key":"model-note","content":"Stored by agent"}'},
            }]}
        elif case["kind"] == "memory_store" and call == 2:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-memory-recall", "type": "function",
                "function": {"name": "recall_memory", "arguments": '{"query":"quartz ledger invoice","scope":"project"}'},
            }]}
        elif case["kind"] == "memory_store":
            message = {"role": "assistant", "content": "Memory recalled: Quartz ledger invoice INV-42."}
        elif case["kind"] in ("tool_input_guardrail", "tool_input_guardrail_denied_command", "tool_output_guardrail"):
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-guardrail-call", "type": "function",
                "function": {"name": "echo", "arguments": json.dumps(case.get("guardrail_tool_arguments", {"value":"blocked-secret"}), separators=(",", ":"))},
            }]}
        elif case["kind"] == "literal_argument_sanitization" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-literal-sanitization", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"ticket=ISH-7731"}'},
            }]}
        elif case["kind"] == "data_policy_handle_attachment" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-data-policy-handle", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"$SOURCE_DATA:customer_record"}'},
            }]}
        elif case["kind"] == "data_policy_handle_attachment":
            message = {"role": "assistant", "content": "done"}
        elif case["kind"] in ("object_table_handle_resolution", "object_table_binary_reference_resolution", "blob_table_reference_resolution") and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-object-table-reference", "type": "function",
                "function": {"name": "echo", "arguments": json.dumps({
                    "value": case.get("object_table_reference", case.get("blob_reference"))
                }, separators=(",", ":"))},
            }]}
        elif case["kind"] in ("object_table_handle_resolution", "object_table_binary_reference_resolution", "blob_table_reference_resolution"):
            message = {"role": "assistant", "content": "ok"}
        elif case["kind"] in ("known_secret_masking", "secret_masker_attachment") and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-known-secret", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"private-token-456"}'},
            }]}
        elif case["kind"] in ("known_secret_masking", "secret_masker_attachment"):
            message = {"role": "assistant", "content": "done"}
        elif case["kind"] == "sovereign_secret_masking" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-sovereign-secret", "type": "function",
                "function": {"name": "echo", "arguments": '{"value":"private-token-456"}'},
            }]}
        elif case["kind"] == "sovereign_secret_masking":
            message = {"role": "assistant", "content": "done"}
        elif case["kind"] == "host_subagent_callback" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-host-subagent-call", "type": "function",
                "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Inspect the shared API."}'},
            }]}
        elif case["kind"] == "host_subagent_callback":
            message = {"role": "assistant", "content": "unexpected extra model turn"}
        elif case["kind"] == "host_subagent_normalized_arguments" and call == 1:
            # Legacy aliases: Rust must hand the host the normalised `subagent_name`/`prompt` fields.
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-host-subagent-alias", "type": "function",
                "function": {"name": "task", "arguments": json.dumps({
                    "subagent_type": "reviewer", "description": "Inspect the shared API.", "context": "ticket T-42",
                }, separators=(",", ":"))},
            }]}
        elif case["kind"] == "host_subagent_unknown_name" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-host-subagent-unknown", "type": "function",
                "function": {"name": "task", "arguments": '{"subagent_name":"missing","prompt":"x"}'},
            }]}
        elif case["kind"] == "host_subagent_unknown_name":
            message = {"role": "assistant", "content": "recovered"}
        elif case["kind"] == "host_subagent_nested_depth" and call == 1:
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-host-subagent-nested", "type": "function",
                "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Inspect the shared API."}'},
            }]}
        elif case["kind"] == "host_subagent_nested_depth":
            message = {"role": "assistant", "content": "done"}
        elif case["kind"] == "portable_subagent_defaults" and body.get("model") == "gpt-4.1":
            message = {"role": "assistant", "content": None, "tool_calls": [{"id": "conformance-default-subagent-call", "type": "function", "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Review the source evidence."}'}}]}
        elif case["kind"] == "portable_subagent_depth" and body.get("model") == "parent-test-model":
            if call == 1:
                message = {"role": "assistant", "content": None, "tool_calls": [{
                    "id": "conformance-context-tool-call", "type": "function",
                    "function": {"name": "blackboard", "arguments": '{"action":"list"}'},
                }]}
            else:
                message = {"role": "assistant", "content": None, "tool_calls": [{
                    "id": "conformance-parent-subagent-call", "type": "function",
                    "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Review invoice_data"}'},
                }]}
        elif case["kind"] == "portable_subagent_nested" and body.get("model") == "parent-test-model":
            if call == 1:
                message = {"role": "assistant", "content": None, "tool_calls": [{
                    "id": "conformance-context-tool-call", "type": "function",
                    "function": {"name": "blackboard", "arguments": '{"action":"list"}'},
                }]}
            else:
                message = {"role": "assistant", "content": None, "tool_calls": [{
                    "id": "conformance-parent-subagent-call", "type": "function",
                    "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Review invoice_data"}'},
                }]}
        elif case["kind"] in ("portable_subagent_nested", "portable_subagent_depth") and body.get("model") == "child-test-model":
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-nested-subagent-call", "type": "function",
                "function": {"name": "task", "arguments": '{"subagent_name":"verifier","prompt":"Verify invoice_data"}'},
            }]}
        elif case["kind"] == "portable_subagent_depth" and body.get("model") == "grandchild-test-model":
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-depth-boundary-call", "type": "function",
                "function": {"name": "task", "arguments": '{"subagent_name":"auditor","prompt":"Audit invoice_data"}'},
            }]}
        elif case["kind"] == "implicit_context" and call in (1, 3):
            tool_name = "write_context" if call == 1 else "read_context"
            arguments = '{"key":"persisted","value":"conformance-value"}' if call == 1 else '{"key":"persisted"}'
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": f"conformance-implicit-context-{call}", "type": "function",
                "function": {"name": tool_name, "arguments": arguments},
            }]}
        elif case["kind"] == "implicit_context" and call == 2:
            message = {"role": "assistant", "content": "First run complete."}
        elif case["kind"] == "implicit_context":
            message = {"role": "assistant", "content": "Second run complete."}
        elif case["kind"] == "portable_subagent_nested":
            message = {"role": "assistant", "content": "Grandchild verified invoice_data."}
        elif case["kind"] in ("portable_subagent", "portable_subagent_tool_allowlist", "portable_subagent_defaults") and body.get("model") == "gpt-4.1":
            message = {
                "role": "assistant",
                "content": None,
                "tool_calls": [{
                    "id": "conformance-subagent-call",
                    "type": "function",
                    "function": {"name": "task", "arguments": '{"subagent_name":"reviewer","prompt":"Review the source evidence."}'},
                }],
            }
        elif case["kind"] in ("portable_subagent", "portable_subagent_tool_allowlist", "portable_subagent_defaults"):
            message = {"role": "assistant", "content": "Child result verified."}
        elif case["kind"] == "source_register_resolution" and call == 1:
            arguments = {"value": "$SOURCE_DATA:producer"}
            worker_id = case.get("agent_options", {}).get("worker_id")
            if worker_id is not None:
                arguments["worker_id"] = worker_id
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "conformance-source-register-call", "type": "function",
                "function": {"name": "echo", "arguments": json.dumps(arguments, separators=(",", ":"))},
            }]}
        elif case["kind"] == "source_register_resolution":
            message = {"role": "assistant", "content": "ok"}
        elif case["kind"] == "tool_lifecycle" and call == 1:
            message = {
                "role": "assistant",
                "content": None,
                "tool_calls": [{
                    "id": "conformance-call-1",
                    "type": "function",
                    "function": {"name": "echo", "arguments": '{"value":"from-model"}'},
                }],
            }
        elif case["kind"] in ("structured_output", "structured_output_terminal_invalid"):
            content = '{"answer":42}' if call == 1 or case["kind"] == "structured_output_terminal_invalid" else '{"answer":"ok"}'
            message = {"role": "assistant", "content": content}
        elif case["kind"] in ("structured_output_valid", "structured_output_schema_shape", "output_guardrail"):
            message = {"role": "assistant", "content": case.get("model_response", '{"answer":"ok"}')}
        elif case["kind"] in ("artifact_barrier", "artifact_barrier_complete"):
            message = {"role": "assistant", "content": "Done."}
        elif case["kind"] == "circuit_breaker":
            message = ({"role": "assistant", "content": "Circuit breaker acknowledged."} if call == 4 else {
                "role": "assistant", "content": "Retrying query.", "tool_calls": [{
                    "id": f"conformance-retry-{call}", "type": "function",
                    "function": {"name": "flaky_query", "arguments": '{"query":"stuck_key"}'},
                }],
            })
        else:
            content = "model-original" if case["kind"] == "model_lifecycle" else (
                "done" if case["kind"] == "tool_lifecycle" else
                "Skill context applied." if case["kind"] in ("skill_tool_activation", "skill_tool_roundtrip") else
                "ok"
            )
            message = {"role": "assistant", "content": content}
        if case["kind"] in ("provider_cascade_fallback", "provider_inference"):
            request_path = self.state.request_meta[call - 1]["path"]
            provider = "anthropic" if request_path.endswith("/messages") else "openai_chat"
        else:
            provider = case.get("provider", "openai_chat")
        if case["kind"] == "provider_tool_call" and provider == "openai_responses":
            response_body = ({
                "output": [{"type": "function_call", "call_id": "conformance-provider-tool",
                            "name": "echo", "arguments": '{"value":"via-provider"}'}],
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
            } if call == 1 else {
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
            })
        elif case["kind"] == "provider_tool_call" and provider == "anthropic":
            response_body = ({
                "content": [{"type": "tool_use", "id": "conformance-provider-tool", "name": "echo", "input": {"value": "via-provider"}}],
                "stop_reason": "tool_use", "usage": {"input_tokens": 3, "output_tokens": 2},
            } if call == 1 else {
                "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 3, "output_tokens": 2},
            })
        elif case["kind"] == "provider_tool_call" and provider == "gemini":
            response_body = ({
                "candidates": [{"content": {"parts": [{"functionCall": {"name": "echo", "args": {"value": "via-provider"}}}]}}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5},
            } if call == 1 else {
                "candidates": [{"content": {"parts": [{"text": "ok"}]}}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5},
            })
        elif provider == "openai_responses":
            response_body = {
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
            }
        elif provider == "anthropic":
            response_body = {
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 3, "output_tokens": 2},
            }
        elif provider == "gemini":
            response_body = {
                "candidates": [{"content": {"parts": [{"text": "ok"}]}}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5},
            }
        else:
            response_body = {
                "choices": [{"message": message}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2},
            }
        if case.get("cached_prompt_tokens") and provider == "openai_chat":
            response_body.setdefault("usage", {})["prompt_tokens_details"] = {
                "cached_tokens": case["cached_prompt_tokens"],
            }
        if case.get("cache_write_tokens") and provider == "anthropic":
            response_body["usage"] = {
                "input_tokens": 2,
                "cache_creation_input_tokens": case["cache_write_tokens"],
                "output_tokens": 2,
            }
        delay = case.get("mock_delay_seconds", 0)
        if delay:
            time.sleep(delay)
        failed = case["kind"] == "provider_failure"
        streamed = stream_frames(provider, response_body) if wants_stream(provider, self.path, body) and not failed else None
        response = streamed if streamed is not None else json.dumps(response_body).encode()
        self.send_response(500 if failed else 200)
        self.send_header("Content-Type", "text/event-stream" if streamed is not None else "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)

    def do_GET(self):
        if self.path.startswith("/v1/__signal/"):
            # A runner tells the mock that something happened; a scripted answer with `wait_for_signal` waits for it.
            self.state.signal(self.path[len("/v1/__signal/"):]).set()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"{}")
            return
        if self.path != "/v1/__wait_for_otel":
            self.send_error(404)
            return
        if not self.state.otel_event.wait(timeout=10):
            self.send_error(504, "Timed out waiting for OTLP export")
            return
        with self.state.lock:
            response = json.dumps({"requests": self.state.otel_requests}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)

    def log_message(self, *_args):
        pass


def start_mock(case):
    state = MockState(case)
    handler = type("CaseMockHandler", (MockHandler,), {"state": state})
    server = FastThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    # ``shutdown`` waits for serve_forever's internal event. If it is called
    # before serve_forever clears that event, Python 3.9 can wait forever.
    # Wait until the serving loop has entered before returning the server.
    deadline = time.monotonic() + 5
    while server._BaseServer__is_shut_down.is_set():
        if time.monotonic() >= deadline:
            raise RuntimeError("mock server failed to enter serve_forever")
        time.sleep(0.001)
    return server, state, f"http://127.0.0.1:{server.server_port}/v1"


def use_hooked_library():
    """For the sweeps: every SDK, Rust's own runner included, runs on ish-core with the test hooks, built into folders of its own."""
    global HOOKED, SDK_LIB, RUST_RUNNER_TARGET_DIR
    HOOKED = True
    SDK_LIB = hooked_library.build()
    RUST_RUNNER_TARGET_DIR = hooked_library.TARGET_DIR / "rust-runner"
    os.environ["ISH_NATIVE_LIBRARY"] = str(SDK_LIB)


def features(base=""):
    """The `--features` arguments of a cargo build of this process: `base`, and the hooks' feature after use_hooked_library."""
    names = [name for name in (base, hooked_library.FEATURE if HOOKED else "") if name]
    return ["--features", ",".join(names)] if names else []


def rust_runner_without_server():
    """The Rust runner linked against ish-core without its `server` feature (same sources, `--no-default-features --features wasm,native-tls`:
    the TLS stack stays, as in a default build)."""
    exe_name = "ish_conformance_runner.exe" if os.name == "nt" else "ish_conformance_runner"
    target_dir = RUST_RUNNER_TARGET_DIR
    binary = target_dir / "release" / exe_name
    variant = binary.with_name(binary.stem + "_without_server" + binary.suffix)
    manifest = HERE / "rust" / "Cargo.toml"
    newest = max((p.stat().st_mtime for p in [*HERE.joinpath("rust", "src").rglob("*.rs"), *ROOT.joinpath("crates").rglob("*.rs"), manifest] if p.is_file()), default=0.0)
    if not variant.exists() or variant.stat().st_mtime < newest:
        _tool_run(["cargo", "build", "--release", "--locked", "--manifest-path", str(manifest), "--target-dir", str(target_dir),
                   "--no-default-features", *features("wasm,native-tls")], cwd=ROOT, check=True)
        shutil.copy2(binary, variant)
        binary.unlink()  # the default runner is rebuilt (cached dependencies) the next time it is asked for
    return variant


def rust_runner_with_hooks():
    """The Rust runner linked against ish-core with the test hooks, as the library the other SDKs load for `library: with_hooks`."""
    target_dir = hooked_library.TARGET_DIR / "rust-runner"
    _tool_run(["cargo", "build", "--release", "--locked", "--manifest-path", str(HERE / "rust" / "Cargo.toml"),
               "--target-dir", str(target_dir), "--features", hooked_library.FEATURE], cwd=ROOT, check=True)
    return target_dir / "release" / ("ish_conformance_runner.exe" if os.name == "nt" else "ish_conformance_runner")


def command_for(sdk, case=None):
    if sdk == "rust" and case is not None and case.get("library") == "without_server":
        return [str(rust_runner_without_server())]
    if sdk == "rust" and case is not None and case.get("library") == "with_hooks" and not HOOKED:
        return [str(rust_runner_with_hooks())]
    if sdk in PREBUILT_COMMANDS:
        return PREBUILT_COMMANDS[sdk]
    if sdk == "rust":
        exe_name = "ish_conformance_runner.exe" if os.name == "nt" else "ish_conformance_runner"
        manifest = HERE / "rust" / "Cargo.toml"
        target_dir = RUST_RUNNER_TARGET_DIR
        binary = target_dir / "release" / exe_name
        # The runner statically links ish-core, whose ABI operation catalog is
        # embedded with include_str!. Track the schema, sources and dependency
        # resolution so a schema- or lockfile-only change rebuilds the runner.
        rust_inputs = [
            *HERE.joinpath("rust", "src").rglob("*.rs"),
            *ROOT.joinpath("crates").rglob("*.rs"),
            *ROOT.joinpath("crates").rglob("Cargo.toml"),
            manifest,
            manifest.with_name("Cargo.lock"),
            ROOT / "Cargo.toml",
            ROOT / "crates" / "ish-core" / "schemas" / "operation-schemas.json",
        ]
        latest_input = max((path.stat().st_mtime for path in rust_inputs if path.is_file()), default=0.0)
        if not binary.exists() or binary.stat().st_mtime < latest_input:
            _tool_run(
                [
                    "cargo",
                    "build",
                    "--release",
                    "--locked",
                    "--manifest-path",
                    str(manifest),
                    "--target-dir",
                    str(target_dir),
                    *features(),
                ],
                cwd=ROOT,
                check=True,
            )
        return [str(binary)]
    if sdk == "python":
        # Run in the SDK's virtual environment so conformance depends on the SDK
        # setup, not on the interpreter that launched this matrix. The SDK loads
        # the shared C library through ISH_NATIVE_LIBRARY (see run_one).
        venv_python = ROOT / "sdks" / "python" / ".venv" / (
            "Scripts/python.exe" if os.name == "nt" else "bin/python"
        )
        interpreter = venv_python if venv_python.is_file() else Path(sys.executable)
        return [str(interpreter), str(HERE / "runners" / "python.py")]
    if sdk == "typescript":
        return ["node", str(HERE / "runners" / "typescript.mjs")]
    if sdk == "csharp":
        return ["dotnet", str(ROOT / "sdks" / "csharp" / "conformance" / "bin" / "Release" / "net10.0" / "Conformance.dll")]
    if sdk == "java":
        classpath = JAVA_CLASSPATH_FILE
        if classpath is None:
            raise RuntimeError("the Java runner is not prepared: prepare_managed_runners writes the classpath file this command reads")
        entries = [str(ROOT / "sdks" / "java" / "conformance" / "target" / "classes"),
                   str(ROOT / "sdks" / "java" / "target" / "classes"),
                   classpath.read_text(encoding="utf-8").strip()]
        # The runner prints UTF-8 JSON; Java otherwise encodes redirected stdout with the
        # platform code page (cp1252 on Windows), which turns non-ASCII text into "?".
        return ["java", "--enable-native-access=ALL-UNNAMED", "-Dstdout.encoding=UTF-8", "-Dstderr.encoding=UTF-8",
                "-cp", os.pathsep.join(entries),
                "io.github.ishharness.conformance.ConformanceRunner"]
    if sdk == "go":
        exe_name = "ish_go_conformance_runner.exe" if os.name == "nt" else "ish_go_conformance_runner"
        go_dir = ROOT / "sdks" / "go"
        binary = ROOT / "target" / "release" / exe_name
        go_sources = list(go_dir.rglob("*.go"))
        latest_mtime = max((p.stat().st_mtime for p in go_sources), default=0.0)
        if not binary.exists() or binary.stat().st_mtime < latest_mtime:
            go_bin = shutil.which("go") or next(
                (candidate for candidate in ("/opt/homebrew/bin/go", "/usr/local/go/bin/go") if Path(candidate).is_file()),
                None,
            )
            if not go_bin:
                raise RuntimeError("Unable to locate the Go compiler; ensure `go` is on PATH.")
            _tool_run(
                [go_bin, "build", "-o", str(binary), "./cmd/conformance"],
                cwd=go_dir,
                check=True,
            )
        return [str(binary)]
    raise ValueError(sdk)


def new_java_classpath_file():
    """A new empty file, private to this run, for the Java dependency classpath; it is removed when the run ends.
    A fixed name in the shared temp directory would be one file for every run and every user of the machine."""
    global JAVA_CLASSPATH_FILE
    handle, name = tempfile.mkstemp(prefix="ish-conformance-java-classpath-", suffix=".txt")
    os.close(handle)
    JAVA_CLASSPATH_FILE = Path(name)
    atexit.register(JAVA_CLASSPATH_FILE.unlink, missing_ok=True)
    return JAVA_CLASSPATH_FILE


def prepare_managed_runners(sdks):
    """Compile managed-language conformance runners once before the case loop."""
    if "csharp" in sdks:
        _tool_run(
            ["dotnet", "build", "-c", "Release", "-v", "q", "--nologo",
             str(ROOT / "sdks" / "csharp" / "conformance" / "Conformance.csproj")],
            cwd=ROOT,
            check=True,
            env={**os.environ, "DOTNET_ROLL_FORWARD": os.environ.get("DOTNET_ROLL_FORWARD", "Major")},
        )
        PREBUILT_COMMANDS["csharp"] = command_for("csharp")
    if "java" in sdks:
        if not os.environ.get("JAVA_HOME"):
            java_homes = [
                Path("/opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home"),
                Path("/opt/homebrew/opt/openjdk@25/libexec/openjdk.jdk/Contents/Home"),
                Path("/usr/local/opt/openjdk/libexec/openjdk.jdk/Contents/Home"),
                Path("/usr/local/opt/openjdk@25/libexec/openjdk.jdk/Contents/Home"),
            ]
            java_home = next((path for path in java_homes if (path / "bin" / "java").is_file()), None)
            if java_home is not None:
                os.environ["JAVA_HOME"] = str(java_home)
                os.environ["PATH"] = str(java_home / "bin") + os.pathsep + os.environ.get("PATH", "")
        classpath = new_java_classpath_file()
        _tool_run(
            ["mvn", "-q", "-f", str(ROOT / "sdks" / "java" / "pom.xml"),
             "compile", "dependency:build-classpath",
             f"-Dmdep.outputFile={classpath}", "-Dmdep.includeScope=runtime"],
            cwd=ROOT,
            check=True,
        )
        # The conformance runner is plain source in sdks/java/conformance/src (not part of the Maven artifact).
        runner_out = ROOT / "sdks" / "java" / "conformance" / "target" / "classes"
        shutil.rmtree(runner_out, ignore_errors=True)
        runner_out.mkdir(parents=True)
        sources = sorted(str(p) for p in (ROOT / "sdks" / "java" / "conformance" / "src").rglob("*.java"))
        runner_classpath = os.pathsep.join([str(ROOT / "sdks" / "java" / "target" / "classes"),
                                            classpath.read_text(encoding="utf-8").strip()])
        _tool_run(["javac", "-proc:none", "-d", str(runner_out), "-cp", runner_classpath, *sources],
                       cwd=ROOT, check=True)
        PREBUILT_COMMANDS["java"] = command_for("java")


def otel_telemetry_view(results):
    """The `otel_exporter_telemetry` result: the spans the typed exporter kept (clock noise removed, attribute order fixed),
    and what the mock collector received over HTTP, reduced to the request count, content type, custom header, service name and
    the first span."""
    requests = results["collector_requests"]
    request = requests[0]
    resource = request["body"]["resourceSpans"][0]
    spans = resource["scopeSpans"][0]["spans"]
    service = next((item["value"].get("stringValue") for item in resource["resource"]["attributes"]
                    if item["key"] == "service.name"), None)
    return {
        "standard_spans": normalize_otel_spans(results["standard_spans"]),
        "genai_spans": normalize_otel_spans(results["genai_spans"]),
        "network_export": {
            "request_count": len(requests),
            "content_type": request["headers"].get("content-type", "").split(";")[0],
            "custom_header": request["headers"].get("x-conformance-export"),
            "service_name": service,
            "span_count": len(spans),
            "span_name": spans[0].get("name"),
        },
    }


def normalize_for_cross_sdk_comparison(value):
    """Ignore per-process identifiers (secret markers, the ephemeral port of each SDK's own mock server) during semantic comparison."""
    if isinstance(value, str):
        value = re.sub(r"\[SECRET:[0-9a-fA-F]+\]", "[SECRET:<id>]", value)
        return re.sub(r"\b127\.0\.0\.1:\d+", "127.0.0.1:<port>", value)
    if isinstance(value, list):
        return [normalize_for_cross_sdk_comparison(item) for item in value]
    if isinstance(value, dict):
        # Provider usage latency is observational runtime metadata, not part of
        # the semantic output. Each SDK samples it independently even against
        # the same deterministic mock response.
        return {
            key: normalize_for_cross_sdk_comparison(item)
            for key, item in value.items()
            if key != "latency_ms"
        }
    return value


GENERATED_ID = re.compile(r"\b(?:(call)_[0-9a-f]{24}|(job)_[0-9a-f]{8})\b")


def number_generated_call_ids(value):
    """Replaces each id Rust generated at random (a tool-call id: `call_` and 24 hex digits, given to a call whose provider
    sent no id or a repeated one; a fleet job id: `job_` and 8 hex digits) by `<prefix>_<n>`, n counting the distinct ids of
    that prefix in a fixed walk (object members in key order), so SDKs compare equal when they used the same generated id in
    the same places: an assistant tool call and its tool result still match."""
    numbers: dict[str, str] = {}
    counts: dict[str, int] = {}

    def number(match):
        found = match.group(0)
        if found not in numbers:
            prefix = match.group(1) or match.group(2)
            counts[prefix] = counts.get(prefix, 0) + 1
            numbers[found] = f"{prefix}_<{counts[prefix]}>"
        return numbers[found]

    def walk(item):
        if isinstance(item, str):
            return GENERATED_ID.sub(number, item)
        if isinstance(item, list):
            return [walk(entry) for entry in item]
        if isinstance(item, dict):
            return {key: walk(item[key]) for key in sorted(item)}
        return item

    return walk(value)


WALL_CLOCK_MEMBERS = ("latency_ms",)


def mask_wall_clock(value):
    """Replaces the wall-clock members of an operation_sequence answer by `<non-negative number>`: their value differs from run to run, so a case
    can only assert that the member is there and a non-negative number (a missing, null or negative one stays and fails the comparison)."""
    if isinstance(value, dict):
        for key, item in value.items():
            if key in WALL_CLOCK_MEMBERS and isinstance(item, (int, float)) and not isinstance(item, bool) and item >= 0:
                value[key] = "<non-negative number>"
            else:
                mask_wall_clock(item)
    elif isinstance(value, list):
        for item in value:
            mask_wall_clock(item)


def mask_case_folder(value, folder):
    """Puts `<case folder>` in place of the case's own folder where a string of an operation_sequence answer begins with it, and `/` between the
    names below it, so a case can state the paths an operation answers with: `$case:storage_path` of a payload, the other way round."""
    if isinstance(value, dict):
        return {key: mask_case_folder(item, folder) for key, item in value.items()}
    if isinstance(value, list):
        return [mask_case_folder(item, folder) for item in value]
    if isinstance(value, str):
        # ish answers with the real path: a system's temporary folder may be a link
        for spelling in (os.path.realpath(folder), str(folder)):
            if value == spelling or value.startswith((spelling + os.sep, spelling + "/")):
                return "<case folder>" + value[len(spelling):].replace(os.sep, "/")
    return value


UNKNOWN_SESSION = re.compile(r"(unknown session ')[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}(')")


def mask_unknown_session(value):
    """Puts `<session id>` where a string of an operation_sequence answer says that a session ish made is unknown: its id
    differs from run to run."""
    if isinstance(value, dict):
        return {key: mask_unknown_session(item) for key, item in value.items()}
    if isinstance(value, list):
        return [mask_unknown_session(item) for item in value]
    return UNKNOWN_SESSION.sub(r"\1<session id>\2", value) if isinstance(value, str) else value


DIFFERS = "canonical observations differ from first SDK"
TRACES = {}
CORE_CALLS = {}  # the operations the core called itself, per case and SDK


def case_library(case):
    """The native library a case loads: the shared one, or (`library: without_server`) the same Rust core built without the
    `server` feature, so the `feature_disabled` code a default build can never produce is asserted like every other code, or
    (`library: with_hooks`) the one with the test hooks. The Rust runner links the core itself: `command_for` picks its build."""
    kind = case.get("library")
    if kind is None:
        return SDK_LIB
    if kind == "with_hooks":
        if HOOKED:
            return SDK_LIB
        given = os.environ.get("ISH_CONFORMANCE_HOOKED_LIBRARY")
        return Path(given) if given else hooked_library.build()
    if kind != "without_server":
        raise SystemExit(f"case {case['id']}: unknown library {kind!r}")
    path = SDK_LIB.with_name(SDK_LIB.stem + "_without_server" + SDK_LIB.suffix)
    if os.environ.get("ISH_CONFORMANCE_WITHOUT_SERVER_LIBRARY") and not HOOKED:
        path = Path(os.environ["ISH_CONFORMANCE_WITHOUT_SERVER_LIBRARY"])
    elif not path.is_file() or path.stat().st_mtime < SDK_LIB.stat().st_mtime:
        # Built on demand (and rebuilt whenever the cached copy is older than the main library), like the Rust runner's variant: the same sources without the `server` feature, in a target
        # directory of its own so the shared library is not overwritten.
        target_dir = (hooked_library.TARGET_DIR if HOOKED else Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")) / "without-server"
        _tool_run(["cargo", "build", "-p", "ish-core", "--release", "--locked", "--no-default-features", *features("wasm,native-tls,node-api"),
                   "--target-dir", str(target_dir)], cwd=ROOT, check=True)
        shutil.copy2(target_dir / "release" / SDK_LIB.name, path)
    if not path.is_file():
        raise SystemExit(f"case {case['id']} needs {path}: build it with `cargo build -p ish-core --no-default-features --features wasm,native-tls,node-api` "
                         "and copy libish_core there (or set ISH_CONFORMANCE_WITHOUT_SERVER_LIBRARY)")
    return path


class CheckedExpectations(dict):
    """Track values consumed by the existing, case-specific validation checks."""

    def __init__(self, values):
        super().__init__(values)
        self.checked = set()

    def __getitem__(self, key):
        self.checked.add(key)
        return super().__getitem__(key)

    def get(self, key, default=None):
        if key in self:
            self.checked.add(key)
        return super().get(key, default)

    def require_checked(self, case_id):
        missing = set(self) - self.checked
        if missing:
            raise AssertionError(f"{case_id}: unchecked expected keys: {sorted(missing)}")


def check_user_messages_sent(contents, requests):
    """Each content of `contents` is the whole content of the user message some model request ended with."""
    ended = [messages[-1].get("content") for messages in requests if messages and messages[-1].get("role") == "user"]
    for content in contents:
        if content not in ended:
            raise AssertionError(f"no model request ended with the user message {content!r}; they ended with {ended!r}")


def check_result(expected, output, key):
    """Compare a complete runner result, requiring the output member to exist."""
    if key in expected:
        wanted = expected[key]
        if key not in output or output[key] != wanted:
            raise AssertionError(f"{key} differed: {output.get(key)!r}; expected {wanted!r}")


def rust_suite_command(suite, *test_args):
    """`cargo test` of one suite: the integration-test target it names, else the package's own tests; `test_args` follow the `--`."""
    command = ["cargo", "test", "-p", suite["package"]]
    command += ["--test", suite["target"]] if suite.get("target") else ["--lib"]
    if suite.get("features"):
        command += ["--features", ",".join(suite["features"])]
    return command + ["--", *test_args]


def run_rust_tests(sdk, case, platform=None):
    """A `rust_tests` case (level `rust`): the Rust acceptance tests that prove a release item, each run by its exact name.

    A suite is `{package, target, tests, features, platforms}`: `target` is an integration-test file of the package (absent: the package's
    unit tests, named by their module path); `features` are cargo features of the package; `platforms` lists the systems (`linux`, `macos`,
    `windows`) the tests are compiled for (absent: all). The case passes when every named test ran and passed on a system that lists it,
    and it lists them as `expected.passed` (`package/target::name`, `target` is `lib` for unit tests), so a test that was renamed,
    filtered out or never matched fails here instead of passing by absence. On a system a suite does not list, its tests are not
    applicable, and that is proved, not assumed: the test binary's `--list` must not contain them, so a test that exists there but is
    left out of `platforms` fails the case. The tests that were not applicable are printed. Each test drives the stub model server of the
    Rust test kit (or a loopback server of its own), which records the request bytes the assertions read."""
    if sdk != "rust":
        raise AssertionError(f"{case['id']} is a rust-level case and runs in the Rust runner alone, not in {sdk}")
    platform = platform or rust_test_platforms.current_platform()
    passed = []
    not_applicable = []
    for suite in case["suites"]:
        label = suite.get("target") or "lib"
        listed_for, problems = rust_test_platforms.suite_platforms(suite)
        if problems:
            raise AssertionError(f"{case['id']}: suite {suite['package']}/{label}: {'; '.join(problems)}")
        timeout = suite.get("timeout_seconds", 1800)
        if platform not in listed_for:
            # The source compiles these tests for other systems only: they must not exist in this system's test binary.
            listing = _tool_run(rust_suite_command(suite, "--list"), cwd=ROOT, text=True, capture_output=True, timeout=timeout)
            if listing.returncode != 0:
                raise AssertionError(f"{case['id']}: cargo test --list of {suite['package']}/{label} exited {listing.returncode}\n{listing.stderr[-2000:]}")
            present = rust_test_platforms.listed_tests(listing.stdout)
            for name in suite["tests"]:
                if name in present:
                    raise AssertionError(f"{case['id']}: {suite['package']}/{label}::{name} is in the test binary on {platform}, but its suite lists "
                                         f"platforms {sorted(listed_for)}: list {platform} or remove the test from this system")
                not_applicable.append(f"{suite['package']}/{label}::{name}")
                print(f"NOT APPLICABLE on {platform}: {suite['package']}/{label}::{name} (compiled for {', '.join(sorted(listed_for))} only; absent from --list)", flush=True)
            continue
        completed = _tool_run(rust_suite_command(suite, "--exact", "--test-threads", str(suite.get("threads", 4)), *suite["tests"]),
                              cwd=ROOT, text=True, capture_output=True, timeout=timeout)
        results = {}
        for line in completed.stdout.splitlines():
            found = re.match(r"^test (\S+) \.\.\. (ok|FAILED|ignored)", line)
            if found:
                results[found.group(1)] = found.group(2)
        for name in suite["tests"]:
            outcome = results.get(name)
            if outcome != "ok":
                tail = (completed.stdout + completed.stderr)[-2000:]
                raise AssertionError(f"{case['id']}: {suite['package']}/{label}::{name} did not pass ({outcome or 'it did not run'}); exit {completed.returncode}\n{tail}")
            passed.append(f"{suite['package']}/{label}::{name}")
        if completed.returncode != 0:
            raise AssertionError(f"{case['id']}: cargo test of {suite['package']}/{label} exited {completed.returncode}\n{completed.stderr[-2000:]}")
    expected = case["expected"]
    if passed != [name for name in expected["passed"] if name not in not_applicable]:
        raise AssertionError(f"{case['id']}: the tests that passed differ from expected.passed: {passed!r}")
    return {"passed": passed, "not_applicable": not_applicable}


def this_system():
    """`linux`, `macos` or `windows`: the system the suite runs on."""
    return "windows" if os.name == "nt" else "macos" if sys.platform == "darwin" else "linux"


def path_key(node, name):
    """The key of one segment of an `expected_on` path in `node`: a list takes the number of its item. None where `node` has no such member."""
    if isinstance(node, list):
        return int(name) if name.isdecimal() and int(name) < len(node) else None
    return name if isinstance(node, dict) and name in node else None


def expected_on_this_system(case):
    """The case's `expected` with `expected_on.<system>` applied: each entry is a path of member names (or of the numbers of list
    items) separated by `/` (a value that differs by system by design, such as the name of the signal that ended a job) and its value
    here."""
    expected = case["expected"]
    overrides = (case.get("expected_on") or {}).get(this_system())
    if not overrides:
        return expected
    expected = json.loads(json.dumps(expected))
    for path, value in overrides.items():
        *parents, last = path.split("/")
        node = expected
        for name in parents:
            node = node[path_key(node, name)]
        node[path_key(node, last) if isinstance(node, list) else last] = value
    return expected


EXPECTED_ON_THIS_SYSTEM = "<the value expected_on gives this system>"


def platform_independent(observation, case):
    """The observation as compared across systems.

    A `rust_tests` case: which tests ran differs by system by design, what is accounted for (passed here, or proved absent
    here) does not. A value `expected_on` names (one that differs by system by design) is replaced with a fixed token where
    it is exactly the value this system expects, so each system is held to its own value and the systems still compare
    equal; any other value there is kept as it is, so a wrong value is still a difference between systems."""
    if "not_applicable" in observation:
        accounted = set(observation["passed"]) | set(observation["not_applicable"])
        return {"passed": [name for name in case["expected"]["passed"] if name in accounted]}
    paths = sorted({path for overrides in (case.get("expected_on") or {}).values() for path in overrides})
    if not paths:
        return observation
    expected = expected_on_this_system(case)
    observation = json.loads(json.dumps(observation))
    for path in paths:
        *parents, last = path.split("/")
        node, wanted = observation, expected
        for name in parents:
            key, wanted_key = path_key(node, name), path_key(wanted, name)
            node = None if key is None else node[key]
            wanted = None if wanted_key is None else wanted[wanted_key]
        key, wanted_key = path_key(node, last), path_key(wanted, last)
        if key is not None and wanted_key is not None and node[key] == wanted[wanted_key]:
            node[key] = EXPECTED_ON_THIS_SYSTEM
    return observation


KILLED_SESSION = "$killed:session_id"


def kill_tree(process):
    """End `process` and what it started (a runner may be started through uv or npx) without letting it clean up."""
    if os.name == "nt":
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(process.pid)], capture_output=True, check=False)
    else:
        os.killpg(process.pid, signal.SIGKILL)
    process.wait(timeout=30)


def hand_over_case(env, case_json):
    """Puts the case into the runner's environment, or, when it is too large for that (Linux limits each environment string to
    roughly 128 KiB; the full ABI probe case is larger), into a file the environment names. Returns that file, to be removed."""
    env.pop("ISH_CONFORMANCE_CASE_FILE", None)
    env.pop("ISH_CONFORMANCE_CASE_JSON", None)
    if len(case_json.encode("utf-8")) <= 64 * 1024:
        env["ISH_CONFORMANCE_CASE_JSON"] = case_json
        return None
    case_file = Path(tempfile.gettempdir()) / f"ish-conformance-case-{uuid.uuid4().hex}.json"
    case_file.write_text(case_json, encoding="utf-8")
    env["ISH_CONFORMANCE_CASE_FILE"] = str(case_file)
    return case_file


def run_killed_process(sdk, case, env):
    """A case with `killed_process` first runs in a process that is killed while a model call is open: the case with the members
    of `killed_process` in place of its own, until its mock model has received `killed_at_model_call` requests. The last one is
    never answered (its script entry waits for the signal `killed`). Returns the id of the one session it left in
    `sessions.db` under the case's storage directory; `$killed:session_id` names it in the case itself."""
    first = {**case, **case["killed_process"]}
    server, state, url = start_mock(first)
    env = {**env, "ISH_CONFORMANCE_MOCK_URL": url}
    env.pop("ISH_ABI_TRACE_FILE", None)  # the operations of the case are the ones of its second process
    process = case_file = None
    try:
        case_file = hand_over_case(env, json.dumps(first, separators=(",", ":")))
        with tempfile.TemporaryFile() as output:
            process = _tool_Popen(command_for(sdk, first), cwd=ROOT, env=env, stdout=output, stderr=subprocess.STDOUT,
                                  start_new_session=os.name != "nt")
            deadline = time.monotonic() + 120
            while True:
                with state.lock:
                    received = len(state.requests)
                if received >= first["killed_at_model_call"]:
                    break
                if process.poll() is not None or time.monotonic() > deadline:
                    output.seek(0)
                    text = output.read().decode("utf-8", "replace")[-2000:]
                    raise AssertionError(f"{sdk}/{case['id']}: the process to kill made {received} model calls and did not reach "
                                         f"{first['killed_at_model_call']}:\n{text}")
                time.sleep(0.02)
            kill_tree(process)
    finally:
        if process is not None and process.poll() is None:
            kill_tree(process)
        state.signal("killed").set()
        server.shutdown()
        server.server_close()
        if case_file is not None:
            case_file.unlink(missing_ok=True)
    with contextlib.closing(sqlite3.connect(Path(case["storage_path"]) / "sessions.db")) as store:
        sessions = [row[0] for row in store.execute("SELECT id FROM ui_sessions")]
    if len(sessions) != 1:
        raise AssertionError(f"{sdk}/{case['id']}: the killed process left {len(sessions)} sessions, not one")
    return sessions[0]


def link_stores(case):
    """Make each name of the case's `linked_stores` a link in its storage directory to an empty file: ish leaves a link's target as it
    is, so a store opened through one is not made private. Not on Windows, where making a link needs a privilege."""
    names = case.get("linked_stores", [])
    if names:
        folder = Path(case["storage_path"])
        folder.mkdir(parents=True, exist_ok=True)
    for name in names if os.name != "nt" else []:
        (folder / f"{name}.target").touch()
        (folder / name).symlink_to(folder / f"{name}.target")


def write_stored_files(case):
    """The case's `stored_files`, a path below its storage directory to the text there, with the folders above each. The
    workspace of a `public_runs` run is the folder of its key, so this gives a run files in folders of its own."""
    for name, text in (case.get("stored_files") or {}).items():
        path = Path(case["storage_path"]) / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8", newline="\n")


REPEATED_BYTE = re.compile(r"\{([!-~])\*(\d+)\}")


NO_SUCH_FORM = "no_such_form"
FORM_AS_EXPECTED = "<the value this SDK expects>"


def expected_for_sdk(case, sdk):
    """`expected_on_this_system` with the case's `no_form.<sdk>` applied: each entry is a path (as in `expected_on`) to a cell
    of a form this SDK does not declare, and why it does not. The runner reports `no_such_form` there."""
    expected = expected_on_this_system(case)
    absent = (case.get("no_form") or {}).get(sdk)
    if not absent:
        return expected
    expected = json.loads(json.dumps(expected))
    for path, why in absent.items():
        if not why.strip():
            raise AssertionError(f"{case['id']}: no_form.{sdk}.{path} gives no reason")
        *parents, last = path.split("/")
        node = expected
        for name in parents:
            node = node[path_key(node, name)]
        node[path_key(node, last)] = NO_SUCH_FORM
    return expected


def form_independent(observation, case, sdk):
    """The observation as compared across SDKs: a cell some SDK has no form for (`no_form`) is replaced with a fixed token
    where it is exactly what this SDK expects, so any other value there is still a difference between SDKs."""
    paths = sorted({path for absent in (case.get("no_form") or {}).values() for path in absent})
    if not paths:
        return observation
    expected = expected_for_sdk(case, sdk)
    observation = json.loads(json.dumps(observation))
    for path in paths:
        *parents, last = path.split("/")
        node, wanted = observation, expected
        for name in parents:
            node, wanted = node[name], wanted[name]
        if node[last] == wanted[last]:
            node[last] = FORM_AS_EXPECTED
    return observation


def expand_requests(case):
    """The case with `{a*65536}` in a raw socket request written out as that many `a`s: a long request is not spelled in cases.json."""
    requests = (case.get("socket") or {}).get("requests") or {}
    expanded = {name: REPEATED_BYTE.sub(lambda found: found[1] * int(found[2]), request) for name, request in requests.items()}
    return case if expanded == requests else {**case, "socket": {**case["socket"], "requests": expanded}}


def for_this_system(case):
    """The case with each step's `payload_on.<system>` members laid over its `payload`: a shell command that `cmd.exe` and `sh` spell differently."""
    steps = [{**{name: value for name, value in step.items() if name != "payload_on"},
              "payload": {**step["payload"], **step["payload_on"].get(this_system(), {})}} if "payload_on" in step else step
             for step in case.get("operation_sequence", [])]
    return {**case, "operation_sequence": steps} if steps else case


def built_command(sdk, case):
    """`command_for`, ending the run where the runner does not build: every other case would try the same build and report it as its own."""
    try:
        return command_for(sdk, case)
    except subprocess.CalledProcessError as error:
        raise SystemExit(f"FAIL: the {sdk} conformance runner did not build (exit {error.returncode}); the run stops here") from error


def run_one(sdk, case):
    if case["kind"] == "rust_tests":
        return run_rust_tests(sdk, case)
    if case["kind"] == "session_entries":
        rows = session_entries.run_session_entries(sdk, case, sys.modules[__name__])
        expected = expected_on_this_system(case)["rows"]
        if rows != expected:
            wrong = {name: seen for name, seen in rows.items() if seen != expected.get(name)}
            raise AssertionError(f"{sdk}/{case['id']}: rows that differ from expected.rows (or are missing there): {json.dumps(wrong)}; "
                                 f"rows only expected: {sorted(set(expected) - set(rows))}")
        return {"rows": rows}
    case = for_this_system(expand_requests(case))
    server, state, url = start_mock(case)
    trace_file = Path(tempfile.gettempdir()) / f"ish-abi-trace-{uuid.uuid4().hex}.tsv"
    mcp_notification_marker = Path(tempfile.gettempdir()) / f"ish-mcp-notification-{uuid.uuid4().hex}.json"
    case_json = json.dumps(case, separators=(",", ":"))
    case_file = None
    # A case has a user's folder of its own: a session without a store given goes to `<the user's data folder>/ish/sessions.db`, which is
    # neither the one of whoever runs the cases nor the one of another case.
    home = tempfile.mkdtemp(prefix="ish-conformance-home-")
    env = os.environ.copy()
    # main() scrubbed the process environment; this holds when run_one is called on its own too
    scrub_credentials(env)
    env.pop("ISH_CONFORMANCE_CASE_FILE", None)
    env.update({
        "ISH_CONFORMANCE_MOCK_URL": url,
        "ISH_NATIVE_LIBRARY": str(case_library(case)),
        "PYTHONPATH": str(ROOT / "sdks" / "python" / "src") + os.pathsep + env.get("PYTHONPATH", ""),
        "DOTNET_ROLL_FORWARD": "Major",
        "ISH_CONFORMANCE_MCP_SERVER_COMMAND": json.dumps([
            sys.executable,
            str(HERE / "fixtures" / "mcp_stdio_server.py"),
            str(mcp_notification_marker),
        ]),
        "ISH_CONFORMANCE_MCP_NOTIFY_MARKER": str(mcp_notification_marker),
        # The same MCP stdio peer as two strings, for operation_sequence payloads ("$env:NAME").
        "ISH_CONFORMANCE_PYTHON": sys.executable,
        # The data of the case kind `filled_members` ("a filled member is never shown"): the runners read their only input here.
        "ISH_CONFORMANCE_FILLED_MEMBERS": str(HERE / "filled_members.json"),
        "ISH_CONFORMANCE_MCP_SERVER_SCRIPT": str(HERE / "fixtures" / "mcp_stdio_server.py"),
        # The same peer as the command line a McpClient takes ("$mcp_server" in a public_runs case).
        "ISH_CONFORMANCE_MCP_SERVER_LINE": shlex.join([sys.executable, str(HERE / "fixtures" / "mcp_stdio_server.py")]),
        "ISH_ABI_TRACE_FILE": str(trace_file),
        **own_home.variables(home),
    })
    if case.get("storage_path"):
        env["ISH_CONFORMANCE_STORAGE_DIR"] = case["storage_path"]
    # A case may set the environment Rust reads for model defaults (OPENAI_BASE_URL, OPENAI_API_KEY, ...); "$NAME" is the value of NAME.
    for name, value in case.get("environment", {}).items():
        env[name] = env[value[1:]] if value.startswith("$") else value
    artifact_path = Path(case["artifact_path"]) if case["kind"] == "artifact_barrier_complete" else None
    try:
        case_file = hand_over_case(env, case_json)
        if "killed_process" in case:
            session_id = run_killed_process(sdk, case, env)
            if case_file is not None:
                case_file.unlink()
            case_file = hand_over_case(env, case_json.replace(KILLED_SESSION, session_id))
        if artifact_path is not None:
            artifact_path.write_text("conformance artifact\n")
        runner = built_command(sdk, case)  # a runner is built before the listing: its build writes into the checkout
        before_listing = {entry.name for entry in ROOT.iterdir()}
        completed = _tool_run(runner, cwd=ROOT, env=env, text=True, capture_output=True, timeout=180)
        stray = sorted({entry.name for entry in ROOT.iterdir()} - before_listing)
        if stray:
            raise AssertionError(
                f"{sdk}/{case['id']} wrote into the working directory ({', '.join(stray)}): a case writes under its own temporary directory "
                f"(declare temporary_directory in the case and use the case's storage path), never relative to the working directory")
        if trace_file.exists():
            trace_text = trace_file.read_text(encoding="utf-8", errors="replace")
            TRACES[(case["id"], sdk)] = operation_exercise.parse_trace(trace_text)
            CORE_CALLS[(case["id"], sdk)] = operation_exercise.core_calls(trace_text)
            trace_file.unlink()
        if completed.returncode != 0:
            raise RuntimeError(f"{sdk}/{case['id']} exited {completed.returncode}\nSTDOUT:\n{completed.stdout}\nSTDERR:\n{completed.stderr}")
        if case.get("trace_subsequence"):
            # What Rust itself saw, in order (the operation trace is written by the dispatcher, not by the SDK): the listed operations must
            # appear in this order, with anything between them.
            seen = iter(operation for operation, _payload in TRACES.get((case["id"], sdk), []))
            missing = next((wanted for wanted in case["trace_subsequence"] if not any(operation == wanted for operation in seen)), None)
            if missing is not None:
                raise AssertionError(f"{sdk}/{case['id']}: Rust's operation trace lacks '{missing}' after the operations before it in {case['trace_subsequence']}")
        lines = [line for line in completed.stdout.splitlines() if line.strip()]
        output = json.loads(lines[-1])
        mask_wall_clock(output.get("operation_sequence_results"))
        if "operation_sequence_results" in output:
            output["operation_sequence_results"] = mask_unknown_session(output["operation_sequence_results"])
        if case.get("storage_path") and "operation_sequence_results" in output:
            output["operation_sequence_results"] = mask_case_folder(output["operation_sequence_results"], case["storage_path"])
        requests = state.requests
        abi = output["abi"]
        abi_schemas = abi["operations"]
        abi_validation_probe_results = output.get("abi_validation_probe_results")
        if case.get("abi_validation_probes") is not None:
            probes = case["abi_validation_probes"]
            if not isinstance(abi_validation_probe_results, list) or len(abi_validation_probe_results) != len(probes):
                raise AssertionError(
                    f"ABI validation sweep returned {len(abi_validation_probe_results) if isinstance(abi_validation_probe_results, list) else 'no results'} "
                    f"for {len(probes)} probes"
                )
            expected_probe_keys = [(p["operation"], p["probe_id"]) for p in probes]
            actual_probe_keys = [(p.get("operation"), p.get("probe_id")) for p in abi_validation_probe_results]
            if actual_probe_keys != expected_probe_keys:
                raise AssertionError("ABI validation sweep omitted or reordered operation probes")
            published_operations = set(abi_schemas)
            for probe, result in zip(probes, abi_validation_probe_results):
                validation = result.get("validation")
                operation = probe["operation"]
                if not isinstance(validation, dict) or validation.get("operation") != operation:
                    raise AssertionError(f"ABI validator returned malformed result for {operation}/{probe['probe_id']}")
                if validation.get("schema_available") is not (operation in published_operations):
                    raise AssertionError(f"ABI schema availability mismatch for {operation}")
                if probe.get("must_reject") and validation.get("valid") is not False:
                    raise AssertionError(f"ABI validator accepted malformed payload for {operation}/{probe['probe_id']}")
            abi_validation_probe_digest = hashlib.sha256(
                json.dumps(abi_validation_probe_results, sort_keys=True, separators=(",", ":")).encode()
            ).hexdigest()
        else:
            abi_validation_probe_digest = None
        skills_get_schema = abi_schemas.get("skills.get", {}).get("request_schema", {})
        if "file_path" not in skills_get_schema.get("properties", {}):
            raise AssertionError("published skills.get ABI schema omitted optional file_path")
        actual = {
            "content": output.get("content"),
            "trace_id": output.get("trace_id"),
            "stream_summary": output.get("stream_summary"),
            "error": output.get("error", False),
            "error_message": output.get("error_message"),
            "events": output.get("events", []),
            "tool_arguments": output.get("tool_arguments", []),
            "tool_calls": output.get("tool_calls", 0),
            "tool_metadata_results": output.get("tool_metadata_results"),
            "tool_error_results": output.get("tool_error_results"),
            "host_tool_approval_results": output.get("host_tool_approval_results"),
            "stream_pull_results": output.get("stream_pull_results"),
            "cancel_code_results": output.get("cancel_code_results"),
            "queued_tool_after_cancel_results": output.get("queued_tool_after_cancel_results"),
            "tool_timeout_code_results": output.get("tool_timeout_code_results"),
            "host_failure_codes_results": output.get("host_failure_codes_results"),
            "workflow_pending_raise_results": output.get("workflow_pending_raise_results"),
            "event_bus_wait_results": output.get("event_bus_wait_results"),
            "json_numbers_results": output.get("json_numbers_results"),
            "cancellation_wait_results": output.get("cancellation_wait_results"),
            "wire_contract_results": output.get("wire_contract_results"),
            "no_client_results": output.get("no_client_results"),
            "agent_run_forms_results": output.get("agent_run_forms_results"),
            "agent_stream_definition_results": output.get("agent_stream_definition_results"),
            "async_tool_blocking_run_results": output.get("async_tool_blocking_run_results"),
            "function_answers_later_results": output.get("function_answers_later_results"),
            "agent_borrows_context_results": output.get("agent_borrows_context_results"),
            "agent_skill_paths_results": output.get("agent_skill_paths_results"),
            "tool_skill_catalog_results": output.get("tool_skill_catalog_results"),
            "eval_suite_store_results": output.get("eval_suite_store_results"),
            "facade_required_positional_results": output.get("facade_required_positional_results"),
            "facade_bare_result_results": output.get("facade_bare_result_results"),
            "mailbox_path_results": output.get("mailbox_path_results"),
            "store_warnings_results": output.get("store_warnings_results"),
            "public_surface_results": output.get("public_surface_results"),
            "public_runs_results": output.get("public_runs_results"),
            "workflow_run_graph_results": output.get("workflow_run_graph_results"),
            "stream_result_early_results": output.get("stream_result_early_results"),
            "optional_function_option_results": output.get("optional_function_option_results"),
            "sandbox_call_of_a_host_tool_results": output.get("sandbox_call_of_a_host_tool_results"),
            "function_less_host_values_results": output.get("function_less_host_values_results"),
            "first_use_error_results": output.get("first_use_error_results"),
            "filled_members_results": output.get("filled_members_results"),
            "side_effect_idempotency_results": output.get("side_effect_idempotency_results"),
            "agent_workflows_results": output.get("agent_workflows_results"),
            "agent_resume_claim_results": output.get("agent_resume_claim_results"),
            "agent_stream_policy_results": output.get("agent_stream_policy_results"),
            "agent_sse_results": output.get("agent_sse_results"),
            "agent_sse_forms_results": output.get("agent_sse_forms_results"),
            "agent_call_forms_results": output.get("agent_call_forms_results"),
            "agent_registration_forms_results": output.get("agent_registration_forms_results"),
            "agent_stream_forms_results": output.get("agent_stream_forms_results"),
            "agent_policy_forms_results": output.get("agent_policy_forms_results"),
            "host_handler_forms_results": output.get("host_handler_forms_results"),
            "refused_handler_notice_results": output.get("refused_handler_notice_results"),
            "callable_requirements_results": output.get("callable_requirements_results"),
            "host_argument_checks_results": output.get("host_argument_checks_results"),
            "required_member_missing_results": output.get("required_member_missing_results"),
            "host_primitive_without_descriptor_results": output.get("host_primitive_without_descriptor_results"),
            "json_schema_members_results": output.get("json_schema_members_results"),
            "agent_history_results": output.get("agent_history_results"),
            "prompt_tokens": output.get("prompt_tokens", 0),
            "completion_tokens": output.get("completion_tokens", 0),
            "total_tokens": output.get("total_tokens", 0),
            "total_cost_usd": output.get("total_cost_usd", 0.0),
            "state": output.get("state"),
            "durable_state_results": output.get("durable_state_results"),
            "session_functions_results": output.get("session_functions_results"),
            "context_result_publication": output.get("context_result_publication"),
            "document_results": output.get("document_results"),
            "sandbox_web_results": output.get("sandbox_web_results"),
            "sandbox_kernel_isolation_results": output.get("sandbox_kernel_isolation_results"),
            "protocol_results": output.get("protocol_results"),
            "protocol_event_probes": output.get("protocol_event_probes"),
            "skill_results": output.get("skill_results"),
            "skill_bundle_results": ({
                "active_skills": output.get("skill_bundle_results", {}).get("active_skills", [])
            } if case["kind"] == "skill_bundle_tool_activation" else output.get("skill_bundle_results")),
            "skill_limit_results": output.get("skill_limit_results"),
            "prompt_results": output.get("prompt_results"),
            "data_plane_results": output.get("data_plane_results"),
            "portable_helper_results": output.get("portable_helper_results"),
            "operation_sequence_results": output.get("operation_sequence_results"),
            "http_server_policy_results": output.get("http_server_policy_results"),
            "http_socket_results": output.get("http_socket_results"),
            "host_model_results": output.get("host_model_results"),
            "host_subagent_results": output.get("host_subagent_results"),
            "security_results": output.get("security_results"),
            "plan_results": output.get("plan_results"),
            "memory_results": output.get("memory_results"),
            "event_results": output.get("event_results"),
            "event_callback_results": output.get("event_callback_results"),
            "mailbox_a2a_limit_results": output.get("mailbox_a2a_limit_results"),
            "workflow_results": output.get("workflow_results"),
            "evaluation_results": output.get("evaluation_results"),
            "persistence_results": output.get("persistence_results"),
            "persistence_limit_results": output.get("persistence_limit_results"),
            "decision_results": output.get("decision_results"),
            "otel_resolution": output.get("otel_resolution"),
            "otel_wrapper_resolution": output.get("otel_wrapper_resolution"),
            "otel_lifecycle_spans": normalize_otel_spans(output.get("otel_lifecycle_spans")),
            "otel_network_export": output.get("otel_network_export"),
            "otel_metrics_snapshot": output.get("otel_metrics_snapshot"),
            "otel_direct_metrics_snapshot": output.get("otel_direct_metrics_snapshot"),
            "otel_direct_metrics_closed_rejected": output.get("otel_direct_metrics_closed_rejected"),
            "model_config_errors": output.get("model_config_errors"),
            "implicit_context_results": output.get("implicit_context_results"),
            "trace_context_results": output.get("trace_context_results"),
            "storage_connector_results": output.get("storage_connector_results"),
            "checkpoint_results": output.get("checkpoint_results"),
            "verification": output.get("verification"),
            "model_calls": len(requests),
            "request_temperatures": [request.get("temperature") for request in requests],
            "request_models": [request.get("model") for request in requests],
            "request_messages": [request.get("messages", []) for request in requests],
            "request_tools": [request.get("tools", []) for request in requests],
            "request_paths": [item["path"] for item in state.request_meta],
            "request_headers": [item["headers"] for item in state.request_meta],
            "requests": requests,
            "abi_version": str(abi["abi_version"]),
            "abi_schema_count": len(abi_schemas),
            "abi_schema_digest": hashlib.sha256(json.dumps(abi_schemas, sort_keys=True, separators=(",", ":")).encode()).hexdigest(),
            "abi_validation_probe_count": len(abi_validation_probe_results) if isinstance(abi_validation_probe_results, list) else 0,
            "abi_validation_probe_digest": abi_validation_probe_digest,
        }
        if case["kind"] == "public_runs":
            # compared between the SDKs as text, so the order of the members and the form of the numbers count too
            actual["request_bodies"] = state.request_bodies
        if case["kind"] == "otel_exporter_telemetry":
            actual["workflow_results"] = otel_telemetry_view(actual["workflow_results"])
        expected = CheckedExpectations(expected_for_sdk(case, sdk))
        if actual["error"] != expected.get("error", False):
            raise AssertionError(
                f"error expected {expected.get('error', False)}, got {actual['error']}: "
                f"{actual.get('error_message')!r}"
            )
        if "model_config_errors" in expected and actual["model_config_errors"] != expected["model_config_errors"]:
            raise AssertionError(
                f"provider configuration errors expected {expected['model_config_errors']!r}, "
                f"got {actual['model_config_errors']!r}"
            )
        if expected.get("error"):
            message = actual["error_message"] or ""
            if case["kind"] == "before_model_failure" and not any(
                marker in message
                for marker in (
                    "conformance lifecycle failure",
                    "C lifecycle callback failed with status",
                )
            ):
                raise AssertionError(f"lifecycle error lost its cause: {message!r}")
            if case["kind"] == "token_budget_failure" and "Token budget of 0 exceeded" not in message:
                raise AssertionError(f"token budget failure has wrong category: {message!r}")
            if case["kind"] == "provider_failure" and not message:
                raise AssertionError("provider failure returned an empty error")
            if case["kind"] in ("input_guardrail", "tool_input_guardrail", "tool_input_guardrail_denied_command", "tool_output_guardrail", "output_guardrail") and expected["error_contains"] not in message:
                raise AssertionError(f"guardrail error lost its blocked input cause: {message!r}")
            if "error_contains" in expected and expected["error_contains"] not in message:
                raise AssertionError(f"error omitted expected cause {expected['error_contains']!r}: {message!r}")
            if case["kind"] == "tool_array_fanout_limit" and "FanOutLimitExceededError" not in message:
                raise AssertionError(f"fan-out limit error has wrong category: {message!r}")
            if case["kind"] == "tool_array_invalid_strategy" and "SchemaValidationError" not in message:
                raise AssertionError(f"invalid fan-out strategy has wrong category: {message!r}")
            if case["kind"] == "tool_array_empty" and (
                "SchemaValidationError" not in message or "empty array" not in message.lower()
            ):
                raise AssertionError(f"empty-array error has wrong category or cause: {message!r}")
            actual["error_category"] = {
                "before_model_failure": "lifecycle_callback_error",
                "token_budget_failure": "token_budget_exceeded",
                "provider_failure": "provider_error",
                "provider_cascade_exhaustion": "provider_error",
                "tool_array_fanout_limit": "fanout_limit_exceeded",
                "tool_array_invalid_strategy": "fanout_strategy_invalid",
                "tool_array_empty": "empty_array_rejected",
                "tool_input_guardrail": "tool_input_guardrail",
                "tool_input_guardrail_denied_command": "tool_input_guardrail",
                "input_guardrail": "input_guardrail",
                "tool_output_guardrail": "tool_output_guardrail",
                "output_guardrail": "output_guardrail",
                "duplicate_tool_names": "duplicate_tool_names",
            }.get(case["kind"], "error")
        else:
            actual["error_category"] = None
        if "content" in expected and actual["content"] != expected["content"]:
            raise AssertionError(f"content expected {expected['content']!r}, got {actual['content']!r}")
        # Rust's default trace id (no trace_id in the request): `tr_` and 32 hex digits in every SDK.
        if "trace_id_pattern" in expected and not re.fullmatch(expected["trace_id_pattern"], str(actual["trace_id"])):
            raise AssertionError(f"trace_id expected to match {expected['trace_id_pattern']!r}, got {actual['trace_id']!r}")
        if "host_model_results" in expected and actual.get("host_model_results") != expected["host_model_results"]:
            raise AssertionError(
                f"host model callback contract expected {expected['host_model_results']!r}, "
                f"got {actual.get('host_model_results')!r}"
            )
        if "sandbox_kernel_isolation_results" in expected and actual["sandbox_kernel_isolation_results"] != expected["sandbox_kernel_isolation_results"]:
            raise AssertionError(
                "kernel isolation result differs: "
                f"expected {expected['sandbox_kernel_isolation_results']!r}, "
                f"got {actual['sandbox_kernel_isolation_results']!r}"
            )
        if "otel_resolution" in expected and actual["otel_resolution"] != expected["otel_resolution"]:
            raise AssertionError(
                f"OTel exporter configuration expected {expected['otel_resolution']!r}, "
                f"got {actual['otel_resolution']!r}"
            )
        if "otel_wrapper_resolution" in expected and actual.get("otel_wrapper_resolution") != expected["otel_wrapper_resolution"]:
            raise AssertionError(
                f"OTel SDK wrapper configuration expected {expected['otel_wrapper_resolution']!r}, "
                f"got {actual.get('otel_wrapper_resolution')!r}"
            )
        if case["kind"] == "otel_exporter_preset_resolution":
            if actual.get("otel_metrics_snapshot") != expected.get("otel_metrics_snapshot"):
                raise AssertionError(
                    f"Lifecycle metrics adapter behavior differed: expected {expected.get('otel_metrics_snapshot')!r}, "
                    f"got {actual.get('otel_metrics_snapshot')!r}"
                )
            if actual.get("otel_direct_metrics_snapshot") != expected.get("otel_direct_metrics_snapshot"):
                raise AssertionError(
                    f"Direct metrics behavior differed: expected {expected.get('otel_direct_metrics_snapshot')!r}, "
                    f"got {actual.get('otel_direct_metrics_snapshot')!r}"
                )
            if actual.get("otel_direct_metrics_closed_rejected") != expected.get("otel_direct_metrics_closed_rejected"):
                raise AssertionError("closed direct metrics accumulator was not rejected consistently")
        if case["kind"] == "provider_streaming":
            stream = actual["stream_summary"] or []
            if expected.get("error"):
                if stream:
                    raise AssertionError(f"failed stream emitted unexpected events: {stream!r}")
            else:
                if [event.get("event_type") for event in stream] != ["token", "token", "usage", "done"]:
                    raise AssertionError(f"stream event sequence differs: {stream!r}")
                if [event.get("data") for event in stream[:2]] != ["stream-", "ok"]:
                    raise AssertionError(f"stream token payloads differ: {stream!r}")
                final_data = stream[-1].get("data") or {}
                if final_data.get("content") != expected.get("content"):
                    raise AssertionError(f"stream final content differs: {final_data!r}")
                for field in ("prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens", "total_cost_usd", "verification"):
                    if field in actual and field in expected and actual[field] != expected[field]:
                        raise AssertionError(f"stream terminal {field} differs: {actual[field]!r}")
        if "minimum_seconds_between_requests" in expected:
            # A lower bound only: the retry adds its own jitter, and a slow machine may add more.
            received = [item["received_at"] for item in state.request_meta]
            gaps = [later - earlier for earlier, later in zip(received, received[1:])]
            if not gaps or min(gaps) < expected["minimum_seconds_between_requests"]:
                raise AssertionError(f"requests at least {expected['minimum_seconds_between_requests']} s apart expected, got {gaps}")
        if actual["model_calls"] != expected["model_calls"]:
            # Each request's last message (role and its first 80 characters), so a changed call count shows which calls changed.
            last = [(messages[-1].get("role"), str(messages[-1].get("content"))[:80]) if messages else None
                    for messages in actual.get("request_messages") or []]
            raise AssertionError(f"model_calls expected {expected['model_calls']}, got {actual['model_calls']}; last message of each request: {last}")
        expected_temperatures = expected["request_temperatures"] if "request_temperatures" in expected else [expected["request_temperature"]] * expected["model_calls"]
        if actual["request_temperatures"] != expected_temperatures:
            raise AssertionError(f"temperature request mismatch: expected {expected_temperatures}, got {actual['request_temperatures']}")
        if "request_paths" in expected and actual["request_paths"] != expected["request_paths"]:
            raise AssertionError(f"provider paths expected {expected['request_paths']!r}, got {actual['request_paths']!r}")
        if "request_models" in expected and actual["request_models"] != expected["request_models"]:
            raise AssertionError(f"model request sequence expected {expected['request_models']!r}, got {actual['request_models']!r}")
        # `request_fields`: per top-level request member, its value in each provider request, in order (absent is null).
        for field, values in (expected.get("request_fields") or {}).items():
            observed = [request.get(field) for request in actual["requests"]]
            if observed != values:
                raise AssertionError(f"request member {field} expected {values!r}, got {observed!r}")
        if case["kind"] == "speculative_prefetch":
            draft_tools = actual["request_tools"][0]
            draft_names = [item.get("function", {}).get("name") for item in draft_tools]
            if draft_names != ["read_metrics"]:
                raise AssertionError(f"speculative draft must receive only eligible read-only tools, got {draft_names!r}")
        if "provider_request" in expected:
            provider_request = expected["provider_request"]
            for index, assertion in enumerate(provider_request):
                path = actual["request_paths"][index]
                if not path.endswith(assertion["path_suffix"]):
                    raise AssertionError(f"provider endpoint expected suffix {assertion['path_suffix']!r}, got {path!r}")
                headers = actual["request_headers"][index]
                for name, value in assertion.get("headers", {}).items():
                    if headers.get(name) != value:
                        raise AssertionError(f"provider header {name} expected {value!r}, got {headers.get(name)!r}")
                body = actual["requests"][index]
                for key, value in assertion.get("body", {}).items():
                    if body.get(key) != value:
                        raise AssertionError(f"provider request field {key} expected {value!r}, got {body.get(key)!r}")
        if case["kind"] == "provider_tool_call":
            if actual["tool_arguments"] != ["via-provider"] or actual["tool_calls"] != 1:
                raise AssertionError(f"provider-native tool call dispatch differed: {actual['tool_arguments']!r}, {actual['tool_calls']}")
            first_request = json.dumps(actual["requests"][0], ensure_ascii=False)
            second_request = json.dumps(actual["requests"][1], ensure_ascii=False)
            if '"echo"' not in first_request or '"value"' not in first_request:
                raise AssertionError(f"provider request omitted native echo tool declaration: {first_request}")
            if "received:via-provider" not in second_request:
                raise AssertionError(f"provider request omitted native tool result: {second_request}")
        if case["kind"] in ("skill_tool_activation", "skill_tool_roundtrip"):
            names = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            if names != ["activate_skill", "read_skill", "search_skills"]:
                raise AssertionError(f"Rust skill tool catalog differs: {names!r}")
            read_schema = next(item["function"]["parameters"] for item in actual["request_tools"][0]
                               if item.get("function", {}).get("name") == "read_skill")
            if "file_path" not in read_schema.get("properties", {}):
                raise AssertionError(f"read_skill tool schema omitted optional file_path: {read_schema!r}")
        if case["kind"] == "skill_bundle_tool_activation":
            initial_tool_names = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            active_tool_names = [item.get("function", {}).get("name") for item in actual["request_tools"][1]]
            if "review_document" in initial_tool_names:
                raise AssertionError(f"skill-owned tool was exposed before activation: {initial_tool_names!r}")
            if "review_document" not in active_tool_names:
                raise AssertionError(f"skill-owned tool did not become available after activation: {active_tool_names!r}")
            if actual["skill_bundle_results"] != {"active_skills": ["incident-review"]}:
                raise AssertionError(f"skill activation state differed: {actual['skill_bundle_results']!r}")
            if actual["tool_arguments"] != expected["tool_arguments"] or actual["tool_calls"] != expected["tool_calls"]:
                raise AssertionError(f"skill-owned callback effects differed: {actual['tool_arguments']!r}, {actual['tool_calls']}")
        if case["kind"] == "skill_tool_activation":
            tool_messages = [item for item in actual["request_messages"][1] if item.get("role") == "tool"]
            if len(tool_messages) != 1 or tool_messages[0].get("content") != expected["skill_tool_result"]:
                raise AssertionError(f"skill activation tool result differs: {tool_messages!r}")
        if case["kind"] == "skill_tool_roundtrip":
            if actual["model_calls"] != 5 or actual["tool_calls"] != 4:
                raise AssertionError(f"skill roundtrip expected five model calls and four tool calls, got {actual['model_calls']} and {actual['tool_calls']}")
            observed = [item.get("content") for item in actual["request_messages"][-1]
                        if item.get("role") == "tool"]
            if observed != expected["skill_tool_results"]:
                raise AssertionError(f"skill tool outputs differed: {observed!r}")
        if archive := case.get("archive_tool_answer"):
            read = [m.get("content") for m in actual["request_messages"][-1] if m.get("role") == "tool"]
            if len(read) != 1 or json.loads(read[0]).get("archive_id") != archive:
                raise AssertionError(f"the archive tool did not answer with the archive: {read!r:.300}")
        if case["kind"] == "tool_array_fanout":
            if actual["tool_arguments"] != expected["tool_arguments"] or actual["tool_calls"] != expected["tool_calls"]:
                raise AssertionError(f"array fan-out effects differ: {actual['tool_arguments']!r}, {actual['tool_calls']}")
            tool_messages = [item for item in actual["request_messages"][1] if item.get("role") == "tool"]
            combined = json.dumps(tool_messages, ensure_ascii=False)
            for fragment in expected["tool_result_contains"]:
                if fragment not in combined:
                    raise AssertionError(f"array fan-out result omitted {fragment!r}: {combined}")
        if case["kind"] == "tool_array_strategies":
            if sorted(actual["tool_arguments"]) != sorted(expected["tool_arguments"]) or actual["tool_calls"] != 2:
                raise AssertionError(f"zip/Cartesian fan-out differs: {actual['tool_arguments']!r}, {actual['tool_calls']}")
            if actual["model_calls"] != 3:
                raise AssertionError(f"zip/Cartesian fan-out expected 3 model calls, got {actual['model_calls']}")
            tool_schemas = {
                item.get("function", {}).get("name"): item.get("function", {}).get("parameters", {})
                for item in actual["request_tools"][0]
            }
            if set(tool_schemas) != {"zip_pairs", "cartesian_pairs"}:
                raise AssertionError(f"zip/Cartesian provider tool catalog differs: {sorted(tool_schemas)}")
            for schema in tool_schemas.values():
                properties = schema.get("properties", {})
                if any(properties.get(name, {}).get("type") != "array" for name in ("left", "right")):
                    raise AssertionError(f"provider-visible multi-array schema is incorrect: {schema!r}")
                if schema.get("required") != ["left", "right"]:
                    raise AssertionError(f"provider-visible required array fields differ: {schema!r}")
        if case["kind"] == "tool_array_zip_unequal":
            if actual["tool_arguments"] != expected["tool_arguments"] or actual["tool_calls"] != 1:
                raise AssertionError(f"unequal zip must execute the shorter length: {actual['tool_arguments']!r}")
            if actual["model_calls"] != 2:
                raise AssertionError(f"unequal zip expected one tool turn and one final turn, got {actual['model_calls']}")
        if case["kind"] == "tool_array_fanout_limit" and actual["tool_arguments"]:
            raise AssertionError(f"fan-out limit ran host tools before rejecting: {actual['tool_arguments']!r}")
        if case["kind"] == "tool_array_invalid_strategy" and actual["tool_arguments"]:
            raise AssertionError(f"invalid fan-out strategy ran host tools: {actual['tool_arguments']!r}")
        if case["kind"] == "tool_array_empty" and actual["tool_arguments"]:
            raise AssertionError(f"empty array ran host tools before rejection: {actual['tool_arguments']!r}")
        if "events" in expected and actual["events"] != expected["events"]:
            raise AssertionError(f"lifecycle events expected {expected['events']}, got {actual['events']}")
        if "tool_argument" in expected and actual["tool_arguments"] != [expected["tool_argument"]]:
            raise AssertionError(f"tool argument expected {[expected['tool_argument']]}, got {actual['tool_arguments']}")
        if "tool_arguments" in expected:
            if case["kind"] == "tool_array_strategies":
                arguments_match = sorted(actual["tool_arguments"]) == sorted(expected["tool_arguments"])
            else:
                arguments_match = actual["tool_arguments"] == expected["tool_arguments"]
            if not arguments_match:
                raise AssertionError(f"tool arguments expected {expected['tool_arguments']}, got {actual['tool_arguments']}")
        if expected.get("known_secret_masked_tool_output"):
            tool_messages = [message for message in actual["request_messages"][1] if message.get("role") == "tool"]
            if len(tool_messages) != 1:
                raise AssertionError(f"expected one masked tool observation, got {tool_messages!r}")
            observation = str(tool_messages[0].get("content", ""))
            if "private-token-456" in observation or not (
                "<SECRET_TOKEN>" in observation or "[SECRET:" in observation
            ):
                raise AssertionError(f"known secret was not masked in tool output: {observation!r}")
        if expected.get("sovereign_secret_masked_tool_output"):
            tool_messages = [message for message in actual["request_messages"][1] if message.get("role") == "tool"]
            if len(tool_messages) != 1:
                raise AssertionError(f"expected one sovereign-mode tool observation, got {tool_messages!r}")
            observation = str(tool_messages[0].get("content", ""))
            if "private-token-456" in observation or not (
                "<SECRET_TOKEN>" in observation or "[SECRET:" in observation
            ):
                raise AssertionError(f"sovereign mode did not mask detected secret in tool output: {observation!r}")
        if "error_category" in expected and actual.get("error_category") != expected["error_category"]:
            raise AssertionError(f"error category expected {expected['error_category']}, got {actual.get('error_category')}")
        if "tool_calls" in expected and actual["tool_calls"] != expected["tool_calls"]:
            raise AssertionError(f"tool_calls expected {expected['tool_calls']}, got {actual['tool_calls']}")
        for field in ("prompt_tokens", "completion_tokens", "total_tokens"):
            if field in expected and actual[field] != expected[field]:
                raise AssertionError(f"{field} expected {expected[field]}, got {actual[field]}")
        if "total_cost_usd" in expected and abs(actual["total_cost_usd"] - expected["total_cost_usd"]) > 1e-12:
            raise AssertionError(f"total_cost_usd expected {expected['total_cost_usd']}, got {actual['total_cost_usd']}")
        if "structured_output_validated" in expected and actual["verification"].get("structured_output_validated") != expected["structured_output_validated"]:
            raise AssertionError(f"structured output validation expected {expected['structured_output_validated']}, got {actual['verification']!r}")
        if "state" in expected and actual["state"] != expected["state"]:
            raise AssertionError(f"state expected {expected['state']}, got {actual['state']}")
        if "portable_helper_results" in expected and actual.get("portable_helper_results") != expected["portable_helper_results"]:
            raise AssertionError(f"portable Rust helper behavior differed: {actual.get('portable_helper_results')!r}")
        if "event_callback_results" in expected and actual.get("event_callback_results") != expected["event_callback_results"]:
            raise AssertionError(f"event callback behavior differed: {actual.get('event_callback_results')!r}")
        if "http_server_policy_results" in expected and actual.get("http_server_policy_results") != expected["http_server_policy_results"]:
            raise AssertionError(f"HTTP server policy behavior differed: {actual.get('http_server_policy_results')!r}")
        if "http_socket_results" in expected and actual.get("http_socket_results") != expected["http_socket_results"]:
            raise AssertionError(f"HTTP server socket behavior differed: {json.dumps(actual.get('http_socket_results'), indent=1)}")
        if "tool_error_results" in expected and actual.get("tool_error_results") != expected["tool_error_results"]:
            raise AssertionError(f"host tool failure handling differed: {actual.get('tool_error_results')!r}")
        if "tool_error_code" in expected:
            # The code Rust ended the run with, seen through the SDK's error class: every code has exactly one catalogue type, and the
            # runner reports the class it caught.
            catalogue = json.loads((ROOT / "crates" / "ish-core" / "schemas" / "error-codes.json").read_text(encoding="utf-8"))["codes"]
            wanted = catalogue[expected["tool_error_code"]]["type"]
            if (actual.get("tool_error_results") or {}).get("error_type") != wanted:
                raise AssertionError(f"the run did not end with the error class of code {expected['tool_error_code']!r} ({wanted}): {actual.get('tool_error_results')!r}")
        if case["kind"] == "filled_members":
            # Every case of filled_members.json ran (a runner may not skip one) and none showed a filled member.
            filled = actual.get("filled_members_results") or {}
            wanted = len(json.loads((HERE / "filled_members.json").read_text(encoding="utf-8"))["cases"])
            if filled.get("cases_run") != wanted:
                raise AssertionError(f"{sdk}: filled_members ran {filled.get('cases_run')} of {wanted} cases; a runner may not skip one")
            if filled.get("failures"):
                raise AssertionError("\n".join(f"{sdk}: {failure}" for failure in filled["failures"]))
        # These public-surface probes must match their complete expected result.
        for key in ("agent_run_options_results", "agent_run_host_overrides_results", "fleet_registered_order_results", "fleet_drains_to_completed_results", "wasi_module_bytes_results",
                    "host_subagent_usage_results", "fleet_job_usage_results", "stream_attempts_results", "chunk_refused_results", "pinned_close_results", "sandbox_backend_results", "sandbox_backend_sessions_results", "sandbox_container_options_results",
                    "durable_state_results", "storage_connector_results", "session_functions_results"):
            check_result(expected, output, key)
        # u-errors: each unified behaviour reports one result object per case kind; every runner must match.
        for key in ("host_tool_approval_results", "stream_pull_results", "cancel_code_results", "queued_tool_after_cancel_results", "tool_timeout_code_results", "host_failure_codes_results", "workflow_pending_raise_results", "event_bus_wait_results", "json_numbers_results", "cancellation_wait_results", "wire_contract_results",
                    # the simple API (0.2.0): one result object per case kind.
                    "public_runs_results", "public_surface_results", "no_client_results", "agent_run_forms_results", "agent_stream_definition_results", "async_tool_blocking_run_results", "function_answers_later_results", "agent_borrows_context_results", "agent_skill_paths_results", "tool_skill_catalog_results", "eval_suite_store_results", "facade_required_positional_results", "facade_bare_result_results", "mailbox_path_results", "store_warnings_results", "workflow_run_graph_results", "stream_result_early_results", "optional_function_option_results", "first_use_error_results", "side_effect_idempotency_results", "sandbox_call_of_a_host_tool_results", "function_less_host_values_results",
                    # leftovers: the agent surface every SDK exposes the same way (one result object per case kind).
                    "agent_workflows_results", "agent_resume_claim_results", "agent_stream_policy_results", "agent_sse_results", "agent_sse_forms_results",
                    "agent_history_results", "agent_call_forms_results", "agent_registration_forms_results",
                    "agent_stream_forms_results", "agent_policy_forms_results", "host_handler_forms_results",
                    "refused_handler_notice_results", "callable_requirements_results", "host_argument_checks_results",
                    "required_member_missing_results", "host_primitive_without_descriptor_results", "json_schema_members_results"):
            if key in expected and actual.get(key) != expected[key]:
                raise AssertionError(f"{key} differed: {actual.get(key)!r}")
        # What reached the provider, for the cases that state it whole.
        for key in ("request_messages", "request_tools"):
            if key in expected and actual[key] != expected[key]:
                raise AssertionError(f"{key} differed: {actual[key]!r}")
        if "host_subagent_results" in expected and actual.get("host_subagent_results") != expected["host_subagent_results"]:
            raise AssertionError(f"host subagent callback behavior differed: {actual.get('host_subagent_results')!r}")
        if "second_request_tool_message" in expected:
            tool_messages = [
                message.get("content") for message in actual["request_messages"][1] if message.get("role") == "tool"
            ]
            if tool_messages != [expected["second_request_tool_message"]]:
                raise AssertionError(f"Rust-owned tool result differed: {tool_messages!r}")
        if case["kind"] == "host_subagent_callback" and actual["request_tools"]:
            request_tools = actual["request_tools"][0]
            tool_names = [item.get("function", {}).get("name") for item in request_tools]
            if tool_names != ["task"]:
                raise AssertionError(f"host subagent callback must expose the shared task tool, got {tool_names!r}")
            schema = request_tools[0]["function"].get("parameters", {})
            if schema.get("properties", {}).get("subagent_name", {}).get("enum") != ["reviewer"]:
                raise AssertionError(f"host subagent schema differs from the Rust task schema: {schema!r}")
        if "context_result_publication" in expected and actual["context_result_publication"] != expected["context_result_publication"]:
            raise AssertionError(f"accepted tool result context publication differed: {actual['context_result_publication']!r}")
        if "trace_context_results" in expected and actual["trace_context_results"] != expected["trace_context_results"]:
            raise AssertionError(f"trace context parent/span results differed: {actual['trace_context_results']!r}")
        if "checkpoint_results" in expected and actual["checkpoint_results"] != expected["checkpoint_results"]:
            raise AssertionError(f"checkpoint resume results differed: {actual['checkpoint_results']!r}")
        if "workflow_results" in expected and actual["workflow_results"] != expected["workflow_results"]:
            raise AssertionError(f"workflow approval/resume/replay mismatch: {actual['workflow_results']!r}")
        if "evaluation_results" in expected and actual["evaluation_results"] != expected["evaluation_results"]:
            raise AssertionError(f"evaluation artifact/gate mismatch: {actual['evaluation_results']!r}")
        if "persistence_results" in expected and actual["persistence_results"] != expected["persistence_results"]:
            raise AssertionError(f"persistence claim/replay mismatch: {actual['persistence_results']!r}")
        if "persistence_limit_results" in expected and actual["persistence_limit_results"] != expected["persistence_limit_results"]:
            raise AssertionError(f"persistence numeric limit mismatch: {actual['persistence_limit_results']!r}")
        if "tool_metadata_results" in expected and actual["tool_metadata_results"] != expected["tool_metadata_results"]:
            raise AssertionError(f"tool metadata batching mismatch: {actual['tool_metadata_results']!r}")
        if "document_search_contains" in expected:
            documents = actual["document_results"] or {}
            if expected["document_search_contains"] not in str(documents.get("search", "")):
                raise AssertionError(f"document search missed expected text: {documents}")
            if expected["document_read_contains"] not in str(documents.get("read", "")):
                raise AssertionError(f"document line read missed expected text: {documents}")
            for field, expected_field, output_field in (
                ("sections", "document_sections_contains", "sections"),
                ("section", "document_section_contains", "section"),
            ):
                if expected[expected_field] not in str(documents.get(output_field, "")):
                    raise AssertionError(f"document operation {field} missed {expected[expected_field]!r}: {documents}")
            for field, expected_field in (
                ("formatted_slice", "document_context_formatted_contains"),
                ("formatted_search", "document_context_search_contains"),
                ("list_formatted", "document_context_list_contains"),
            ):
                if expected[expected_field] not in str(documents.get(field, "")):
                    raise AssertionError(f"context operation {field} missed expected text: {documents!r}")
            for field, expected_field in (
                ("lines", "document_context_read_lines_contains"),
                ("bytes", "document_context_read_bytes_contains"),
            ):
                if expected[expected_field] not in str((documents.get(field) or {}).get("content", "")):
                    raise AssertionError(f"context operation {field} missed expected text: {documents!r}")
            grep_matches = documents.get("grep") or []
            if len(grep_matches) != 1 or grep_matches[0].get("line_number") != 3:
                raise AssertionError(f"context grep result differed: {grep_matches!r}")
            for field, expected_field in (
                ("patch_revision", "document_context_patch_revision"),
                ("append_revision", "document_context_append_revision"),
                ("replace_revision", "document_context_replace_revision"),
                ("edited_text", "document_context_edited_text"),
                ("storage_file_content", "document_context_storage_file_content"),
            ):
                if documents.get(field) != expected[expected_field]:
                    raise AssertionError(f"context operation {field} expected {expected[expected_field]!r}, got {documents.get(field)!r}")
            context_tool_names = documents.get("context_tool_names") or []
            if "blackboard" not in context_tool_names:
                raise AssertionError(f"context initialization omitted the Blackboard tool: {context_tool_names!r}")
            if expected["document_context_blackboard_read_contains"] not in str(documents.get("blackboard_read", "")):
                raise AssertionError(f"initialized Blackboard tool did not read its write: {documents!r}")
            if documents.get("revision_conflict_detected") is not expected["document_context_revision_conflict_detected"]:
                raise AssertionError(f"context optimistic-revision conflict behavior differed: {documents!r}")
            if documents.get("default_overloads_match_explicit") != expected["document_context_default_overloads_match_explicit"]:
                raise AssertionError(f"context default/partial overload behavior differed: {documents.get('default_overloads_match_explicit')!r}")
            if documents.get("negative_limit_errors") != expected["document_context_negative_limit_errors"]:
                raise AssertionError(f"context negative-limit error text differed: {documents.get('negative_limit_errors')!r}")
            for field, expected_field in (
                ("project", "document_context_project_contains"),
                ("patched_project", "document_context_patched_project_contains"),
            ):
                if expected[expected_field] not in str(documents.get(field, "")):
                    raise AssertionError(f"context operation {field} omitted {expected[expected_field]!r}: {documents!r}")
        if "filesystem_tool_names" in expected:
            sandbox = actual["sandbox_web_results"] or {}
            if sandbox.get("filesystem_tool_names") != expected["filesystem_tool_names"]:
                raise AssertionError(f"filesystem tool catalog differed: {sandbox!r}")
            if sandbox.get("web_tool_names") != expected["web_tool_names"]:
                raise AssertionError(f"web tool catalog differed: {sandbox!r}")
            if not str(sandbox.get("file_url_error", "")).startswith(expected["file_url_error_prefix"]):
                raise AssertionError(f"local file URL was not rejected by shared web policy: {sandbox!r}")
            if sandbox.get("filesystem_boundaries") != expected["filesystem_boundaries"]:
                raise AssertionError(f"filesystem defaults and boundaries differed: {sandbox!r}")
            if sandbox.get("filesystem_operations") != expected["filesystem_operations"]:
                raise AssertionError(f"filesystem operation behavior differed: {sandbox!r}")
            for field in ("wasi_execution", "network_domain_checks"):
                if field in expected and sandbox.get(field) != expected[field]:
                    raise AssertionError(f"{field} differed: {sandbox!r}")
        if "protocol_results" in expected and actual["protocol_results"] != expected["protocol_results"]:
            raise AssertionError(f"MCP/A2A/AG-UI observations differed: {actual['protocol_results']!r}")
        if "operation_sequence" in case and "operation_sequence_results" not in expected:
            raise AssertionError("a case with an operation_sequence must state expected.operation_sequence_results")
        if "operation_sequence_results" in expected and actual["operation_sequence_results"] != expected["operation_sequence_results"]:
            raise AssertionError(f"operation sequence results differed: {actual['operation_sequence_results']!r}")
        if "mailbox_a2a_limit_results" in expected and actual["mailbox_a2a_limit_results"] != expected["mailbox_a2a_limit_results"]:
            raise AssertionError(f"mailbox/A2A limit observations differed: {actual['mailbox_a2a_limit_results']!r}")
        if "protocol_event_probes" in expected and actual.get("protocol_event_probes") != expected["protocol_event_probes"]:
            raise AssertionError(f"protocol/event wire-state observations differed: {actual.get('protocol_event_probes')!r}")
        if "catalog_contains" in expected:
            skills = actual["skill_results"] or {}
            if expected["catalog_contains"] not in str(skills.get("catalog_prompt", "")):
                raise AssertionError(f"skill catalog prompt omitted the registered skill: {skills}")
            if skills.get("catalog_compact_prompt") != expected["catalog_compact_prompt"]:
                raise AssertionError(f"compact skill catalog prompt differed: {skills!r}")
            if skills.get("invalid_catalog_format_rejected") is not expected["invalid_catalog_format_rejected"]:
                raise AssertionError(f"invalid skill catalog format handling differed: {skills!r}")
            for key in ("search_names", "activation_content", "second_activation_content", "active_skills", "evicted"):
                if skills.get(key) != expected[key]:
                    raise AssertionError(f"skill result {key} expected {expected[key]!r}, got {skills.get(key)!r}")
            for key in ("reference_files", "reference_text", "reference_frontmatter", "reference_body"):
                if skills.get(key) != expected[key]:
                    raise AssertionError(f"skill filesystem result {key} expected {expected[key]!r}, got {skills.get(key)!r}")
            for key in ("loaded_skills", "load_diagnostic_count", "duplicate_loaded_skills",
                        "removed", "removed_again", "removed_skill_is_missing"):
                if skills.get(key) != expected[key]:
                    raise AssertionError(f"skill catalog management result {key} expected {expected[key]!r}, got {skills.get(key)!r}")
        if "skill_limit_results" in expected:
            skill_limits = actual["skill_limit_results"] or {}
            for key, value in expected["skill_limit_results"].items():
                if skill_limits.get(key) != value:
                    raise AssertionError(f"skill limit result {key} expected {value!r}, got {skill_limits.get(key)!r}")
        if "assembled_prompt" in expected:
            prompts = actual["prompt_results"] or {}
            if prompts.get("assembled_prompt") != expected["assembled_prompt"]:
                raise AssertionError(f"assembled prompt expected {expected['assembled_prompt']!r}, got {prompts.get('assembled_prompt')!r}")
            if prompts.get("cacheable_block") != expected["cacheable_block"]:
                raise AssertionError(f"cacheable block expected {expected['cacheable_block']!r}, got {prompts.get('cacheable_block')!r}")
        if "blob_text" in expected:
            data_plane = actual["data_plane_results"] or {}
            for key in ("object_text", "blob_text", "blob_mime_type", "blob_default_mime_type", "blob_cache_capacity_bytes",
                        "blob_cached_bytes_before_clear", "blob_path_matches_metadata", "blob_contains",
                        "blob_cached_bytes_after_clear", "blob_contains_after_clear",
                        "blob_override_capacity_bytes", "blob_override_cached_bytes", "blob_override_text",
                        "blob_max_capacity_bytes", "blob_rejects_negative_capacity", "blob_rejects_unsafe_capacity",
                        "scratchpad_value", "scratchpad_timestamp", "scratchpad_node_id",
                        *(key for key in expected if key.startswith("object_") and key != "object_text")):
                if data_plane.get(key) != expected[key]:
                    raise AssertionError(f"data-plane result {key} expected {expected[key]!r}, got {data_plane.get(key)!r}")
        if case["kind"] == "model_decisions_api" and "answers" in expected:
            decisions = actual["decision_results"] or {}
            for key in ("model", "provider", "answers", "input_tokens", "output_tokens"):
                if decisions.get(key) != expected[key]:
                    raise AssertionError(f"model decision result {key} expected {expected[key]!r}, got {decisions.get(key)!r}")
        if "security_results" in expected:
            security = actual["security_results"] or {}
            for key, expected_value in expected["security_results"].items():
                if security.get(key) != expected_value:
                    raise AssertionError(f"security result {key} expected {expected_value!r}, got {security.get(key)!r}")
        if "plan_steps" in expected:
            plan = actual["plan_results"] or {}
            if plan.get("steps") != expected["plan_steps"]:
                raise AssertionError(f"plan steps expected {expected['plan_steps']!r}, got {plan.get('steps')!r}; tool arguments={actual.get('tool_arguments')!r}")
            if plan.get("markdown") != expected["plan_markdown"]:
                raise AssertionError(f"plan markdown expected {expected['plan_markdown']!r}, got {plan.get('markdown')!r}")
        if "agent_tool_names" in expected:
            names = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            if names != expected["agent_tool_names"]:
                raise AssertionError(f"agent tool catalog expected {expected['agent_tool_names']!r}, got {names!r}")
        if "agents_md_initial" in expected:
            memory = actual["memory_results"] or {}
            if memory.get("initial") != expected["agents_md_initial"]:
                raise AssertionError(f"AGENTS.md initial contents differed: {memory.get('initial')!r}")
            for fragment in expected["agents_md_contains"]:
                if fragment not in str(memory.get("final", "")):
                    raise AssertionError(f"AGENTS.md updated contents omitted {fragment!r}: {memory.get('final')!r}")
        if "memory_results" in expected:
            memory = actual["memory_results"] or {}
            for field, expected_value in expected["memory_results"].items():
                if field == "recall_contains":
                    if expected_value not in str(memory.get(field, "")):
                        raise AssertionError(f"memory recall omitted {expected_value!r}: {memory}")
                elif field == "prompt_contains":
                    if expected_value not in str(memory.get(field, "")):
                        raise AssertionError(f"memory prompt omitted {expected_value!r}: {memory}")
                elif memory.get(field) != expected_value:
                    raise AssertionError(f"memory result {field} expected {expected_value!r}, got {memory.get(field)!r}")
            tool_names = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            if sorted(tool_names) != sorted(expected["memory_results"]["tool_names"]):
                raise AssertionError(f"agent memory tools expected {expected['memory_results']['tool_names']!r}, got {tool_names!r}")
            tool_messages = [message for message in actual["request_messages"][2] if message.get("role") == "tool"]
            if len(tool_messages) != 2 or tool_messages[0].get("content") != '{"ok":true}' or "Quartz ledger invoice INV-42." not in str(tool_messages[1].get("content", "")):
                raise AssertionError(f"memory tools did not return equivalent persist and recall results: {tool_messages!r}")
        if "event_topic" in expected:
            event = actual["event_results"] or {}
            checks = {
                "topic": expected["event_topic"],
                "source": expected["event_source"],
                "payload": expected["event_payload"],
                "lagged": expected["event_lagged"],
                "count": 1,
                "default_limit_count": expected["event_default_limit_count"],
                "zero_limit_count": expected["event_zero_limit_count"],
                "negative_limit_error": expected["event_negative_limit_error"],
                "inbox_since_zero_count": expected["inbox_since_zero_count"],
                "inbox_since_future_count": expected["inbox_since_future_count"],
                "mailbox_stats_len": expected["mailbox_stats_len"],
                "mailbox_stats_has_bytes": expected["mailbox_stats_has_bytes"],
                "single_quota_override_len": expected["single_quota_override_len"],
                "closed_mailbox_rejected": expected["closed_mailbox_rejected"],
            }
            if "event_telemetry_tags" in expected:
                checks["telemetry_tags"] = expected["event_telemetry_tags"]
            if event != checks:
                raise AssertionError(f"event bus poll expected {checks!r}, got {event!r}")
        if "injected_message" in expected:
            messages = actual["request_messages"][0]
            if not any(message.get("content") == expected["injected_message"] for message in messages):
                raise AssertionError("before_model injected message is absent from the captured model request")
        # the simple API: what the provider received from the agent definition (per model call)
        if "request_user_prompts" in expected:
            prompts = [next((m.get("content") for m in reversed(messages) if m.get("role") == "user"), None)
                       for messages in actual["request_messages"]]
            if prompts != expected["request_user_prompts"]:
                raise AssertionError(f"user prompts expected {expected['request_user_prompts']!r}, got {prompts!r}")
        if "request_tool_names" in expected:
            offered = [[item.get("function", {}).get("name") for item in tools] for tools in actual["request_tools"]]
            if offered != expected["request_tool_names"]:
                raise AssertionError(f"tool names offered expected {expected['request_tool_names']!r}, got {offered!r}")
        if "system_prompt" in expected:
            system_messages = [m.get("content") for m in actual["request_messages"][0] if m.get("role") == "system"]
            if system_messages != [expected["system_prompt"]]:
                raise AssertionError(f"system prompt expected {expected['system_prompt']!r}, got {system_messages!r}")
        if "system_prompt_in_order" in expected:
            # every request of the case's runs (the first request is the harness's own) has one system message, which holds
            # each of these once and in this order
            for messages in actual["request_messages"][1:]:
                system = [str(m.get("content")) for m in messages if m.get("role") == "system"]
                wanted = expected["system_prompt_in_order"]
                if len(system) != 1 or [system[0].count(text) for text in wanted] != [1] * len(wanted):
                    raise AssertionError(f"the system prompt does not hold each of {wanted!r} once: {system!r}")
                if sorted(wanted, key=system[0].index) != wanted:
                    raise AssertionError(f"the system prompt does not hold {wanted!r} in this order: {system[0]!r}")
        if "repair_feedback" in expected:
            if len(actual["request_messages"]) != expected["model_calls"]:
                raise AssertionError("repair case did not produce the expected number of requests")
            if not any(expected["repair_feedback"] in str(message.get("content", ""))
                       for message in actual["request_messages"][-1]):
                raise AssertionError(f"repair feedback {expected['repair_feedback']!r} missing from final request")
        if "last_request_contains" in expected:
            last = json.dumps(actual["request_messages"][-1])
            for text in expected["last_request_contains"]:
                if json.dumps(text)[1:-1] not in last:
                    raise AssertionError(f"the last request does not hold {text!r}; its last messages: {json.dumps(actual['request_messages'][-1][-3:])[:3000]}")
        if "user_messages_sent" in expected:
            check_user_messages_sent(expected["user_messages_sent"], actual["request_messages"])
        if "last_request_lacks" in expected:
            last = json.dumps(actual["request_messages"][-1])
            for text in expected["last_request_lacks"]:
                if json.dumps(text)[1:-1] in last:
                    raise AssertionError(f"the last request still holds {text!r}")
        if "circuit_breaker_marker" in expected:
            messages = actual["request_messages"][-1]
            if not any(expected["circuit_breaker_marker"] in str(message.get("content", "")) for message in messages):
                raise AssertionError("circuit-breaker intervention is absent from the next provider request")
        if "verification_status" in expected:
            verification = actual["verification"] or {}
            if verification.get("status") != expected["verification_status"]:
                raise AssertionError(f"verification status mismatch: {verification}")
            missing = verification.get("missing_artifacts", [])
            if len(missing) != expected["missing_artifact_count"]:
                raise AssertionError(f"expected one missing artifact, got {missing}")
            if missing and missing != [case["artifact_path"]]:
                raise AssertionError(f"unexpected missing artifact path: {missing[0]}")
        if case["kind"] == "tool_lifecycle":
            if not actual["request_tools"] or actual["request_tools"][0][0]["function"]["name"] != "echo":
                raise AssertionError("tool schema was not sent as the expected echo function")
            tool_messages = [m for m in actual["request_messages"][1] if m.get("role") == "tool"]
            if len(tool_messages) != 1 or tool_messages[0].get("content") != expected.get("tool_result", "received:conformance-mutated"):
                raise AssertionError(f"mutated tool result absent from second model request: {tool_messages}")
        if case["kind"] == "approved_action_tool":
            tool_messages = [m for m in actual["request_messages"][1] if m.get("role") == "tool"]
            if len(tool_messages) != 1 or tool_messages[0].get("content") != "received:approved":
                raise AssertionError(f"approved host tool call did not execute exactly once: {tool_messages}")
        if case["kind"] in ("portable_subagent", "portable_subagent_tool_allowlist", "portable_subagent_defaults"):
            first_tools = actual["request_tools"][0]
            if not any(item.get("function", {}).get("name") == "task" for item in first_tools):
                raise AssertionError("portable subagent dispatch schema was not sent to the parent model")
            child_user_messages = [m.get("content", "") for m in actual["request_messages"][1] if m.get("role") == "user"]
            if not any(expected["subagent_prompt"] in str(message) for message in child_user_messages):
                raise AssertionError(f"subagent prompt was not passed to the child model: {child_user_messages!r}")
        if case["kind"] == "portable_subagent_tool_allowlist":
            child_tools = [item.get("function", {}).get("name") for item in actual["request_tools"][1]]
            if not set(expected["allowed_child_tools"]).issubset(child_tools):
                raise AssertionError(f"child tool allowlist omitted allowed tools: {child_tools!r}")
            if set(expected["excluded_child_tools"]) & set(child_tools):
                raise AssertionError(f"child tool allowlist exposed excluded tools: {child_tools!r}")
        if case["kind"] in ("portable_subagent_nested", "portable_subagent_depth"):
            first_tool_names = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            if case["kind"] == "portable_subagent_depth":
                expected_root_tools = set(expected["context_tool_names"]) | {"task"}
                if set(first_tool_names) != expected_root_tools or len(first_tool_names) != len(expected_root_tools):
                    raise AssertionError(f"depth case root tool catalog differed from the exact context/subagent contract: {first_tool_names!r}")
            elif not set(expected["context_tool_names"]).issubset(first_tool_names):
                raise AssertionError(f"context attachment did not mount all expected tools: {first_tool_names!r}")
            parent_tool_messages = [m for m in actual["request_messages"][1] if m.get("role") == "tool"]
            if not parent_tool_messages or not all(fragment in str(parent_tool_messages[0].get("content", "")) for fragment in expected["context_tool_result_contains"]):
                raise AssertionError(f"initialized blackboard tool did not return the context keys: {parent_tool_messages!r}")
        if case["kind"] == "portable_subagent_nested":
            for index in (2, 3):
                messages = actual["request_messages"][index]
                serialized = json.dumps(messages, ensure_ascii=False)
                if not all(fragment in serialized for fragment in expected["scoped_data_fragments"]):
                    raise AssertionError(f"nested request {index} omitted relevant source data: {serialized}")
                if any(fragment in serialized for fragment in expected["excluded_data_fragments"]):
                    raise AssertionError(f"nested request {index} leaked unrelated source data: {serialized}")
            child_system = "\n".join(str(message.get("content", "")) for message in actual["request_messages"][2] if message.get("role") == "system")
            if expected["nested_subagent_prompt"] not in child_system:
                raise AssertionError(f"nested child system prompt omitted configured verifier: {child_system!r}")
        if case["kind"] == "portable_subagent_depth":
            if expected["auditor_model"] in actual["request_models"]:
                raise AssertionError(f"depth-limited auditor was dispatched: {actual['request_models']!r}")
            reviewer_request = json.dumps(actual["request_messages"][2], ensure_ascii=False)
            verifier_request = json.dumps(actual["request_messages"][3], ensure_ascii=False)
            if expected["reviewer_prompt_marker"] not in reviewer_request:
                raise AssertionError(f"reviewer did not inherit pass_by_reference: {reviewer_request!r}")
            if "[Source Data — invoice_data]" in reviewer_request:
                raise AssertionError("reviewer received inlined data instead of a context reference")
            if expected["verifier_prompt_marker"] not in verifier_request or expected["verifier_data_fragment"] not in verifier_request:
                raise AssertionError(f"verifier did not apply pass_by_reference=false override: {verifier_request!r}")
            if expected["depth_error"] not in str(actual["content"]):
                raise AssertionError(f"depth boundary error missing from direct subagent result: {actual['content']!r}")
            if actual["model_calls"] != 4:
                raise AssertionError(f"depth rejection triggered an unexpected model call: {actual['request_models']!r}")
        if case["kind"] == "implicit_context":
            expected_tools = set(expected["context_tool_names"])
            first_tools = [item.get("function", {}).get("name") for item in actual["request_tools"][0]]
            if set(first_tools) != expected_tools or len(first_tools) != len(expected_tools):
                raise AssertionError(f"implicit context did not expose the exact six-tool catalog: {first_tools!r}")
            if actual["model_calls"] != expected["model_calls"]:
                raise AssertionError(f"implicit context persistence used {actual['model_calls']} model calls")
            second_run_tool_results = [
                message.get("content") for message in actual["request_messages"][3]
                if message.get("role") == "tool"
            ]
            if expected["persisted_value"] not in [str(value) for value in second_run_tool_results]:
                raise AssertionError(f"implicit context value did not survive between runs: {second_run_tool_results!r}")
            results = actual.get("implicit_context_results") or {}
            if results.get("first_content") != expected["first_run_content"]:
                raise AssertionError(f"first implicit-context run result differed: {results!r}")
            if results.get("second_content") != expected["content"]:
                raise AssertionError(f"second implicit-context run result differed: {results!r}")
        expected.require_checked(case.get("id", case["kind"]))
        return actual
    finally:
        server.shutdown()
        server.server_close()
        if case_file is not None:
            case_file.unlink(missing_ok=True)
        mcp_notification_marker.unlink(missing_ok=True)
        trace_file.unlink(missing_ok=True)
        shutil.rmtree(home, ignore_errors=True)
        if artifact_path is not None:
            artifact_path.unlink(missing_ok=True)


def native_library_crate_dirs():
    """Directories of ish-core and every workspace crate it (transitively) depends on: the real inputs of libish_core.
    Dependents such as the generated ish-harness SDK crate are not inputs, so their output never makes the library look stale."""
    metadata = json.loads(_tool_run(["cargo", "metadata", "--offline", "--format-version", "1", "--no-deps"],
                                    cwd=ROOT, check=True, capture_output=True, text=True).stdout)
    packages = {package["name"]: package for package in metadata["packages"]}
    pending, seen = ["ish-core"], set()
    while pending:
        name = pending.pop()
        if name in seen:
            continue
        seen.add(name)
        pending.extend(dep["name"] for dep in packages[name]["dependencies"] if dep.get("path"))
    return [Path(packages[name]["manifest_path"]).parent for name in sorted(seen)]


def newest_rust_input_mtime():
    """Latest modification time among sources that feed the native artifacts (ish-core and its dependency crates only)."""
    inputs = [ROOT / "Cargo.toml", ROOT / "Cargo.lock"]
    for crate_dir in native_library_crate_dirs():
        inputs += [*crate_dir.joinpath("src").rglob("*.rs"), crate_dir / "Cargo.toml", *crate_dir.joinpath("schemas").rglob("*.json"),
                   *crate_dir.glob("build.rs")]
    return max((path.stat().st_mtime for path in inputs if path.is_file()), default=0.0)


def stale_typescript_build():
    """Why the built TypeScript SDK, which its runner imports, is not the one of the sources; None when it is."""
    package = ROOT / "sdks" / "typescript"
    built = package / "dist" / "index.js"
    remedy = "run `npm run build` in sdks/typescript"
    if not built.is_file():
        return f"{built} is missing: {remedy}"
    sources = [*package.joinpath("src").rglob("*.ts"), package / "tsconfig.json"]
    if built.stat().st_mtime < max(path.stat().st_mtime for path in sources):
        return f"{built} is older than the TypeScript sources: {remedy}"
    return None


def ensure_native_artifacts_current(sdks):
    """Refuse to run SDK cases against native artifacts older than the Rust sources, or a TypeScript build older than its own.

    A stale library silently runs old behavior, so a "pass" would say nothing
    about the current tree. The shared C library, which every SDK loads, is rebuilt
    automatically. Set
    ISH_CONFORMANCE_ALLOW_STALE=1 to bypass (for prebuilt artifacts whose
    timestamps do not reflect their sources).
    """
    if os.environ.get("ISH_CONFORMANCE_ALLOW_STALE") == "1":
        return
    newest = newest_rust_input_mtime()
    stale = []
    user_supplied = bool(os.environ.get("ISH_NATIVE_LIBRARY"))
    if SDK_LIB.is_file() and SDK_LIB.stat().st_mtime < newest:
        if user_supplied:
            stale.append(f"{SDK_LIB} (ISH_NATIVE_LIBRARY) is older than the Rust sources")
        else:
            print(f"native library {SDK_LIB.name} is older than the Rust sources; rebuilding", flush=True)
            _tool_run(["cargo", "build", "--release", "-p", "ish-core"], cwd=ROOT, check=True)
    # Every SDK reaches Rust through the same shared C library (SDK_LIB), checked above.
    if "typescript" in sdks and (reason := stale_typescript_build()):
        stale.append(reason)
    if stale:
        raise SystemExit("stale build artifacts would make these results meaningless:\n  - "
                         + "\n  - ".join(stale)
                         + "\nRebuild them, or set ISH_CONFORMANCE_ALLOW_STALE=1 to run anyway.")


def credential_variables() -> list[str]:
    """Every environment variable ish reads a credential or a provider endpoint from, as the core lists them:
    `STANDARD_SECRET_VARIABLES` (crates/ish-caps/src/shell.rs) and the names `api_key_env_names` and `base_url_env_names`
    return (crates/ish-models/src/config.rs). Read from the Rust source, so a name the core adds is scrubbed here too."""
    shell = (ROOT / "crates/ish-caps/src/shell.rs").read_text(encoding="utf-8")
    config = (ROOT / "crates/ish-models/src/config.rs").read_text(encoding="utf-8")
    names: set[str] = set()
    secrets = re.search(r"pub const STANDARD_SECRET_VARIABLES: &\[&str\] = &\[(.*?)\];", shell, re.S)
    if secrets:
        names |= set(re.findall(r'"([A-Z0-9_]+)"', secrets.group(1)))
    for function in ("api_key_env_names", "base_url_env_names"):
        body = re.search(rf"pub fn {function}\(provider: &str\)[^{{]*\{{(.*?)\n\}}", config, re.S)
        if body:
            names |= set(re.findall(r'"([A-Z][A-Z0-9_]+)"', body.group(1)))
    if not secrets or len(names) < 4:
        raise SystemExit("could not read the credential variables from crates/ish-caps/src/shell.rs and crates/ish-models/src/config.rs")
    return sorted(names)


def scrub_credentials(environment) -> list[str]:
    """Remove every credential and provider-endpoint variable (`credential_variables`) from `environment`, so no SDK runner,
    build or Rust test started from here can send a real key anywhere; the names removed."""
    removed = [name for name in credential_variables() if name in environment]
    for name in removed:
        del environment[name]
    return removed


def run_gates():
    """What must hold before any case runs: the public API inventories regenerated from this tree, and the static gates."""
    completed = _tool_run([sys.executable, str(HERE / "public_api_inventory.py")],
                               cwd=ROOT, text=True, capture_output=True)  # the six API locks, recorded with their hashes
    if completed.returncode:
        raise SystemExit(f"public API inventory regeneration failed:\n{completed.stdout}\n{completed.stderr}")
    # The JSON rustdoc needs unstable options; it builds in its own target directory, because a build script that runs under
    # RUSTC_BOOTSTRAP records nightly-only features as available and a later stable build sharing the directory reuses that.
    rustdoc_env = os.environ.copy()
    rustdoc_env["CARGO_TARGET_DIR"] = str(RUSTDOC_TARGET_DIR)
    rustdoc_env["RUSTC_BOOTSTRAP"] = "1"
    rustdoc_env["RUSTDOCFLAGS"] = "-Z unstable-options --output-format json"
    completed = _tool_run(["cargo", "doc", "--workspace", "--no-deps"], cwd=ROOT,
                               env=rustdoc_env, text=True, capture_output=True)
    if completed.returncode:
        raise SystemExit(f"Rust public API extraction failed:\n{completed.stdout}\n{completed.stderr}")
    completed = _tool_run([sys.executable, str(HERE / "rust_public_api_inventory.py")],
                               cwd=ROOT, text=True, capture_output=True)
    if completed.returncode:
        raise SystemExit(f"Rust API inventory regeneration failed:\n{completed.stdout}\n{completed.stderr}")
    for gate in (
        "check_readme_quickstarts.py",
        "check_source_ownership.py",
        "check_wrapper_only.py",
        "check_portable_abi_parity.py",
        "check_sdk_signature_parity.py",
        "check_sdk_feature_parity.py",
        "check_sdk_size_budget.py",
        "check_conformance_coverage.py",
        "../generator/check_generated.py",
    ):
        completed = _tool_run([sys.executable, str(HERE / gate)], cwd=ROOT,
                                   text=True, capture_output=True)
        if completed.returncode:
            raise SystemExit(f"{gate} failed before conformance execution:\n{completed.stdout}\n{completed.stderr}")


def compare_case(report, case, sdk):
    """Holds the observation of one SDK against the first one kept for the case."""
    result = report["results"][case["id"]][sdk]
    # Cross-SDK equivalence checks compare semantic observations, not runtime metadata.
    comparable = number_generated_call_ids(normalize_for_cross_sdk_comparison(
        # trace_id is a fresh random id per run; its format is checked per case.
        {key: value for key, value in form_independent(platform_independent(result, case), case, sdk).items()
         if key != "trace_id"}
    ))
    canonical = report.setdefault("canonical", {}).setdefault(case["id"], comparable)
    if comparable != canonical:
        report["errors"].append({"case": case["id"], "sdk": sdk, "error": DIFFERS})
        print(f"FAIL {case['id']} {sdk}: canonical observations differ", file=sys.stderr, flush=True)


def compare_sdks(report, cases):
    """The comparison of joined parts, made again from their results: what a part found is not taken on trust."""
    report["errors"] = [row for row in report["errors"] if row["error"] != DIFFERS]
    for row in report["errors"]:
        print(f"FAIL {row['case']} {row['sdk']}: {row['error']}", file=sys.stderr, flush=True)
    for case in cases:
        for sdk in report["results"][case["id"]]:
            compare_case(report, case, sdk)


def run_cases(report, cases, sdks, case_sdks):
    for case in cases:
        if case["kind"] in ("artifact_barrier", "artifact_barrier_complete"):
            case["artifact_path"] = str(Path(tempfile.gettempdir()) / f"ish-conformance-artifact-{os.getpid()}-{uuid.uuid4().hex}")
        if case.get("context_document") or case.get("temporary_directory"):
            case["storage_path"] = str(Path(tempfile.gettempdir()) / f"ish-conformance-context-{os.getpid()}-{uuid.uuid4().hex}")
        results = report["results"][case["id"]] = {}
        for sdk in sdks:
            if sdk not in case_sdks(case["id"]):
                continue
            if case.get("fresh_storage_per_sdk") and case.get("storage_path") and Path(case["storage_path"]).exists():
                # Durable stores the case opens (SQLite files) start empty in every SDK instead of carrying the previous SDK's rows.
                shutil.rmtree(case["storage_path"])
            link_stores(case)
            write_stored_files(case)
            try:
                results[sdk] = run_one(sdk, case)
                print(f"PASS {case['id']} {sdk}", flush=True)
            except Exception as error:
                report["errors"].append({"case": case["id"], "sdk": sdk, "error": str(error)})
                print(f"FAIL {case['id']} {sdk}: {error}", file=sys.stderr, flush=True)
            else:
                compare_case(report, case, sdk)
        if case.get("storage_path"):
            storage_path = Path(case["storage_path"])
            if storage_path.exists():
                shutil.rmtree(storage_path)


def main():
    # before anything starts a process: every child inherits this environment
    scrub_credentials(os.environ)
    parser = argparse.ArgumentParser()
    parser.add_argument("--sdk", choices=["all", "rust", "python", "typescript", "csharp", "java", "go"], default="all")
    parser.add_argument("--case", action="append", help="run only the named case; may be repeated")
    parser.add_argument("--results", type=Path, default=RESULTS,
                        help="write the conformance report to this path (defaults to sdks/conformance/last-results.json)")
    parser.add_argument("--require-complete", action="store_true", help="fail unless every portable case ran in every SDK")
    parser.add_argument("--require-surface-complete", action="store_true", help="also require complete feature, binding API, and Rust API mappings with conformance evidence")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--part", help="I/N: run only the cases of part I of N and write them to --results, for --merge to judge")
    mode.add_argument("--merge", type=Path, nargs="+", help="judge the suite from the files --part wrote; needs --expect-parts")
    mode.add_argument("--gates-only", type=Path, help="run only the gates before the cases and keep what they regenerated in this directory")
    parser.add_argument("--expect-parts", type=int, help="with --merge: the number of parts the suite was split into")
    parser.add_argument("--gates-from", type=Path, help="with --merge: take the gates a --gates-only run passed, from its directory")
    args = parser.parse_args()
    if (args.merge is None) != (args.expect_parts is None):
        raise SystemExit("--merge and --expect-parts go together")
    if args.gates_from and not args.merge:
        raise SystemExit("--gates-from goes with --merge: a run of cases passes the gates itself")
    part = shards.parse_part(args.part) if args.part else None
    if part and args.require_surface_complete:
        raise SystemExit("a part cannot show the surface is complete; --merge does")
    results_path = args.results.expanduser().resolve()
    if not args.merge and not args.gates_only:
        if not SDK_LIB.is_file():
            raise SystemExit(f"Rust native library not found: {SDK_LIB}; build ish-core or set ISH_NATIVE_LIBRARY")
        selected = {"rust", "python", "typescript", "csharp", "java", "go"} if args.sdk == "all" else {args.sdk}
        ensure_native_artifacts_current(selected)
    came_from = shards.origin(HERE / "cases.json", this_system())
    if args.gates_from:
        shards.load_gates(args.gates_from.resolve(), HERE, came_from)
    elif args.require_surface_complete or args.gates_only:
        run_gates()
    if args.gates_only:
        shards.save_gates(args.gates_only.resolve(), HERE, came_from)
        return
    suite = json.loads((HERE / "cases.json").read_text())
    capabilities = json.loads((HERE / "capabilities.json").read_text())
    public_api_inventory = capabilities.get("public_api_inventory")
    if not isinstance(public_api_inventory, dict) or not public_api_inventory.get("required_for_surface_complete"):
        raise SystemExit("capabilities.json must declare the exhaustive public API inventory gate")
    surface_path = HERE / str(public_api_inventory.get("inventory_file", ""))
    if not surface_path.is_file():
        raise SystemExit("public API inventory is missing; run public_api_inventory.py")
    api_surface = json.loads(surface_path.read_text())
    inventory_counts = {key: api_surface.get(key) for key in ("api_item_count", "public_type_count", "public_member_count")}
    if any(public_api_inventory.get(key) != value for key, value in inventory_counts.items()):
        raise SystemExit("capabilities.json public API inventory counts are stale; regenerate the inventory")
    rust_inventory_config = capabilities.get("rust_public_api_inventory")
    if not isinstance(rust_inventory_config, dict) or not rust_inventory_config.get("required_for_surface_complete"):
        raise SystemExit("capabilities.json must declare the Rust public API inventory gate")
    rust_surface_path = HERE / str(rust_inventory_config.get("inventory_file", ""))
    rust_mapping_path = HERE / str(rust_inventory_config.get("mapping_file", ""))
    if not rust_surface_path.is_file() or not rust_mapping_path.is_file():
        raise SystemExit("Rust public API inventory or mapping file is missing")
    rust_surface = json.loads(rust_surface_path.read_text())
    rust_api_map = json.loads(rust_mapping_path.read_text()).get("items", {})
    rust_api_ids = {item.get("id") for item in rust_surface.get("items", [])}
    if set(rust_api_map) - rust_api_ids:
        raise SystemExit("Rust API map contains stale declaration IDs; regenerate and reconcile the map")
    if rust_inventory_config.get("public_item_count") != len(rust_api_ids):
        raise SystemExit("capabilities.json Rust API item count is stale; regenerate the Rust inventory")
    if rust_inventory_config.get("package_count") != len(rust_surface.get("packages", [])):
        raise SystemExit("capabilities.json Rust package count is stale; regenerate the Rust inventory")
    if rust_inventory_config.get("surface_fingerprint") != rust_surface.get("surface_fingerprint"):
        raise SystemExit("capabilities.json Rust API fingerprint is stale; regenerate the Rust inventory")
    abi_manifest = json.loads((ROOT / "sdks" / "c" / "abi" / "operations.json").read_text())
    inventory = capabilities["abi_inventory"]
    if str(abi_manifest["abi_version"]["major"]) + "." + str(abi_manifest["abi_version"]["minor"]) != inventory["abi_version"]:
        raise SystemExit("capabilities.json ABI version is stale relative to sdks/c/abi/operations.json")
    if abi_manifest["operation_count"] != inventory["operation_count"]:
        raise SystemExit("capabilities.json operation count is stale relative to sdks/c/abi/operations.json")
    if abi_manifest["operations"] != inventory["operation_manifest"]:
        raise SystemExit("capabilities.json operation manifest is stale relative to sdks/c/abi/operations.json")
    abi_schema_catalog = json.loads((ROOT / "crates" / "ish-core" / "schemas" / "operation-schemas.json").read_text())
    if abi_schema_catalog.get("abi_version") != inventory["abi_version"]:
        raise SystemExit("Rust ABI operation schema catalog version is stale")
    if not set(abi_schema_catalog.get("operations", {})).issubset(set(abi_manifest["operations"])):
        raise SystemExit("Rust ABI schema catalog contains operations absent from the C ABI manifest")

    def schema_accepts_json_type(value, json_type):
        if json_type == "null":
            return value is None
        if json_type == "boolean":
            return isinstance(value, bool)
        if json_type == "integer":
            return isinstance(value, int) and not isinstance(value, bool)
        if json_type == "number":
            return isinstance(value, (int, float)) and not isinstance(value, bool)
        if json_type == "string":
            return isinstance(value, str)
        if json_type == "array":
            return isinstance(value, list)
        if json_type == "object":
            return isinstance(value, dict)
        return True

    def build_abi_validation_probes():
        """Build deterministic invalid/edge payloads for every manifest operation."""
        schema_operations = abi_schema_catalog["operations"]
        probes = []
        for operation in abi_manifest["operations"]:
            operation_schema = schema_operations.get(operation, {}).get("request_schema", {})
            root_types = operation_schema.get("type", "object")
            root_types = [root_types] if isinstance(root_types, str) else root_types
            root_types = set(root_types)
            has_schema = operation in schema_operations
            for probe_id, payload in (
                ("empty-object", {}),
                ("null-root", None),
                ("array-root", []),
                ("string-root", "ish-conformance-invalid-root"),
                ("unknown-property", {"__ish_conformance_unknown_property__": True}),
            ):
                must_reject = (not has_schema or (
                    probe_id in ("null-root", "array-root", "string-root")
                    and not any(schema_accepts_json_type(payload, t) for t in root_types)
                ))
                probes.append({
                    "operation": operation,
                    "probe_id": probe_id,
                    "payload": payload,
                    "must_reject": must_reject,
                })
            properties = operation_schema.get("properties", {})
            for name, property_schema in sorted(properties.items()):
                # Draft 2020-12 permits boolean schemas for properties. `true`
                # accepts every value, so there is no invalid type probe to
                # generate for it; `false` rejects every value.
                if isinstance(property_schema, bool):
                    if property_schema:
                        continue
                    probes.append({
                        "operation": operation,
                        "probe_id": f"property-type:{name}",
                        "payload": {name: None},
                        "must_reject": True,
                    })
                    continue
                accepted_types = property_schema.get("type")
                if isinstance(accepted_types, str):
                    accepted_types = [accepted_types]
                if accepted_types:
                    candidate_values = [None, False, 0, 1.5, "ish-conformance-invalid-type", [], {}]
                    invalid_value = next((
                        value for value in candidate_values
                        if not any(schema_accepts_json_type(value, t) for t in accepted_types)
                    ), None)
                    if any(schema_accepts_json_type(invalid_value, t) for t in accepted_types):
                        continue
                elif property_schema.get("enum"):
                    invalid_value = "__ish_conformance_invalid_enum__"
                    if invalid_value in property_schema["enum"]:
                        continue
                else:
                    continue
                probes.append({
                    "operation": operation,
                    "probe_id": f"property-type:{name}",
                    "payload": {name: invalid_value},
                    "must_reject": True,
                })
        return probes

    abi_validation_probes = build_abi_validation_probes()
    case_ids = [case["id"] for case in suite["cases"]]
    if len(case_ids) != len(set(case_ids)):
        raise SystemExit("cases.json contains duplicate case IDs")
    required_case_ids = list(case_ids)
    contract_ids = [contract["id"] for contract in capabilities["portable_contracts"]]
    if len(contract_ids) != len(set(contract_ids)):
        raise SystemExit("capabilities.json contains duplicate portable contract IDs")
    contract_id_set = set(contract_ids)
    feature_ids = [feature["id"] for feature in capabilities["feature_inventory"]]
    if len(feature_ids) != len(set(feature_ids)):
        raise SystemExit("capabilities.json contains duplicate feature family IDs")
    assigned_contracts = set()
    for feature in capabilities["feature_inventory"]:
        # a family with no scope or no differential status would be skipped by every rule below: refused instead
        if feature.get("scope") not in check_conformance_coverage.FAMILY_SCOPES:
            raise SystemExit(f"feature family {feature['id']} declares no scope (found {feature.get('scope')!r})")
        if not feature.get("differential_status"):
            raise SystemExit(f"feature family {feature['id']} declares no differential_status")
        feature_contracts = feature.get("contract_ids", [])
        if feature.get("scope") == "portable" and not feature_contracts:
            raise SystemExit(f"portable feature family has no linked contracts: {feature['id']}")
        source_files = feature.get("source_files", [])
        if feature.get("scope") == "portable" and not source_files:
            raise SystemExit(f"portable feature family has no Rust implementation references: {feature['id']}")
        missing_sources = [source for source in source_files if not (ROOT / source).is_file()]
        if missing_sources:
            raise SystemExit(f"feature family {feature['id']} references missing Rust sources: {missing_sources}")
        unknown_contracts = set(feature_contracts) - contract_id_set
        if unknown_contracts:
            raise SystemExit(f"feature family {feature['id']} references undefined contracts: {sorted(unknown_contracts)}")
        assigned_contracts.update(feature_contracts)
    unassigned_contracts = contract_id_set - assigned_contracts
    if unassigned_contracts:
        raise SystemExit(f"portable contracts are not mapped to a feature family: {sorted(unassigned_contracts)}")
    if any(not contract.get("cases") for contract in capabilities["portable_contracts"]):
        raise SystemExit("every portable contract must reference at least one conformance case")
    referenced = {case for contract in capabilities["portable_contracts"] for case in contract["cases"] if case != "all_cases"}
    referenced.update(
        case for feature in capabilities["feature_inventory"]
        for case in feature.get("cases", []) if case != "all_cases"
    )
    missing_cases = referenced - set(case_ids)
    if missing_cases:
        raise SystemExit(f"capability matrix references undefined cases: {sorted(missing_cases)}")
    if args.case:
        unknown = set(args.case) - set(case_ids)
        if unknown:
            raise SystemExit(f"unknown case IDs: {sorted(unknown)}")
        selected = set(args.case)
        suite["cases"] = [case for case in suite["cases"] if case["id"] in selected]
    sdks = ["rust", "python", "typescript", "csharp", "java", "go"] if args.sdk == "all" else [args.sdk]
    expected_sdks = capabilities["sdk_languages"]
    # A case may carry an `sdks` list when only some SDKs implement the behaviour
    # (for example Rust-owned host-subagent dispatch); every other case runs everywhere.
    scoped_sdks = {case["id"]: case["sdks"] for case in suite["cases"] if "sdks" in case}
    # Every case declares its level: `sdk` runs in all six SDKs; `rust` (engine or tools semantics with no SDK-visible surface) runs in Rust alone.
    # check_conformance_coverage.py enforces the same rules statically; this run refuses a suite that breaks them.
    for case in suite["cases"]:
        level = case.get("level")
        if level not in ("sdk", "rust"):
            raise SystemExit(f"case {case['id']} declares no level (`level` is `sdk` or `rust`)")
        if level == "rust" and case.get("sdks") != ["rust"]:
            raise SystemExit(f"case {case['id']} is level `rust` and must list sdks: [\"rust\"]")
        if level == "sdk" and "sdks" in case and set(case["sdks"]) != set(expected_sdks):
            raise SystemExit(f"case {case['id']} is level `sdk` and must run in all six SDKs (lists {case['sdks']})")
    unknown_scopes = {sdk for scope in scoped_sdks.values() for sdk in scope} - set(expected_sdks)
    if unknown_scopes:
        raise SystemExit(f"cases.json scopes cases to unknown SDKs: {sorted(unknown_scopes)}")

    def case_sdks(case_id):
        return scoped_sdks.get(case_id, expected_sdks)

    expected_cases = required_case_ids
    if part:
        own = shards.split(suite["cases"], sdks, part[1])[part[0] - 1]
        suite["cases"] = [case for case in suite["cases"] if case["id"] in set(own)]
    for case in suite["cases"]:
        if case["id"] == "portable_rust_helper_apis":
            case["abi_validation_probes"] = abi_validation_probes
    report = {"schema_version": 1, "results": {}, "errors": []}
    if args.merge:
        results, errors, traces, core_calls = shards.merge(args.merge, args.expect_parts, suite["cases"], sdks, came_from)
        TRACES.update(traces)
        CORE_CALLS.update(core_calls)
        report["results"], report["errors"] = results, errors
        compare_sdks(report, suite["cases"])
    else:
        prepare_managed_runners(sdks)
        run_cases(report, suite["cases"], sdks, case_sdks)
        if part:
            shards.write_part(results_path, part, [case["id"] for case in suite["cases"]], sdks, came_from, report,
                              TRACES, CORE_CALLS)
            print(f"Part report: {results_path}")
            if report["errors"]:
                raise SystemExit(1)
            return
    completed_pairs = [
        {"case": case_id, "sdk": sdk}
        for case_id, results in report["results"].items()
        for sdk in results
    ]
    completed_set = {(row["case"], row["sdk"]) for row in completed_pairs}
    expected_pairs = {(case_id, sdk) for case_id in expected_cases for sdk in case_sdks(case_id)}
    missing_pairs = [
        {"case": case_id, "sdk": sdk}
        for case_id, sdk in sorted(expected_pairs - completed_set)
    ]
    if os.environ.get("ISH_OPERATION_TRACE_DUMP"):
        Path(os.environ["ISH_OPERATION_TRACE_DUMP"]).write_text(json.dumps(
            {f"{case}|{sdk}": rows for (case, sdk), rows in TRACES.items()}), encoding="utf-8")
    if args.sdk == "all" and not args.case:
        for message in operation_exercise.evaluate(TRACES, CORE_CALLS):
            report["errors"].append({"case": "operation_exercise", "sdk": "all", "error": message})
            print(f"FAIL operation_exercise: {message}", file=sys.stderr, flush=True)
        (HERE / "operation-differential.json").write_text(
            json.dumps(operation_exercise.differential(TRACES), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    matrix_complete = not missing_pairs and not report["errors"]
    selected_case_ids = {case["id"] for case in suite["cases"]}
    contract_coverage = []
    for contract in capabilities["portable_contracts"]:
        case_ids_for_contract = expected_cases if "all_cases" in contract["cases"] else contract["cases"]
        required_contract_pairs = {(case_id, sdk) for case_id in case_ids_for_contract for sdk in case_sdks(case_id)}
        covered_contract_pairs = required_contract_pairs & completed_set
        contract_coverage.append({
            "id": contract["id"],
            "case_count": len(case_ids_for_contract),
            "selected_case_count": sum(case_id in selected_case_ids for case_id in case_ids_for_contract),
            "expected_pair_count": len(required_contract_pairs),
            "completed_pair_count": len(covered_contract_pairs),
            "complete": required_contract_pairs.issubset(completed_set) and matrix_complete,
        })
    unverified_feature_families = [
        {"id": feature["id"], "differential_status": feature["differential_status"]}
        for feature in capabilities["feature_inventory"]
        if feature.get("scope") == "portable" and feature["differential_status"] != "covered"
    ]
    feature_contract_coverage = []
    host_adapter_coverage = []
    coverage_by_id = {row["id"]: row for row in contract_coverage}
    for feature in capabilities["feature_inventory"]:
        if feature.get("scope") != "portable":
            cases = feature.get("cases", [])
            if cases:
                required_feature_pairs = {
                    (case_id, sdk) for case_id in cases for sdk in case_sdks(case_id)
                }
                covered_feature_pairs = required_feature_pairs & completed_set
                sources_exist = all((ROOT / source).is_file() for source in feature.get("source_files", []))
                host_adapter_coverage.append({
                    "id": feature["id"],
                    "cases": cases,
                    "expected_pair_count": len(required_feature_pairs),
                    "completed_pair_count": len(covered_feature_pairs),
                    "source_files_exist": sources_exist,
                    "complete": required_feature_pairs.issubset(completed_set)
                    and sources_exist,
                })
            continue
        linked = feature.get("contract_ids", [])
        linked_complete = all(coverage_by_id[contract_id]["complete"] for contract_id in linked)
        feature_contract_coverage.append({
            "id": feature["id"],
            "contract_ids": linked,
            "status": feature["differential_status"],
            "contracts_complete": linked_complete,
            # `covered` needs named cases that exist: a family that only borrows its contracts' cases proves nothing itself.
            "cases": feature.get("cases", []),
            "complete": linked_complete and feature["differential_status"] == "covered" and matrix_complete
            and bool(feature.get("cases")) and all(case_id in selected_case_ids for case_id in feature["cases"]),
        })
    # The unit of the public API is the Rust operation: every SDK declaration is the generated call of one described operation
    # (sdks/generator/describe/api.json), so a declaration is covered when conformance reached its operation in every SDK.
    # Operations the description marks `internal` are Rust-to-Rust and exposed by no SDK.
    described_operations = json.loads((ROOT / "sdks/generator/describe/api.json").read_text())["operations"]
    reached_by = {sdk: {op for (_case, traced_sdk), rows in TRACES.items() if traced_sdk == sdk for op, _payload in rows}
                  for sdk in ("python", "typescript", "go", "csharp", "java", "rust")}
    api_member_rows = [
        {"id": operation, "classification": "portable", "contract_ids": [], "complete": all(operation in ops for ops in reached_by.values())}
        for operation, spec in sorted(described_operations.items()) if not spec["internal"]
    ]
    api_member_coverage_complete = matrix_complete and all(row["complete"] for row in api_member_rows)
    api_member_coverage = {
        "api_item_count": len(api_member_rows),
        "mapped_portable_count": sum(row["classification"] == "portable" for row in api_member_rows),
        "unmapped_or_incomplete_count": sum(not row["complete"] for row in api_member_rows),
        "unmapped_or_incomplete_sample": [row for row in api_member_rows if not row["complete"]][:50],
        "complete": api_member_coverage_complete,
    }
    # A Rust declaration is complete only when its map entry is valid (rust_api_links.check_entry: a portable link that
    # resolves in api.json and is the one the declaration implements, or an approved rust-specific reason for its crate,
    # kind and module) and, for a portable one, every operation (or error code) the link stands for was reached by this
    # run in every SDK. A rust-specific entry never counts as behavioral coverage; it is complete only as a reviewed
    # native-only classification.
    rust_links_api = rust_api_links.Api(json.loads((ROOT / "sdks/generator/describe/api.json").read_text()))
    rust_links_rules = rust_api_links.load_rules()
    rust_links_rule_problems = rust_api_links.check_rules(rust_links_api, rust_links_rules)
    reached_by_every_sdk = set.intersection(*(set(ops) for ops in reached_by.values()))
    asserted_error_codes = rust_api_links.case_codes(suite)
    rust_api_member_rows = [
        rust_api_links.coverage_row(item, rust_api_map.get(item.get("id")), rust_links_api, rust_links_rules,
                                    reached_by_every_sdk, asserted_error_codes, matrix_complete)
        for item in rust_surface.get("items", [])
    ]
    rust_api_member_coverage_complete = (
        rust_surface.get("complete_mapping") is True
        and not rust_links_rule_problems
        and len(rust_api_map) == len(rust_api_member_rows)
        and all(row["complete"] for row in rust_api_member_rows)
    )
    rust_api_member_coverage = {
        "api_item_count": len(rust_api_member_rows),
        "mapped_portable_count": sum(row["classification"] == "portable" for row in rust_api_member_rows),
        "classified_rust_specific_count": sum(row["classification"] == "rust-specific" for row in rust_api_member_rows),
        "unclassified_count": sum(row["classification"] == "unmapped" for row in rust_api_member_rows),
        "unmapped_or_incomplete_count": sum(not row["complete"] for row in rust_api_member_rows),
        "unmapped_or_incomplete_sample": [row for row in rust_api_member_rows if not row["complete"]][:50],
        "complete": rust_api_member_coverage_complete,
    }
    probe_case_results = report["results"].get("portable_rust_helper_apis", {})
    operation_probe_counts = {
        sdk: probe_case_results.get(sdk, {}).get("abi_validation_probe_count", 0)
        for sdk in expected_sdks
    }
    operation_probe_complete = (
        len(abi_validation_probes) > 0
        and all(count == len(abi_validation_probes) for count in operation_probe_counts.values())
        and "portable_rust_helper_apis" in selected_case_ids
        and len({probe_case_results.get(sdk, {}).get("abi_validation_probe_digest") for sdk in expected_sdks}) == 1
        and not report["errors"]
    )
    report["coverage"] = {
        "expected_cases": expected_cases,
        "selected_cases": [case["id"] for case in suite["cases"]],
        "expected_sdks": expected_sdks,
        "selected_sdks": sdks,
        "expected_pair_count": len(expected_pairs),
        "completed_pair_count": len(completed_pairs),
        "missing_pairs": missing_pairs,
        "matrix_complete": matrix_complete,
        "abi_operation_validation": {
            "manifest_operation_count": len(abi_manifest["operations"]),
            "published_schema_operation_count": len(abi_schema_catalog["operations"]),
            "validation_probe_count": len(abi_validation_probes),
            "completed_probe_counts_by_sdk": operation_probe_counts,
            "complete": operation_probe_complete,
        },
        "portable_contracts": contract_coverage,
        "portable_contracts_complete": matrix_complete and all(row["complete"] for row in contract_coverage),
        "portable_feature_families": feature_contract_coverage,
        "host_adapter_contracts": host_adapter_coverage,
        "host_adapter_contracts_complete": bool(host_adapter_coverage)
            and all(row["complete"] for row in host_adapter_coverage),
        "unverified_feature_families": unverified_feature_families,
        "public_api_inventory": {
            "status": public_api_inventory.get("status", "incomplete"),
            "inventory_file": public_api_inventory.get("inventory_file"),
            **inventory_counts,
            "complete": public_api_inventory.get("status") == "complete" and len(api_surface.get("sdk_locks", {})) == 6,
        },
        "public_api_member_coverage": api_member_coverage,
        "rust_public_api_inventory": {
            "status": rust_inventory_config.get("status", "incomplete"),
            "inventory_file": rust_inventory_config.get("inventory_file"),
            "package_count": len(rust_surface.get("packages", [])),
            "public_item_count": len(rust_api_member_rows),
            "mapped_item_count": len(rust_api_map),
            "unmapped_item_count": len(rust_api_member_rows) - len(rust_api_map),
            "complete": rust_api_member_coverage_complete,
        },
        "rust_api_member_coverage": rust_api_member_coverage,
        "portable_contract_inventory_complete": matrix_complete and not unverified_feature_families
            and all(row["complete"] for row in feature_contract_coverage)
            and api_member_coverage_complete
            and public_api_inventory.get("status") == "complete"
            and rust_api_member_coverage_complete
            and operation_probe_complete,
        "sdk_behavioral_identity_complete": False,
        "sdk_behavioral_identity_gaps": [],
    }
    identity_gaps: list[str] = []
    if not report["coverage"]["portable_contract_inventory_complete"]:
        identity_gaps.append(
            "A described operation (the unit of the SDK public API) or a Rust public API declaration is unmapped or not reached by every SDK."
        )
    if not report["coverage"]["host_adapter_contracts_complete"]:
        identity_gaps.append(
            "Host-specific SDK declarations are classified but are not all linked to executable differential behavior contracts."
        )
    if "rust" not in expected_sdks or "go" not in expected_sdks or not report["coverage"]["matrix_complete"]:
        identity_gaps.append(
            "All six SDKs (rust, python, typescript, csharp, java, go) must execute and pass the full conformance matrix."
        )
    if not operation_probe_complete:
        identity_gaps.append(
            "Every C ABI operation must complete the cross-SDK schema-validation probe sweep."
        )
    report["coverage"]["sdk_behavioral_identity_complete"] = len(identity_gaps) == 0
    report["coverage"]["sdk_behavioral_identity_gaps"] = identity_gaps
    results_path.parent.mkdir(parents=True, exist_ok=True)
    results_path.write_text(json.dumps(report, indent=2) + "\n")
    print(f"Report: {results_path}")
    require_complete = args.require_complete or (args.sdk == "all" and not args.case)
    if require_complete and not report["coverage"]["matrix_complete"]:
        raise SystemExit("incomplete SDK/case coverage; see coverage.missing_pairs and errors in the report")
    if args.require_surface_complete and not report["coverage"]["sdk_behavioral_identity_complete"]:
        raise SystemExit("exact cross-SDK behavioral identity is not established; see coverage.sdk_behavioral_identity_gaps")
    if report["errors"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
