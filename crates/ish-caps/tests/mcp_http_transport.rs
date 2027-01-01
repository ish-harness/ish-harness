//! The Streamable HTTP MCP transport against a scripted fake server (Python `http.server`, written
//! by the test). The fake behaves as the specification asks of a strict server: it refuses a POST
//! whose `Accept` lacks `application/json` or `text/event-stream` (406), and a message after
//! `initialize` without a session id it issued (400), and answers 404 to a session it ended. The
//! interpreter is found as for the stdio tests; without one every case prints a line starting
//! `SKIP mcp_http_transport:` and passes, except in CI (`CI` set), where it fails. The cases use
//! no POSIX shell and run on Windows too.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[path = "support/python.rs"]
mod support;

use ish_caps::mcp::transports::{McpTimeouts, NativeMcpClient};
use ish_data_plane::types::MessagePart;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SERVER: &str = r#"
import base64, json, select, socket, socketserver, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

mode, log_path = sys.argv[1], sys.argv[2]
redirect_to = sys.argv[3] if len(sys.argv) > 3 else None
lock = threading.Lock()
replies = {}
replied = threading.Event()
issued = []  # session ids, in order
ended = set()  # sessions the server ended: a message carrying one gets 404
ended_once = False
reinit_refused = False
reinit_garbled = False
initialized_refused = False
ready = set()  # sessions whose notifications/initialized was accepted (strict modes)
STRICT = ("slow_initialized", "initialized_fails")
listings = 0  # `tools/list` requests answered in the "*_params" modes


def param_tools(first):
    # Tools with `x-mcp-header` annotations: the specification's example and more parameters,
    # two invalid definitions, and a tool whose annotation changes after the first listing.
    text = lambda name: {"type": "string", "x-mcp-header": name}
    return [
        {"name": "execute_sql", "description": "Execute SQL on Google Cloud Spanner",
         "inputSchema": {"type": "object", "required": ["query"], "properties": {
             "region": {"type": "string", "description": "The region to execute the query in",
                        "x-mcp-header": "Region"},
             "query": {"type": "string"},
             "limit": {"type": "integer", "x-mcp-header": "Limit"},
             "dry": {"type": ["boolean", "null"], "x-mcp-header": "Dry-Run"},
             "target": {"type": "object", "properties": {"tenant": text("Tenant")}}}}},
        {"name": "bad_place", "inputSchema": {"type": "object", "properties": {
            "list": {"type": "array", "items": text("Item")}}}},
        {"name": "bad_name", "inputSchema": {"type": "object", "properties": {
            "a": text("Has Space")}}},
        {"name": "moved", "inputSchema": {"type": "object", "properties": {
            "key": text("Old" if first else "New")}}},
        {"name": "wants_more", "inputSchema": {"type": "object", "properties": {
            "key": {"type": "string"}}}},
        {"name": "plain", "inputSchema": {"type": "object"}},
        {"name": "turns_bad", "inputSchema": {"type": "object", "properties": {
            "key": text("Old" if first else "Has Space")}}},
    ]


# What the 2026 server checks on a call: for each tool, header name -> path of the argument.
# `wants_more` asks for a header its listed definition does not declare.
CHECKED = {
    "execute_sql": {"Region": ["region"], "Limit": ["limit"], "Dry-Run": ["dry"],
                    "Tenant": ["target", "tenant"]},
    "moved": {"New": ["key"]},
    "wants_more": {"Hidden": ["key"]},
    "turns_bad": {"New": ["key"]},
}


