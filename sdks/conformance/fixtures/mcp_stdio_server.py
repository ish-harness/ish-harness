"""Small deterministic MCP stdio peer used by cross-SDK conformance."""

import json
import os
import sys


# `--read-only-hints`: the listing is these two tools, one annotated read-only and one not, in place of `echo`.
FLAGS = [argument for argument in sys.argv[1:] if argument.startswith("--")]
PATHS = [argument for argument in sys.argv[1:] if not argument.startswith("--")]
HINTED_TOOLS = [
    {"name": "remote_look", "description": "Look at the remote side", "inputSchema": {"type": "object"},
     "annotations": {"readOnlyHint": True}},
    {"name": "remote_save", "description": "Save on the remote side", "inputSchema": {"type": "object"}},
]


def call_tool(params):
    """`echo` is the listed tool; the other names, which no listing offers, are results a client has to bound or rewrite."""
    name = params.get("name")
    if name == "structured":
        return {"result": {"content": [{"type": "text", "text": "3 rows"}], "structuredContent": {"rows": [1, 2, 3]}}}
    if name == "fail_long":
        return {"error": {"code": -32000, "message": "h" * 25000 + "t" * 25000}}
    if name == "fail_env":
        return {"error": {"code": -32000, "message": f"cannot sign in with {os.environ.get('ISH_CONFORMANCE_STUB_TOKEN')}"}}
    if name == "long":
        text = "h" * 5000 + "m" * 1000 + "t" * 7000
    else:
        text = f"transport:{params.get('arguments', {}).get('value')}"
    return {"result": {"content": [{"type": "text", "text": text}], "isError": False}}


def respond(message):
    method = message.get("method")
    request_id = message.get("id")
    if request_id is None:
        if method == "notifications/progress" and PATHS:
            marker_path = PATHS[0]
            temporary_path = marker_path + ".tmp"
            try:
                with open(temporary_path, "w", encoding="utf-8") as marker:
                    json.dump(
                        {"method": method, "params": message.get("params", {})},
                        marker,
                    )
                os.replace(temporary_path, marker_path)
            finally:
                if os.path.exists(temporary_path):
                    os.unlink(temporary_path)
        return

    if method == "server/discover":
        response = {"error": {"code": -32601, "message": "Method not found"}}
    elif method == "initialize":
        response = {
            "result": {
                "protocolVersion": message.get("params", {}).get(
                    "protocolVersion", "2025-11-25"
                ),
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                "serverInfo": {"name": "ish-conformance", "version": "1.0.0"},
            }
        }
    elif method == "tools/list":
        response = {
            "result": {
                "tools": HINTED_TOOLS if "--read-only-hints" in FLAGS else [
                    {
                        "name": "echo",
                        "description": "Echo a value over the MCP transport",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"value": {"type": "integer"}},
                            "required": ["value"],
                        },
                    }
                ]
            }
        }
    elif method == "tools/call":
        response = call_tool(message.get("params", {}))
    elif method == "resources/list":
        response = {"result": {"resources": [{"uri": "memo://greeting", "name": "greeting", "mimeType": "text/plain"}]}}
    elif method == "resources/read":
        uri = message.get("params", {}).get("uri")
        response = {"result": {"contents": [{"uri": uri, "mimeType": "text/plain", "text": f"resource:{uri}"}]}}
    elif method == "prompts/list":
        response = {"result": {"prompts": [{"name": "greet", "description": "Greet someone",
                                            "arguments": [{"name": "who", "required": True}]}]}}
    elif method == "prompts/get":
        params = message.get("params", {})
        who = params.get("arguments", {}).get("who")
        response = {"result": {"description": "Greet someone", "messages": [
            {"role": "user", "content": {"type": "text", "text": f"{params.get('name')}:{who}"}}]}}
    elif method == "ping":
        response = {"result": {"pong": True}}
    else:
        response = {"error": {"code": -32601, "message": "Method not found"}}

    print(json.dumps({"jsonrpc": "2.0", "id": request_id, **response}), flush=True)


for line in sys.stdin:
    try:
        respond(json.loads(line))
    except Exception as error:  # Keep fixture failures visible to the MCP client.
        print(json.dumps({"fixture_error": str(error)}), file=sys.stderr, flush=True)
