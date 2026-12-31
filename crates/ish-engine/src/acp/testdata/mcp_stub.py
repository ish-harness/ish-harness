#!/usr/bin/env python3
"""A tiny MCP server over stdio (newline-delimited JSON-RPC) for the ACP tests.

It offers one read-only tool, `echo`, that answers `echo: <text>`. The first argument, when given,
is a prefix for the tool's answer; the second, a file the stub writes its process id to.
"""
import json
import os
import sys

PREFIX = sys.argv[1] if len(sys.argv) > 1 else "echo"
if len(sys.argv) > 2:
    with open(sys.argv[2], "w") as pid_file:
        pid_file.write(str(os.getpid()))


def reply(message_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": message_id, "result": result}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request = json.loads(line)
    method = request.get("method", "")
    if "id" not in request:
        continue  # notifications/initialized and friends
    params = request.get("params") or {}
    if method == "initialize":
        reply(request["id"], {
            "protocolVersion": params.get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stub", "version": "1"},
        })
    elif method == "tools/list":
        reply(request["id"], {"tools": [{
            "name": "echo",
            "description": "Echo the text back.",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
            "annotations": {"readOnlyHint": True},
        }]})
    elif method == "tools/call":
        text = (params.get("arguments") or {}).get("text", "")
        reply(request["id"], {"content": [{"type": "text", "text": f"{PREFIX}: {text}"}]})
    else:
        reply(request["id"], {})