def log(entry):
    with lock, open(log_path, "a") as handle:
        handle.write(json.dumps(entry) + "\n")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self, status, body=None, headers=()):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        if body is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        log({"get": self.path})
        self.answer(405)

    def do_DELETE(self):
        log({"delete": self.headers.get("Mcp-Session-Id")})
        self.answer(200)

    def do_POST(self):
        global ended_once, reinit_refused, reinit_garbled, initialized_refused
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        message = json.loads(body)
        accept = self.headers.get("Accept", "")
        session = self.headers.get("Mcp-Session-Id")
        method = message.get("method")
        log({"method": method, "id": message.get("id"), "session": session, "path": self.path,
             "cursor": (message.get("params") or {}).get("cursor"),
             "protocol": self.headers.get("MCP-Protocol-Version"),
             "auth": self.headers.get("Authorization") == "Bearer t0ken",
             "api_key": self.headers.get("X-Api-Key"),
             "request_id": (message.get("params") or {}).get("requestId"),
             "tool": (message.get("params") or {}).get("name"),
             "param_headers": {name.lower(): value for name, value in self.headers.items()
                               if name.lower().startswith("mcp-param-")}})
        if mode in ("modern", "modern_params", "modern_slow_list"):
            return self.modern(message)
        # "slash": the endpoint is `/mcp/`; `/mcp` redirects there.
        if mode == "slash" and self.path != "/mcp/":
            self.send_response(307)
            self.send_header("Location", "/mcp/")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if redirect_to:
            self.send_response(307)
            self.send_header("Location", redirect_to)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if "application/json" not in accept or "text/event-stream" not in accept:
            return self.answer(406, {"error": "Not Acceptable"})
        if method == "initialize" and session is not None:
            return self.answer(400, {"error": "initialize must not carry a session id"})
        if method != "initialize" and session not in issued:
            return self.answer(400, {"error": "missing or unknown session"})
        if session in ended:
            return self.answer(404, {"error": "session not found"})
        # Strict modes: a session is usable once its `notifications/initialized` was accepted.
        if mode in STRICT and method == "notifications/initialized":
            if session != issued[0]:
                if mode == "slow_initialized":
                    log({"initializing": session})
                    time.sleep(1.5)
                if mode == "initialized_fails" and not initialized_refused:
                    initialized_refused = True
                    return self.answer(500, {"error": "try later"})
            ready.add(session)
            log({"ready": session})
            return self.answer(202)
        if mode in STRICT and "id" in message and method not in (None, "initialize", "server/discover") \
                and session not in ready:
            return self.answer(400, {"error": "session not initialized"})
        if mode in STRICT and method == "tools/list" and session == issued[0]:
            ended.add(session)
            return self.answer(404, {"error": "session not found"})
        # "reinit_hangs": every `tools/call` on the first session is answered late with a 404, and
        # the `initialize` of a new session never comes back.
        if mode == "reinit_hangs" and method == "tools/call" and session == issued[0]:
            time.sleep(0.5)
            ended.add(session)
            return self.answer(404, {"error": "session not found"})
        if mode == "reinit_hangs" and method == "initialize" and issued:
            time.sleep(30)
            return
        # "paged_lost": `tools/list` has two pages; the cursor names the session it belongs to,
        # and the server ends the first session when its cursor comes back.
        if mode == "paged_lost" and method == "tools/list":
            cursor = (message.get("params") or {}).get("cursor")
            if cursor is None:
                return self.answer(200, {"jsonrpc": "2.0", "id": message["id"], "result": {
                    "tools": [{"name": "echo", "inputSchema": {"type": "object"}}],
                    "nextCursor": session + ":c1"}})
            if not cursor.startswith(session + ":"):
                return self.answer(200, {"jsonrpc": "2.0", "id": message["id"],
                                         "error": {"code": -32602, "message": "unknown cursor"}})
            if session == issued[0]:
                ended.add(session)
                return self.answer(404, {"error": "session not found"})
            return self.answer(200, {"jsonrpc": "2.0", "id": message["id"], "result": {
                "tools": [{"name": "echo2", "inputSchema": {"type": "object"}}]}})
        # "concurrent": every `tools/list` on the first session is answered late, with a 404 (the
        # server ended that session meanwhile), so several requests see the same 404.
        if mode == "concurrent" and method == "tools/list" and session == issued[0]:
            time.sleep(0.5)
            ended.add(session)
            return self.answer(404, {"error": "session not found"})
        # "lost_notify": the server ends the session on a notification.
        if (mode == "lost_notify" and method == "notifications/roots/list_changed"
                and not ended_once):
            ended_once = True
            ended.add(session)
            return self.answer(404, {"error": "session not found"})
        # The server ends the session the message belongs to: once on the first `tools/call`
        # ("lost") or `tools/list` ("lost_list"), or on every request ("lost_always").
        if (session is not None and method is not None and "id" in message and (
                (mode in ("lost", "lost_reinit_fails", "reinit_garbled") and method == "tools/call"
                 and not ended_once)
                or (mode == "lost_list" and method == "tools/list" and not ended_once)
                or mode == "lost_always")):
            ended_once = True
            ended.add(session)
            return self.answer(404, {"error": "session not found"})
        if "id" not in message or method is None:
            if method is None:
                with lock:
                    replies[str(message.get("id"))] = message
                    if len(replies) >= 2:
                        replied.set()
            return self.answer(202)
        request_id = message["id"]
        if method == "initialize" and mode == "lost_reinit_fails" and issued and not reinit_refused:
            reinit_refused = True
            return self.answer(500, {"error": "try later"})
        if method == "initialize" and mode == "reinit_garbled" and issued and not reinit_garbled:
            # A new session's id with a body that is not JSON: the session never opened.
            reinit_garbled = True
            with lock:
                issued.append("sess-%d" % (len(issued) + 1))
                garbled = issued[-1]
            data = b"not json"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Mcp-Session-Id", garbled)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if method == "initialize":
            with lock:
                issued.append("sess-%d" % (len(issued) + 1))
                new_session = issued[-1]
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "result": {
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-http", "version": "1"},
            }}, [("Mcp-Session-Id", new_session)])
        if method == "tools/list" and mode == "legacy_params":
            return self.list_param_tools(request_id)
        if method == "tools/list":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                                     "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}})
        if method != "tools/call":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                                     "error": {"code": -32601, "message": "Method not found"}})
        text = message["params"]["arguments"].get("text", "")
        result = {"content": [{"type": "text", "text": "ok"}]}
        if text == "say the headers":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "error": {
                "code": -32000, "message": "the key %s is not valid for %s (trace %s)" % (
                    self.headers.get("X-Api-Key"), self.headers.get("Authorization").split()[-1],
                    self.headers.get("X-Trace"))}})
        if mode == "slow":
            time.sleep(10)
        if mode == "oversized" and text == "big":
            data = (b'{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "'
                    % request_id + b"x" * (17 * 1024 * 1024) + b'"}]}}')
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if mode == "is_error":
            result = {"content": [{"type": "text", "text": "boom"}], "isError": True}
        if mode == "image":
            result = {"content": [
                {"type": "text", "text": "here"},
                {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
                {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
            ]}
        if mode == "sse":
            return self.stream(request_id)
        if mode in ("sse_cr", "sse_type"):
            return self.stream_plain(request_id, mode)
        if mode == "sse_bad_utf8" and text == "bad":
            return self.stream_raw(b"event: message\ndata: {\"jsonrpc\": \"2.0\", \"id\": "
                                   + str(request_id).encode() + b", \"result\": \"\xff\"}\n\n")
        if mode == "sse_bad_utf8" and text == "unanswered":
            return self.stream_raw(b": nothing more\n\n")
        if mode == "sse_oversized" and text == "big":
            # One event of 17 data lines of 1 MiB each: every line is under the cap, the event over it.
            line = b"data: " + b"x" * (1024 * 1024) + b"\n"
            return self.stream_raw(b"event: message\n" + line * 17 + b"\n")
        if mode in ("sse_bad_utf8", "sse_oversized"):
            reply = {"jsonrpc": "2.0", "id": request_id, "result": result}
            return self.stream_raw(b"event: message\ndata: " + json.dumps(reply).encode() + b"\n\n")
        return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "result": result})

    def modern(self, message):
        # A 2026-07-28 server: no session and no `initialize`. It holds every `tools/call` until
        # the client closes the connection, which is how this protocol cancels a request.
        method, request_id = message.get("method"), message.get("id")
        if request_id is None:
            return self.answer(202)
        if method == "server/discover":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "result": {
                "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}})
        if method == "tools/list" and mode in ("modern_params", "modern_slow_list"):
            return self.list_param_tools(request_id)
        if method == "tools/list":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "result": {
                "tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}})
        if method != "tools/call":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                                     "error": {"code": -32601, "message": "Method not found"}})
        if mode in ("modern_params", "modern_slow_list"):
            return self.checked_call(message)
        deadline = time.time() + 60
        while time.time() < deadline:
            readable, _, _ = select.select([self.connection], [], [], 0.05)
            if readable:
                try:
                    gone = self.connection.recv(1, socket.MSG_PEEK) == b""
                except OSError:
                    gone = True
                if gone:
                    log({"closed": request_id})
                    self.close_connection = True
                    return
        self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                          "result": {"content": [{"type": "text", "text": "ok"}]}})

    def list_param_tools(self, request_id):
        global listings
        with lock:
            listings += 1
            first = listings == 1
        if mode == "modern_slow_list" and not first:
            time.sleep(8)
        self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                          "result": {"tools": param_tools(first)}})

    def checked_call(self, message):
        # Server validation as the 2026 specification asks: the request's headers must agree
        # with its body, or the call is refused with HTTP 400 and JSON-RPC error -32020.
        request_id, params = message["id"], message["params"]

        def refuse(why):
            self.answer(400, {"jsonrpc": "2.0", "id": request_id, "error": {
                "code": -32020, "message": "Header mismatch: " + why}})

        def decoded(value):
            if value.startswith("=?base64?") and value.endswith("?="):
                return base64.b64decode(value[9:-2]).decode()
            return value

        if self.headers.get("Mcp-Method") != "tools/call":
            return refuse("Mcp-Method")
        if decoded(self.headers.get("Mcp-Name") or "") != params["name"]:
            return refuse("Mcp-Name")
        for header, path in CHECKED.get(params["name"], {}).items():
            value = params.get("arguments") or {}
            for step in path:
                value = value.get(step) if isinstance(value, dict) else None
            sent = self.headers.get("Mcp-Param-" + header)
            if value is None and sent is None:
                continue
            if value is None:
                return refuse("Mcp-Param-%s header without a value in the body" % header)
            if sent is None:
                return refuse("Mcp-Param-%s header is missing" % header)
            if isinstance(value, bool):
                same = decoded(sent) == ("true" if value else "false")
            elif isinstance(value, (int, float)):
                same = float(decoded(sent)) == float(value)
            else:
                same = decoded(sent) == value
            if not same:
                return refuse("Mcp-Param-%s header value does not match the body value" % header)
        self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                          "result": {"content": [{"type": "text", "text": "ran"}]}})

    def stream(self, request_id):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def event(message):
            self.wfile.write(b"event: message\ndata: " + json.dumps(message).encode() + b"\n\n")
            self.wfile.flush()

        # A ping that reuses the pending call's id, a notification and a request the client does
        # not offer; the answer comes once the client has replied to both requests.
        event({"jsonrpc": "2.0", "id": request_id, "method": "ping"})
        event({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}})
        event({"jsonrpc": "2.0", "id": "srv-2", "method": "roots/list"})
        replied.wait(10)
        with lock:
            ping = replies.get(str(request_id), {})
            other = replies.get("srv-2", {})
        ok = ping.get("result") == {} and other.get("error", {}).get("code") == -32601
        text = "pong-ok" if ok else "unexpected replies: " + json.dumps(replies)
        event({"jsonrpc": "2.0", "id": request_id,
               "result": {"content": [{"type": "text", "text": text}]}})
        self.close_connection = True


    def stream_raw(self, data):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(data)
            self.wfile.flush()
        except OSError:
            pass  # the client gave up on an oversized event
        self.close_connection = True

    def stream_plain(self, request_id, mode):
        # "sse_cr": lines end with a bare CR, as the event-stream format allows.
        # "sse_type": the media type in another case, with a parameter.
        content_type = "Text/Event-Stream; charset=UTF-8" if mode == "sse_type" else "text/event-stream"
        end = b"\r" if mode == "sse_cr" else b"\n"
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Connection", "close")
        self.end_headers()
        reply = json.dumps({"jsonrpc": "2.0", "id": request_id,
                            "result": {"content": [{"type": "text", "text": "streamed"}]}}).encode()
        self.wfile.write(b": note" + end + b"event: message" + end + b"data: " + reply + end + end)
        self.wfile.flush()
        self.close_connection = True


