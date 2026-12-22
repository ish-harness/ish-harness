//! The Streamable HTTP MCP transport against a scripted fake server (Python `http.server`, written
//! by the test). The fake behaves as the specification asks of a strict server: it refuses a POST
//! whose `Accept` lacks `application/json` or `text/event-stream` (406), and a message after
//! `initialize` without a session id it issued (400), and answers 404 to a session it ended. The
//! interpreter is found as for the stdio tests; without one every case prints a line starting
//! `SKIP mcp_http_transport:` and passes, except in CI (`CI` set), where it fails. The cases use
//! no POSIX shell and run on Windows too.

#[path = "support/python.rs"]
mod support;

use ish_caps::mcp::transports::NativeMcpClient;
use ish_data_plane::types::MessagePart;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SERVER: &str = r#"
import json, sys, threading, time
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
             "api_key": self.headers.get("X-Api-Key")})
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
        if method == "tools/list":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                                     "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}})
        if method != "tools/call":
            return self.answer(200, {"jsonrpc": "2.0", "id": request_id,
                                     "error": {"code": -32601, "message": "Method not found"}})
        text = message["params"]["arguments"].get("text", "")
        result = {"content": [{"type": "text", "text": "ok"}]}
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
        if mode == "sse_oversized" and text == "big":
            # One event of 17 data lines of 1 MiB each: every line is under the cap, the event over it.
            line = b"data: " + b"x" * (1024 * 1024) + b"\n"
            return self.stream_raw(b"event: message\n" + line * 17 + b"\n")
        if mode in ("sse_bad_utf8", "sse_oversized"):
            reply = {"jsonrpc": "2.0", "id": request_id, "result": result}
            return self.stream_raw(b"event: message\ndata: " + json.dumps(reply).encode() + b"\n\n")
        return self.answer(200, {"jsonrpc": "2.0", "id": request_id, "result": result})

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
    tokio::time::sleep(Duration::from_millis(500)).await;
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
    for name in ["Mcp-Session-Id", "accept", "MCP-Protocol-Version"] {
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
