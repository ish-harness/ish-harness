import json
import os
import signal
import subprocess
import sys
import threading
import unittest
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import stub_model_server as stub  # noqa: E402


class StubServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = stub.make_server("127.0.0.1", 0)
        cls.server.daemon_threads = True
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.base = "http://127.0.0.1:%d" % cls.server.server_address[1]

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def post(self, path, body):
        req = urllib.request.Request(
            self.base + path, data=json.dumps(body).encode(), headers={"content-type": "application/json"}
        )
        return urllib.request.urlopen(req, timeout=10)

    def test_non_streaming_reply(self):
        for path in ("/v1/chat/completions", "/chat/completions"):
            with self.post(path, {"model": "m", "messages": [{"role": "user", "content": "hello there"}]}) as r:
                body = json.load(r)
            choice = body["choices"][0]
            self.assertEqual(choice["message"]["content"], "stub answer")
            self.assertEqual(choice["finish_reason"], "stop")
            self.assertNotIn("tool_calls", choice["message"])
            self.assertEqual(body["model"], "m")
            self.assertEqual(body["usage"]["prompt_tokens"], 2)
            self.assertEqual(body["usage"]["completion_tokens"], 2)
            self.assertEqual(body["usage"]["total_tokens"], 4)

    def test_streaming_reply(self):
        body = {"messages": [], "stream": True, "stream_options": {"include_usage": True}}
        with self.post("/v1/chat/completions", body) as r:
            self.assertEqual(r.headers["content-type"], "text/event-stream")
            text = r.read().decode()
        frames = [line[6:] for line in text.splitlines() if line.startswith("data: ")]
        self.assertEqual(frames[-1], "[DONE]")
        chunks = [json.loads(f) for f in frames[:-1]]
        content = "".join(c["choices"][0]["delta"].get("content", "") for c in chunks if c["choices"])
        self.assertEqual(content, "stub answer")
        self.assertEqual([c["choices"][0]["finish_reason"] for c in chunks if c["choices"]][-1], "stop")
        self.assertIn("usage", chunks[-1])
        self.assertEqual(chunks[-1]["choices"], [])

    def test_streaming_without_usage_option_has_no_usage_chunk(self):
        with self.post("/v1/chat/completions", {"stream": True}) as r:
            text = r.read().decode()
        self.assertNotIn('"usage"', text)

    def test_health_models_and_errors(self):
        with urllib.request.urlopen(self.base + "/health", timeout=10) as r:
            self.assertEqual(json.load(r), {"status": "ok"})
        with urllib.request.urlopen(self.base + "/v1/models", timeout=10) as r:
            self.assertEqual(json.load(r)["data"][0]["id"], "stub-model")
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            urllib.request.urlopen(self.base + "/nope", timeout=10)
        self.assertEqual(ctx.exception.code, 404)
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            self.post("/v1/other", {})
        self.assertEqual(ctx.exception.code, 404)
        req = urllib.request.Request(self.base + "/v1/chat/completions", data=b"not json")
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            urllib.request.urlopen(req, timeout=10)
        self.assertEqual(ctx.exception.code, 400)


class ScriptedStubTest(unittest.TestCase):
    SCRIPT = [
        {"tool_calls": [{"name": "bash", "arguments": {"command": "echo hi"}}]},
        {"text": "all done"},
    ]

    @classmethod
    def setUpClass(cls):
        stub.SCRIPT = cls.SCRIPT
        cls.server = stub.make_server("127.0.0.1", 0)
        cls.server.daemon_threads = True
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.base = "http://127.0.0.1:%d" % cls.server.server_address[1]

    @classmethod
    def tearDownClass(cls):
        stub.SCRIPT = None
        cls.server.shutdown()
        cls.server.server_close()

    def post(self, body):
        req = urllib.request.Request(
            self.base + "/v1/chat/completions", data=json.dumps(body).encode(), headers={"content-type": "application/json"}
        )
        return urllib.request.urlopen(req, timeout=10)

    def test_first_reply_calls_the_tool_then_the_final_answer(self):
        with self.post({"messages": [{"role": "user", "content": "go"}]}) as r:
            choice = json.load(r)["choices"][0]
        self.assertEqual(choice["finish_reason"], "tool_calls")
        call = choice["message"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "bash")
        self.assertEqual(json.loads(call["function"]["arguments"]), {"command": "echo hi"})
        history = [
            {"role": "user", "content": "go"},
            choice["message"],
            {"role": "tool", "tool_call_id": call["id"], "content": "hi"},
        ]
        with self.post({"messages": history}) as r:
            choice = json.load(r)["choices"][0]
        self.assertEqual(choice["message"]["content"], "all done")
        self.assertEqual(choice["finish_reason"], "stop")
        self.assertNotIn("tool_calls", choice["message"])

    def test_streamed_tool_call(self):
        with self.post({"messages": [], "stream": True}) as r:
            text = r.read().decode()
        frames = [json.loads(l[6:]) for l in text.splitlines() if l.startswith("data: ") and l != "data: [DONE]"]
        deltas = [c["choices"][0]["delta"] for c in frames if c["choices"]]
        calls = [d["tool_calls"][0] for d in deltas if "tool_calls" in d]
        self.assertEqual(calls[0]["function"]["name"], "bash")
        self.assertEqual(json.loads("".join(c["function"]["arguments"] for c in calls)), {"command": "echo hi"})
        self.assertEqual([c["choices"][0]["finish_reason"] for c in frames if c["choices"]][-1], "tool_calls")

    def test_last_reply_repeats(self):
        history = [{"role": "assistant", "content": ""}] * 5
        with self.post({"messages": history}) as r:
            self.assertEqual(json.load(r)["choices"][0]["message"]["content"], "all done")

    def test_script_file_is_validated(self):
        import tempfile
        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
            json.dump([{"tool_calls": [{"arguments": {}}]}], f)
        self.addCleanup(os.unlink, f.name)
        with self.assertRaises(SystemExit):
            stub.load_script(f.name)


class StubProcessTest(unittest.TestCase):
    def test_sigterm_exits_cleanly(self):
        script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "stub_model_server.py")
        proc = subprocess.Popen(
            [sys.executable, script, "--host", "127.0.0.1", "--port", "0"],
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(lambda: proc.poll() is None and proc.kill())
        # read on a thread of its own: a server that says nothing fails the test instead of holding it
        said = []
        reader = threading.Thread(target=lambda: said.append(proc.stderr.readline()), daemon=True)
        reader.start()
        reader.join(timeout=30)
        self.assertIn("listening", "".join(said))
        proc.send_signal(signal.SIGTERM)
        self.assertEqual(proc.wait(timeout=10), 0)


if __name__ == "__main__":
    unittest.main()