class Server(ThreadingHTTPServer):
    request_queue_size = 128  # an older Python queues 5: a connection over that is reset on macOS

    def server_bind(self):
        # HTTPServer looks up the name of the address it binds, which takes half a minute on a macOS runner
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

    def handle_error(self, request, client_address):
        pass  # a client that gave up on a reply (the size-cap and timeout cases)


server = Server(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
"#;

/// A running fake server; ended when dropped.
struct Fake {
    _dir: tempfile::TempDir,
    child: std::process::Child,
    port: u16,
    log: PathBuf,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Fake {
    fn url(&self) -> String {
        self.url_at("/mcp")
    }

    fn url_at(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn log(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn start(&self, timeout_secs: f64) -> Result<NativeMcpClient, String> {
        let headers = HashMap::from([("Authorization".to_string(), "Bearer t0ken".to_string())]);
        NativeMcpClient::start_http(self.url(), Some(headers), timeout_secs).await
    }
}

/// Starts the fake server in `mode`, or returns `None` (after printing why) without Python 3 outside
/// CI.
fn fake(mode: &str) -> Option<Fake> {
    fake_with(mode, &[])
}

/// [`fake`] with further arguments for the server (a redirect target).
fn fake_with(mode: &str, extra: &[&str]) -> Option<Fake> {
    let python = support::python_for("mcp_http_transport")?;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake_mcp_http_server.py");
    std::fs::write(&script, SERVER).unwrap();
    let log = dir.path().join("log.jsonl");
    let mut child = std::process::Command::new(&python[0])
        .args(&python[1..])
        .arg(&script)
        .arg(mode)
        .arg(&log)
        .args(extra)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .parse()
        .expect("the fake server printed its port");
    Some(Fake {
        _dir: dir,
        child,
        port,
        log,
    })
}

async fn call(client: &NativeMcpClient, text: &str) -> Result<String, String> {
    client.call_tool("echo", &json!({ "text": text })).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_json_reply_works_and_the_session_id_goes_on_every_later_message() {
    let Some(fake) = fake("json") else { return };
    let client = fake.start(15.0).await.unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
    let log = fake.log();
    let after_initialize: Vec<_> = log
        .iter()
        .skip_while(|entry| entry["method"] != "initialize")
        .skip(1)
        .collect();
    let methods: Vec<_> = after_initialize
        .iter()
        .filter_map(|entry| entry["method"].as_str())
        .collect();
    assert_eq!(
        methods,
        ["notifications/initialized", "tools/call"],
        "{log:?}"
    );
    for entry in after_initialize
        .iter()
        .filter(|e| e.get("method").is_some())
    {
        assert_eq!(entry["session"], "sess-1", "{log:?}");
        assert!(entry["protocol"].is_string(), "{log:?}");
        assert_eq!(entry["auth"], true, "{log:?}");
    }
    assert_eq!(log.last().unwrap()["delete"], "sess-1", "{log:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_sse_reply_is_read_and_server_requests_are_answered_not_taken_as_replies() {
    let Some(fake) = fake("sse") else { return };
    let client = fake.start(15.0).await.unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "pong-ok");
    client.close().await;
}

/// An SSE reply whose lines end with a bare CR, or whose media type is spelled in another case
/// with a parameter, is read as an event stream.
#[tokio::test(flavor = "multi_thread")]
async fn sse_replies_with_bare_cr_lines_or_a_media_type_parameter_are_read() {
    for mode in ["sse_cr", "sse_type"] {
        let Some(fake) = fake(mode) else { return };
        let client = fake.start(15.0).await.unwrap();
        assert_eq!(
            call(&client, "hi").await.as_deref(),
            Ok("streamed"),
            "{mode}"
        );
        client.close().await;
    }
}

/// The POSTs in the log: (method, session id it carried).
fn posts(log: &[serde_json::Value]) -> Vec<(String, Option<String>)> {
    log.iter()
        .filter(|entry| entry.get("method").is_some())
        .map(|entry| {
            (
                entry["method"].as_str().unwrap_or("").to_string(),
                entry["session"].as_str().map(str::to_string),
            )
        })
        .collect()
}

fn post(method: &str, session: Option<&str>) -> (String, Option<String>) {
    (method.to_string(), session.map(str::to_string))
}

/// The server ends the session on the first `tools/call` (404). As the specification requires,
/// the client starts a new session with an `initialize` that carries no session id. The call
/// itself is not sent again (the server's state of the old session is gone): it fails with an
/// error saying it did not run and may be repeated, and the next call works on the new session.
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_session_is_replaced_and_the_tool_call_is_not_sent_twice() {
    let Some(fake) = fake("lost") else { return };
    let client = fake.start(15.0).await.unwrap();
    let error = call(&client, "hi").await.unwrap_err();
    assert!(
        error.contains("ended the session") && error.contains("did not run"),
        "{error}"
    );
    assert!(error.contains("Call the tool again"), "{error}");
    assert_eq!(call(&client, "again").await.unwrap(), "ok");
    client.close().await;
    let log = fake.log();
    let after_first_call: Vec<_> = posts(&log)
        .into_iter()
        .skip_while(|(method, _)| method != "tools/call")
        .collect();
    assert_eq!(
        after_first_call,
        [
            post("tools/call", Some("sess-1")),
            post("initialize", None),
            post("notifications/initialized", Some("sess-2")),
            post("tools/call", Some("sess-2")),
        ],
        "{log:?}"
    );
    assert_eq!(log.last().unwrap()["delete"], "sess-2", "{log:?}");
}

/// When the new session cannot be opened (its `initialize` fails), the call fails saying so, and
/// the next message opens the session first instead of going out without one.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_could_not_be_replaced_is_replaced_before_the_next_message() {
    let Some(fake) = fake("lost_reinit_fails") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let error = call(&client, "hi").await.unwrap_err();
    assert!(error.contains("could not be opened"), "{error}");
    assert_eq!(call(&client, "again").await.unwrap(), "ok");
    client.close().await;
    let log = fake.log();
    let after_first_call: Vec<_> = posts(&log)
        .into_iter()
        .skip_while(|(method, _)| method != "tools/call")
        .collect();
    assert_eq!(
        after_first_call,
        [
            post("tools/call", Some("sess-1")),
            post("initialize", None),
            post("initialize", None),
            post("notifications/initialized", Some("sess-2")),
            post("tools/call", Some("sess-2")),
        ],
        "{log:?}"
    );
}

/// A read the server refused because it ended the session is sent again on the new session,
/// without the caller seeing the 404.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_on_an_ended_session_is_replayed_on_a_new_one() {
    let Some(fake) = fake("lost_list") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
    let log = fake.log();
    let after_list: Vec<_> = posts(&log)
        .into_iter()
        .skip_while(|(method, _)| method != "tools/list")
        .collect();
    assert_eq!(
        after_list,
        [
            post("tools/list", Some("sess-1")),
            post("initialize", None),
            post("notifications/initialized", Some("sess-2")),
            post("tools/list", Some("sess-2")),
            post("tools/call", Some("sess-2")),
        ],
        "{log:?}"
    );
}

/// A server that ends every session at once: each request opens at most one new session, and a
/// 404 on a new session before anything succeeded on it fails that request. No loop, and the
/// client stays usable: the next request opens another session.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_404_right_after_a_new_session_fails_that_request_only() {
    let Some(fake) = fake("lost_always") else {
        return;
    };
    // A read: replayed once on the new session, whose 404 fails it.
    let client = fake.start(15.0).await.unwrap();
    let error = client.list_tools().await.unwrap_err();
    assert!(error.contains("again"), "{error}");
    // The next request was never sent: it opens one new session and is sent on it, once. A
    // tool call that got a 404 did not run, and the error says so.
    let error = call(&client, "later").await.unwrap_err();
    assert!(error.contains("again"), "{error}");
    assert!(error.contains("did not run"), "{error}");
    client.close().await;
    let requests: Vec<_> = posts(&fake.log())
        .into_iter()
        .filter(|(method, _)| method != "notifications/initialized" && method != "server/discover")
        .collect();
    assert_eq!(
        requests,
        [
            post("initialize", None),
            post("tools/list", Some("sess-1")),
            post("initialize", None),
            post("tools/list", Some("sess-2")),
            post("initialize", None),
            post("tools/call", Some("sess-3")),
        ]
    );
}

/// The same for tool calls: a call the server answered with a 404 fails as not run and opens a
/// new session, which the accepted `notifications/initialized` confirms; so every later call that
/// gets a 404 opens one more session (one per call) and fails as not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_on_a_server_that_ends_every_session_opens_at_most_one_session_per_call() {
    let Some(fake) = fake("lost_always") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    for text in ["one", "two", "three"] {
        let error = call(&client, text).await.unwrap_err();
        assert!(error.contains("did not run"), "{text}: {error}");
    }
    client.close().await;
    let calls: Vec<_> = posts(&fake.log())
        .into_iter()
        .filter(|(method, _)| method == "tools/call" || method == "initialize")
        .collect();
    assert_eq!(
        calls,
        [
            post("initialize", None),
            post("tools/call", Some("sess-1")),
            post("initialize", None),
            post("tools/call", Some("sess-2")),
            post("initialize", None),
            post("tools/call", Some("sess-3")),
            post("initialize", None),
        ]
    );
}

/// Requests in flight together that all see the server end their session open one new session
/// between them and are all sent again on it; no message other than `initialize` goes out without
/// a session id, and `initialize` never carries one.
#[tokio::test(flavor = "multi_thread")]
async fn requests_that_saw_the_same_404_open_one_new_session() {
    let Some(fake) = fake("concurrent") else {
        return;
    };
    let client = std::sync::Arc::new(fake.start(15.0).await.unwrap());
    let lists: Vec<_> = (0..8)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.list_tools().await })
        })
        .collect();
    for list in lists {
        let tools = list.await.unwrap().unwrap();
        assert_eq!(tools.len(), 1, "{tools:?}");
    }
    client.close().await;
    let posts = posts(&fake.log());
    let count = |wanted: &(String, Option<String>)| posts.iter().filter(|p| *p == wanted).count();
    assert_eq!(count(&post("initialize", None)), 2, "{posts:?}");
    assert_eq!(count(&post("tools/list", Some("sess-1"))), 8, "{posts:?}");
    assert_eq!(count(&post("tools/list", Some("sess-2"))), 8, "{posts:?}");
    // (`server/discover`, before any session, asks which protocol the server speaks.)
    for (method, session) in posts
        .iter()
        .filter(|(method, _)| method != "server/discover")
    {
        assert_eq!(method == "initialize", session.is_none(), "{posts:?}");
    }
}

