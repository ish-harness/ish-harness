"""Public-wrapper tests asserting Rust's exact answers (kills ISH_ABI_MUTATE poisoning)."""

import json
import subprocess
import sys

from ish.context import ContextStore
from ish.decisions import DecisionsClient, DecisionsClientDefaults
from ish.events import EventBus
from ish.integrations.protocols import A2ARouter
from ish.memory import MemoryStore
from ish.primitives.permissions import PermissionsManager
from ish.skills import SkillCatalog


_SERVER = """
import http.server, json, sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        body = json.dumps({
            "answers": [{"name": "ok", "probability": 0.75, "confidence": 0.5}],
            "usage": {"input_tokens": 11, "output_tokens": 3},
        }).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass

server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
"""


def test_context_prompt_block_is_rust_rendered_text():
    context = ContextStore()
    context.set("goal", "ship it")
    assert context.prompt() == "[Shared Context Active (1 items)]:\n- `goal`: ship it"


def test_event_bus_publish_batch_returns_rust_events():
    bus = EventBus()
    events = bus.publish_batch([{"topic": "a.b", "payload": {"x": 1}}, {"topic": "c", "payload": {"y": 2}}], source="src")
    assert [(e["event_id"], e["topic"], e["source"]) for e in events] == [
        ("evt_1", "a.b", "src"),
        ("evt_2", "c", "src"),
    ]
    assert [json.loads(e["payload"]) for e in events] == [{"x": 1}, {"y": 2}]
    assert all(isinstance(e["timestamp"], float) and e["timestamp"] > 1e9 for e in events)


def test_decisions_client_returns_rust_parsed_answers():
    # The server runs in a child process: Rust's call holds the GIL while it waits.
    proc = subprocess.Popen([sys.executable, "-c", _SERVER], stdout=subprocess.PIPE, text=True)
    try:
        port = int(proc.stdout.readline())
        client = DecisionsClient(defaults=DecisionsClientDefaults(provider="openai", model="m1", api_key="k",
                                                                 base_url=f"http://127.0.0.1:{port}"))
        result = client.decide("is it fine?", [{"type": "predicate", "name": "ok", "instructions": "fine?"}])
    finally:
        proc.kill()
        proc.wait()
    assert result["provider"] == "openai"
    assert result["model"] == "m1"
    assert result["input_tokens"] == 11
    assert result["output_tokens"] == 3
    assert result["answers"][0]["name"] == "ok"
    assert result["answers"][0]["answer"] == 0.75
    assert result["answers"][0]["confidence"] == 0.5