/// A new session whose `initialize` was answered with an id but no valid result never opened: the
/// next request opens a session with an `initialize` that carries no id (not the half-issued one),
/// and works.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_whose_initialize_failed_is_not_used_or_sent_back() {
    let Some(fake) = fake("reinit_garbled") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let error = call(&client, "hi").await.unwrap_err();
    assert!(error.contains("could not be opened"), "{error}");
    assert_eq!(call(&client, "again").await.unwrap(), "ok");
    client.close().await;
    let log = fake.log();
    let after_first_call: Vec<_> = posts(&log)
        .into_iter()
        .skip_while(|(method, _)| method != "tools/call")
        .collect();
    assert_eq!(
        after_first_call,
        [
            post("tools/call", Some("sess-1")),
            post("initialize", None),
            post("initialize", None),
            post("notifications/initialized", Some("sess-3")),
            post("tools/call", Some("sess-3")),
        ],
        "{log:?}"
    );
    // The id of the session that never opened was ended at once.
    assert!(
        log.iter().any(|entry| entry["delete"] == "sess-2"),
        "{log:?}"
    );
}

/// A notification the server refused because it ended the session is sent again on a new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_on_an_ended_session_is_sent_again_on_a_new_one() {
    let Some(fake) = fake("lost_notify") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    client
        .send_notification("notifications/roots/list_changed", &json!({}))
        .await
        .unwrap();
    client.close().await;
    let log = fake.log();
    let after: Vec<_> = posts(&log)
        .into_iter()
        .skip_while(|(method, _)| method != "notifications/roots/list_changed")
        .collect();
    assert_eq!(
        after,
        [
            post("notifications/roots/list_changed", Some("sess-1")),
            post("initialize", None),
            post("notifications/initialized", Some("sess-2")),
            post("notifications/roots/list_changed", Some("sess-2")),
        ],
        "{log:?}"
    );
}

/// A new session is used by no other message before the server accepted its
/// `notifications/initialized`: a request that starts while that notification is on its way waits
/// and is sent after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_is_used_only_after_notifications_initialized_was_accepted() {
    let Some(fake) = fake("slow_initialized") else {
        return;
    };
    let client = std::sync::Arc::new(fake.start(15.0).await.unwrap());
    let listing = {
        let client = client.clone();
        tokio::spawn(async move { client.list_tools().await })
    };
    // Call only while the new session's notification is being answered.
    let begun = std::time::Instant::now();
    while !fake
        .log()
        .iter()
        .any(|entry| entry["initializing"] == "sess-2")
    {
        assert!(
            begun.elapsed() < Duration::from_secs(30),
            "{:?}",
            fake.log()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(call(&client, "fresh").await.unwrap(), "ok");
    assert_eq!(listing.await.unwrap().unwrap().len(), 1);
    client.close().await;
    let log = fake.log();
    let ready = log
        .iter()
        .position(|entry| entry["ready"] == "sess-2")
        .unwrap_or_else(|| panic!("{log:?}"));
    let fresh = log
        .iter()
        .position(|entry| entry["method"] == "tools/call")
        .unwrap_or_else(|| panic!("{log:?}"));
    assert!(ready < fresh, "{log:?}");
    assert_eq!(log[fresh]["session"], "sess-2", "{log:?}");
}

/// When the server does not accept `notifications/initialized` on a new session, the session is
/// not used: the request fails, and the next request opens a session again.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_whose_notifications_initialized_failed_is_opened_again() {
    let Some(fake) = fake("initialized_fails") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let error = client.list_tools().await.unwrap_err();
    assert!(error.contains("could not be opened"), "{error}");
    assert_eq!(client.list_tools().await.unwrap().len(), 1);
    client.close().await;
    let after_list: Vec<_> = posts(&fake.log())
        .into_iter()
        .skip_while(|(method, _)| method != "tools/list")
        .collect();
    assert_eq!(
        after_list,
        [
            post("tools/list", Some("sess-1")),
            post("initialize", None),
            post("notifications/initialized", Some("sess-2")),
            post("initialize", None),
            post("notifications/initialized", Some("sess-3")),
            post("tools/list", Some("sess-3")),
        ]
    );
}

/// Requests that all saw the session end, against a server whose `initialize` never answers:
/// one `initialize` is sent for all of them, and they all fail within about one timeout, not one
/// after another.
#[tokio::test(flavor = "multi_thread")]
async fn requests_waiting_on_a_new_session_that_cannot_open_fail_together() {
    let Some(fake) = fake("reinit_hangs") else {
        return;
    };
    let client = std::sync::Arc::new(fake.start(2.0).await.unwrap());
    let started = Instant::now();
    let calls: Vec<_> = (0..8)
        .map(|n| {
            let client = client.clone();
            tokio::spawn(async move { call(&client, &format!("call {n}")).await })
        })
        .collect();
    for call in calls {
        let error = call.await.unwrap().unwrap_err();
        assert!(error.contains("could not be opened"), "{error}");
        assert!(error.contains("did not run"), "{error}");
    }
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    let initializes = posts(&fake.log())
        .iter()
        .filter(|(method, _)| method == "initialize")
        .count();
    assert_eq!(initializes, 2);
}

/// A paged listing whose session the server ends between pages starts again from the first page
/// on the new session: a cursor of the ended session is never sent on the new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_paged_listing_starts_again_when_the_session_ends_between_pages() {
    let Some(fake) = fake("paged_lost") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|tool| tool["name"].clone()).collect();
    assert_eq!(names, [json!("echo"), json!("echo2")]);
    client.close().await;
    let lists: Vec<_> = fake
        .log()
        .into_iter()
        .filter(|entry| entry["method"] == "tools/list")
        .map(|entry| (entry["session"].clone(), entry["cursor"].clone()))
        .collect();
    assert_eq!(
        lists,
        [
            (json!("sess-1"), json!(null)),
            (json!("sess-1"), json!("sess-1:c1")),
            (json!("sess-2"), json!(null)),
            (json!("sess-2"), json!("sess-2:c1")),
        ]
    );
}

/// The URL is sent exactly as configured: a server whose endpoint is `/mcp/` (and that redirects
/// `/mcp` there) works when configured with `/mcp/`.
#[tokio::test(flavor = "multi_thread")]
async fn the_url_is_sent_exactly_as_configured_with_its_trailing_slash() {
    let Some(fake) = fake("slash") else { return };
    let client = NativeMcpClient::start_http(fake.url_at("/mcp/"), None, 15.0)
        .await
        .unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
    let error = match NativeMcpClient::start_http(fake.url_at("/mcp"), None, 15.0).await {
        Ok(_) => panic!("the redirect was followed"),
        Err(error) => error,
    };
    assert!(error.contains("HTTP 307"), "{error}");
}

/// An SSE reply that is not valid UTF-8 fails that request with a clear error; the client stays
/// usable.
#[tokio::test(flavor = "multi_thread")]
async fn an_sse_reply_that_is_not_utf8_fails_clearly_and_the_client_stays_usable() {
    let Some(fake) = fake("sse_bad_utf8") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let error = call(&client, "bad").await.unwrap_err();
    assert!(
        error.starts_with("MCP server sent an event stream that is not valid UTF-8 ("),
        "{error}"
    );
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

/// A stream that ends before the answer leaves open whether the tool ran, and the error says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_ends_before_the_answer_says_that_the_call_may_have_run() {
    let Some(fake) = fake("sse_bad_utf8") else {
        return;
    };
    let client = fake.start(15.0).await.unwrap();
    let error = call(&client, "unanswered").await.unwrap_err();
    assert!(error.ends_with("the tool call may have run"), "{error}");
    client.close().await;
}

/// An SSE event over the message cap, made of lines that are each under it, is discarded with a
/// clear error; the client stays usable.
#[tokio::test(flavor = "multi_thread")]
async fn an_sse_event_over_the_size_cap_fails_clearly_and_the_client_stays_usable() {
    let Some(fake) = fake("sse_oversized") else {
        return;
    };
    let client = fake.start(30.0).await.unwrap();
    let error = call(&client, "big").await.unwrap_err();
    assert!(error.contains("larger than"), "{error}");
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

/// A server spec header that the transport sets itself is refused when the client starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_the_transport_sets_is_refused_in_the_spec() {
    for name in [
        "Mcp-Session-Id",
        "accept",
        "MCP-Protocol-Version",
        "Mcp-Param-Region",
        "mcp-param-x",
    ] {
        let headers = HashMap::from([(name.to_string(), "x".to_string())]);
        let error = match NativeMcpClient::start_http(
            "http://127.0.0.1:9/mcp".to_string(),
            Some(headers),
            5.0,
        )
        .await
        {
            Ok(_) => panic!("{name} was accepted"),
            Err(error) => error,
        };
        assert!(error.contains(&format!("'{name}'")), "{error}");
        assert!(error.contains("set by the transport"), "{error}");
    }
}

/// Waits until the fake has logged a `tools/call` and returns its request id.
async fn logged_call(fake: &Fake) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = fake.log();
        if let Some(entry) = log.iter().find(|entry| entry["method"] == "tools/call") {
            return entry["id"].clone();
        }
        assert!(Instant::now() < deadline, "no tools/call came: {log:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until the fake has logged an entry `seen` accepts.
async fn logged(fake: &Fake, what: &str, seen: impl Fn(&serde_json::Value) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = fake.log();
        if log.iter().any(&seen) {
            return;
        }
        assert!(Instant::now() < deadline, "{what} never came: {log:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A client whose tool calls may take two seconds and whose other requests thirty.
async fn start_with_short_calls(fake: &Fake) -> NativeMcpClient {
    let timeouts = McpTimeouts {
        request: Duration::from_secs(30),
        tool_call: Duration::from_secs(2),
    };
    NativeMcpClient::start_http_with_client_info(fake.url(), None, timeouts, None, None)
        .await
        .unwrap()
}

/// A call made and dropped once the server has it, as when its run is cancelled; returns the
/// call's request id.
async fn dropped_call(fake: &Fake, client: &Arc<NativeMcpClient>) -> serde_json::Value {
    let made = tokio::spawn({
        let client = client.clone();
        async move { call(&client, "hi").await }
    });
    let id = logged_call(fake).await;
    made.abort();
    assert!(made.await.unwrap_err().is_cancelled());
    id
}

/// 2025 protocol: a call that times out is cancelled on the server with its request id (closing
/// the connection does not cancel a request there).
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_times_out_is_cancelled_on_the_server() {
    let Some(fake) = fake("slow") else { return };
    let client = start_with_short_calls(&fake).await;
    let error = call(&client, "hi").await.unwrap_err();
    assert!(error.contains("timed out after 2s"), "{error}");
    let id = logged_call(&fake).await;
    logged(&fake, "the cancellation", |entry| {
        entry["method"] == "notifications/cancelled" && entry["request_id"] == id
    })
    .await;
    client.close().await;
}

/// 2025 protocol: a call whose run is cancelled (its future dropped) is cancelled on the server
/// too.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_is_cancelled_on_the_server() {
    let Some(fake) = fake("slow") else { return };
    let client = Arc::new(fake.start(30.0).await.unwrap());
    let id = dropped_call(&fake, &client).await;
    logged(&fake, "the cancellation", |entry| {
        entry["method"] == "notifications/cancelled" && entry["request_id"] == id
    })
    .await;
    client.close().await;
}

/// 2026-07-28 protocol: closing the response stream is the cancellation, and no
/// `notifications/cancelled` is posted. The server sees the connection of a dropped call and of
/// a call that timed out close; the listing afterwards gives a stray notification time to
/// arrive before the log is read.
#[tokio::test(flavor = "multi_thread")]
async fn under_the_2026_protocol_a_call_is_cancelled_by_closing_its_stream_only() {
    let Some(fake) = fake("modern") else { return };
    let client = Arc::new(start_with_short_calls(&fake).await);
    let id = dropped_call(&fake, &client).await;
    logged(&fake, "the close of the dropped call", |entry| {
        entry["closed"] == id
    })
    .await;
    let error = call(&client, "hi").await.unwrap_err();
    assert!(error.contains("timed out after 2s"), "{error}");
    logged(&fake, "the close of the call that timed out", |entry| {
        entry["closed"].is_number() && entry["closed"] != id
    })
    .await;
    assert_eq!(client.list_tools().await.unwrap().len(), 1);
    let log = fake.log();
    assert!(
        !log.iter()
            .any(|entry| entry["method"] == "notifications/cancelled"),
        "{log:?}"
    );
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_server_times_out() {
    let Some(fake) = fake("slow") else { return };
    let client = NativeMcpClient::start_http(fake.url(), None, 2.0)
        .await
        .unwrap();
    let started = Instant::now();
    let error = call(&client, "hi").await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(8), "{error}");
    assert!(error.contains("timed out"), "{error}");
    client.close().await;
}

/// A transport failure names the server's origin (the HTTP library prints the URL), without its
/// userinfo, path and query, which may hold secrets (hosted MCP URLs often carry one in the path).
#[tokio::test(flavor = "multi_thread")]
async fn a_transport_error_names_the_origin_without_the_urls_secrets() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let url = format!("http://user:pw-s3cret@127.0.0.1:{port}/p-s3cret/mcp?token=q-s3cret");
    let error = match NativeMcpClient::start_http(url, None, 5.0).await {
        Ok(_) => panic!("nothing listens on port {port}"),
        Err(error) => error,
    };
    assert!(
        error.contains(&format!("http://127.0.0.1:{port}/…")),
        "{error}"
    );
    assert!(!error.contains("s3cret"), "{error}");
    // The cause is named (here the refused connection), not only the kind of failure.
    assert!(error.contains("os error"), "{error}");
}

/// A server that answers with a redirect to another host gets no credential sent on: the
/// client follows no redirect and names the status and the target host.
#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_is_not_followed_and_no_credential_reaches_its_target() {
    let Some(target) = fake("json") else { return };
    let location = format!("http://localhost:{}/mcp?token=l-s3cret", target.port);
    let Some(redirecting) = fake_with("json", &[&location]) else {
        return;
    };
    let headers = HashMap::from([
        ("X-Api-Key".to_string(), "k-s3cret".to_string()),
        ("Authorization".to_string(), "Bearer t0ken".to_string()),
    ]);
    let error = match NativeMcpClient::start_http(redirecting.url(), Some(headers), 10.0).await {
        Ok(_) => panic!("the redirect was followed"),
        Err(error) => error,
    };
    assert!(error.contains("HTTP 307"), "{error}");
    assert!(
        error.contains(&format!("a redirect to http://localhost:{};", target.port)),
        "{error}"
    );
    assert!(!error.contains("s3cret"), "{error}");
    let sent = redirecting.log();
    assert!(
        sent.iter().any(|entry| entry["api_key"] == "k-s3cret"),
        "{sent:?}"
    );
    assert_eq!(target.log(), Vec::<serde_json::Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_over_the_size_cap_fails_clearly_and_the_client_stays_usable() {
    let Some(fake) = fake("oversized") else {
        return;
    };
    let client = fake.start(30.0).await.unwrap();
    let error = call(&client, "big").await.unwrap_err();
    assert!(error.contains("larger than"), "{error}");
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_error_result_is_reported_as_an_error() {
    let Some(fake) = fake("is_error") else { return };
    let client = fake.start(15.0).await.unwrap();
    let output = client
        .call_tool_output("echo", &json!({"text": "hi"}))
        .await
        .unwrap();
    assert!(output.is_error);
    assert_eq!(output.text(), "boom");
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn image_content_becomes_an_image_part_and_other_content_a_note() {
    let Some(fake) = fake("image") else { return };
    let client = fake.start(15.0).await.unwrap();
    let output = client
        .call_tool_output("echo", &json!({"text": "hi"}))
        .await
        .unwrap();
    assert!(!output.is_error);
    assert_eq!(output.parts.len(), 3, "{:?}", output.parts);
    assert_eq!(output.parts[0], MessagePart::text("here"));
    assert_eq!(
        output.parts[1],
        MessagePart::image("image/png", "iVBORw0KGgo=")
    );
    let MessagePart::Text { text } = &output.parts[2] else {
        panic!("{:?}", output.parts);
    };
    assert!(text.contains("audio"), "{text}");
    let text = call(&client, "hi").await.unwrap();
    assert!(
        text.contains("here") && text.contains("[image: image/png]") && text.contains("audio"),
        "{text}"
    );
    client.close().await;
}

/// The tools the fake has been asked to run, in order: each with its `Mcp-Param-*` headers.
fn tool_calls(fake: &Fake) -> Vec<(String, serde_json::Value)> {
    fake.log()
        .iter()
        .filter(|entry| entry["method"] == "tools/call")
        .map(|entry| {
            (
                entry["tool"].as_str().unwrap().to_string(),
                entry["param_headers"].clone(),
            )
        })
        .collect()
}

fn names(tools: &[serde_json::Value]) -> Vec<&str> {
    tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

/// 2026-07-28 protocol: a parameter annotated with `x-mcp-header` is sent in its
/// `Mcp-Param-*` header as well as in the body, in the encoding of the specification (the server
/// checks each header against the body and refuses a mismatch); an absent or `null` argument
/// sends none. A tool whose annotation is invalid is left out of the listing, with the reason
/// kept, and the other tools stay. An argument of the wrong type fails before the call is sent.
#[tokio::test(flavor = "multi_thread")]
async fn under_the_2026_protocol_annotated_parameters_are_sent_in_headers_too() {
    let Some(fake) = fake("modern_params") else {
        return;
    };
    let client = NativeMcpClient::start_http(fake.url(), None, 30.0)
        .await
        .unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(
        names(&tools),
        ["execute_sql", "moved", "wants_more", "plain", "turns_bad"]
    );
    let rejected = client.rejected_tools();
    assert_eq!(
        rejected
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["bad_place", "bad_name"]
    );
    assert!(
        rejected[0].1.contains("reached through `properties` alone"),
        "{rejected:?}"
    );
    assert!(
        rejected[1].1.contains("is not a header name"),
        "{rejected:?}"
    );

    let run = |arguments: serde_json::Value| {
        let client = &client;
        async move { client.call_tool("execute_sql", &arguments).await }
    };
    assert_eq!(
        run(
            json!({"region": "us-west1", "query": "SELECT * FROM users", "limit": 42,
                   "dry": true, "target": {"tenant": "Zoë"}})
        )
        .await
        .unwrap(),
        "ran"
    );
    assert_eq!(
        run(json!({"query": "SELECT 1", "dry": null, "target": {}}))
            .await
            .unwrap(),
        "ran"
    );
    assert_eq!(
        run(json!({"query": "q", "region": " padded ", "limit": -7.0, "dry": false}))
            .await
            .unwrap(),
        "ran"
    );
    let refused = run(json!({"query": "q", "region": 5})).await.unwrap_err();
    assert_eq!(
        refused,
        "the argument 'region' is sent to the MCP server in the header Mcp-Param-Region and \
         must be a string; the call was not sent"
    );
    assert_eq!(
        client.call_tool("plain", &json!({"a": 1})).await.unwrap(),
        "ran"
    );
    assert_eq!(
        tool_calls(&fake),
        [
            (
                "execute_sql".to_string(),
                json!({"mcp-param-region": "us-west1", "mcp-param-limit": "42",
                       "mcp-param-dry-run": "true", "mcp-param-tenant": "=?base64?Wm/Dqw==?="})
            ),
            ("execute_sql".to_string(), json!({})),
            (
                "execute_sql".to_string(),
                json!({"mcp-param-region": "=?base64?IHBhZGRlZCA=?=", "mcp-param-limit": "-7",
                       "mcp-param-dry-run": "false"})
            ),
            ("plain".to_string(), json!({})),
        ]
    );
    client.close().await;
}

/// 2026-07-28 protocol: when the server refuses a call because its headers do not match (HTTP
/// 400, error -32020), the tools are listed again and the call is sent once more if that changes
/// its headers: a tool whose annotation changed since it was listed, and a tool that was never
/// listed by this client, both run. When the listing changes nothing, the call is not repeated
/// and the server's refusal is the error.
#[tokio::test(flavor = "multi_thread")]
async fn under_the_2026_protocol_a_header_mismatch_is_answered_by_listing_the_tools_again() {
    let Some(fake) = fake("modern_params") else {
        return;
    };
    // never listed by this client: the first call carries no parameter header
    let unlisted = NativeMcpClient::start_http(fake.url(), None, 30.0)
        .await
        .unwrap();
    assert_eq!(
        unlisted
            .call_tool("execute_sql", &json!({"query": "q", "region": "eu"}))
            .await
            .unwrap(),
        "ran"
    );
    assert_eq!(
        tool_calls(&fake),
        [
            ("execute_sql".to_string(), json!({})),
            ("execute_sql".to_string(), json!({"mcp-param-region": "eu"})),
        ]
    );
    unlisted.close().await;

    // listed before the tool changed: that listing was the server's first, which named the
    // header `Old`; the server checks `New`
    let fake = self::fake("modern_params").unwrap();
    let client = NativeMcpClient::start_http(fake.url(), None, 30.0)
        .await
        .unwrap();
    client.list_tools().await.unwrap();
    assert_eq!(
        client
            .call_tool("moved", &json!({"key": "k"}))
            .await
            .unwrap(),
        "ran"
    );
    let lists = |fake: &Fake| {
        fake.log()
            .iter()
            .filter(|entry| entry["method"] == "tools/list")
            .count()
    };
    assert_eq!(
        tool_calls(&fake),
        [
            ("moved".to_string(), json!({"mcp-param-old": "k"})),
            ("moved".to_string(), json!({"mcp-param-new": "k"})),
        ]
    );
    assert_eq!(lists(&fake), 2);

    // a listing that changes nothing: one call, one more listing, the server's words
    let refused = client
        .call_tool("wants_more", &json!({"key": "k"}))
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        "MCP server refused the headers of the request (HTTP 400, HeaderMismatch): Header \
         mismatch: Mcp-Param-Hidden header is missing"
    );
    assert_eq!(tool_calls(&fake).len(), 3);
    assert_eq!(lists(&fake), 3);
    client.close().await;
}

/// The annotation belongs to the 2026-07-28 protocol. With a 2025 server nothing changes: every
/// listed tool is given, whatever its annotations, and a call carries no `Mcp-Param-*` header.
#[tokio::test(flavor = "multi_thread")]
async fn under_the_2025_protocol_the_annotation_changes_nothing() {
    let Some(fake) = fake("legacy_params") else {
        return;
    };
    let client = fake.start(30.0).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(
        names(&tools),
        [
            "execute_sql",
            "bad_place",
            "bad_name",
            "moved",
            "wants_more",
            "plain",
            "turns_bad"
        ]
    );
    assert_eq!(client.rejected_tools(), []);
    client
        .call_tool(
            "execute_sql",
            &json!({"query": "q", "region": "eu", "text": ""}),
        )
        .await
        .unwrap();
    assert_eq!(tool_calls(&fake), [("execute_sql".to_string(), json!({}))]);
    client.close().await;
}

/// No error of the client repeats a value of the headers the server was given: a server may
/// say the key it refused in its error, and a host logs errors and a session stores them. The
/// header's name stands in the value's place, also for the credential alone of a value that is a
/// scheme and a credential; a value of fewer than eight characters is left.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_does_not_repeat_a_value_of_the_servers_headers() {
    let Some(fake) = fake("json") else { return };
    let headers = HashMap::from([
        ("X-Api-Key".to_string(), "k-s3cret-51f0".to_string()),
        (
            "Authorization".to_string(),
            "Bearer t0ken-9c2e77".to_string(),
        ),
        ("X-Trace".to_string(), "on".to_string()),
    ]);
    let client = NativeMcpClient::start_http(fake.url(), Some(headers), 15.0)
        .await
        .unwrap();
    assert_eq!(
        call(&client, "say the headers").await.unwrap_err(),
        "the key [value of header X-Api-Key] is not valid for [value of header Authorization] \
         (trace on)"
    );
    client.close().await;
}

/// When the tools are listed again after a header mismatch and the new listing no longer offers
/// the tool (its annotation became invalid), the call is not sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_the_new_listing_rejects_is_not_called_again() {
    let Some(fake) = fake("modern_params") else {
        return;
    };
    let client = NativeMcpClient::start_http(fake.url(), None, 30.0)
        .await
        .unwrap();
    client.list_tools().await.unwrap();
    let refused = client
        .call_tool("turns_bad", &json!({"key": "k"}))
        .await
        .unwrap_err();
    assert!(refused.contains("HeaderMismatch"), "{refused}");
    assert_eq!(tool_calls(&fake).len(), 1);
    client.close().await;
}

/// Listing the tools again and sending the call once more share one time limit, that of the call.
#[tokio::test(flavor = "multi_thread")]
async fn the_recovery_from_a_header_mismatch_has_one_time_limit() {
    let Some(fake) = fake("modern_slow_list") else {
        return;
    };
    let timeouts = McpTimeouts {
        request: Duration::from_secs(30),
        tool_call: Duration::from_secs(2),
    };
    let client =
        NativeMcpClient::start_http_with_client_info(fake.url(), None, timeouts, None, None)
            .await
            .unwrap();
    client.list_tools().await.unwrap();
    let error = client
        .call_tool("moved", &json!({"key": "k"}))
        .await
        .unwrap_err();
    assert!(error.contains("within 2s"), "{error}");
    assert_eq!(tool_calls(&fake).len(), 1);
    client.close().await;
}
