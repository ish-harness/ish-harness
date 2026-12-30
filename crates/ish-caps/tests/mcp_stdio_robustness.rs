//! A stdio MCP server that misbehaves must not hang the client or outlive it.
//!
//! Each case starts a small scripted server (Python, written by the test) that logs heavily,
//! never finishes `initialize`, prints bytes that are not UTF-8, sends its own requests, stops
//! reading its input or exits. The interpreter is the first Python 3 among `python3`, `python` and
//! `py -3` (Windows runners usually have only the last two); without one every case prints a line
//! starting `SKIP mcp_stdio_robustness:` and passes, except in CI (`CI` set), where it fails. They use no POSIX shell and run on Windows too: there the process checks look the pid up with
//! `tasklist`, and the server's processes are ended through its Job Object.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[path = "support/python.rs"]
mod support;

use ish_caps::jobs::procid;
use ish_caps::mcp::transports::{McpTimeouts, NativeMcpClient};
use ish_caps::mcp::McpOutputStore;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SERVER: &str = r#"
import json, os, subprocess, sys, time

mode = sys.argv[1]
pid_file = sys.argv[2] if len(sys.argv) > 2 else None

# The child of "graceful_child": on SIGTERM it takes a moment to finish its work, writes
# `<pid file>.term`, then exits; `<pid file>.ready` says the handler is in place.
GRACEFUL_CHILD = """
import signal, sys, time
marker = sys.argv[1]
def stop(*_):
    time.sleep(0.4)
    with open(marker + ".term", "w") as handle:
        handle.write("finished")
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
open(marker + ".ready", "w").close()
while True:
    time.sleep(1)
"""

# First thing: record this process and a child it starts (a grandchild of the client, as a server
# started through npx or uvx has). Nothing is answered before the file exists.
if pid_file:
    if mode == "graceful_child":
        code, args = GRACEFUL_CHILD, [pid_file]
    else:
        code, args = "import time\nwhile True: time.sleep(1)", []
    child = subprocess.Popen(
        [sys.executable, "-c", code] + args,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    with open(pid_file + ".tmp", "w") as handle:
        handle.write(f"{os.getpid()} {child.pid}")
    os.replace(pid_file + ".tmp", pid_file)

out = sys.stdout.buffer
stdin = sys.stdin.buffer


def send(message):
    out.write(json.dumps(message).encode() + b"\n")
    out.flush()


if mode == "exit_at_start_with_token":
    sys.stderr.write("fatal: the token %s has expired\n" % os.environ["ISH_TEST_TOKEN"])
    sys.stderr.flush()
    os._exit(2)

if mode == "exit_at_start":
    sys.stderr.write("fatal: start-marker\n")
    sys.stderr.flush()
    os._exit(2)

if mode == "hang":
    # Answer the client's first request (server/discover) so the request that times out is sent only
    # after the pid file exists, then never answer `initialize`.
    first = json.loads(stdin.readline())
    send({"jsonrpc": "2.0", "id": first["id"],
          "error": {"code": -32601, "message": "Method not found"}})
    while True:
        time.sleep(1)

# The requests the client cancelled (`notifications/cancelled`), those of them the server had not
# read yet when the cancellation came, the ids of the "hold" calls and every request id read.
cancelled, early, held_ids, seen_ids = [], [], [], []
texts = []  # the start of every call's "text" argument, in the order read
seen_first = False
HERE = os.path.dirname(os.path.abspath(__file__))
HOLDING, RELEASE = os.path.join(HERE, "holding"), os.path.join(HERE, "release")
RECEIVING = os.path.join(HERE, "receiving")


def watch():
    # Says that the next message has begun to arrive, without reading it.
    stdin.peek(1)
    open(RECEIVING, "w").close()


def hold(watching=False):
    # Says that it holds, then reads and answers nothing until the test releases it.
    open(HOLDING, "w").close()
    if watching:
        watch()
    deadline = time.time() + 60
    while not os.path.exists(RELEASE) and time.time() < deadline:
        time.sleep(0.02)


while True:
    line = stdin.readline()
    if not line:
        break
    message = json.loads(line)
    if mode == "initialize_first" and not seen_first and message.get("method") != "initialize":
        # As a strict 2025 server: anything but `initialize` first ends it.
        sys.stderr.write("expected initialize first\n")
        sys.stderr.flush()
        os._exit(1)
    if mode == "initialize_first_says_so" and not seen_first and message.get("method") != "initialize":
        # The same, with an error answer first; it is gone only after the client's next message.
        send({"jsonrpc": "2.0", "id": message.get("id"),
              "error": {"code": -32600, "message": "expected initialize first"}})
        sys.stdin.buffer.readline()
        os._exit(1)
    seen_first = True
    if message.get("method") == "notifications/cancelled":
        cancelled.append(message["params"]["requestId"])
        if message["params"]["requestId"] not in seen_ids:
            early.append(message["params"]["requestId"])
        continue
    if mode == "stop_reading" and message.get("method") == "notifications/initialized":
        watch()
        while True:
            time.sleep(1)
    if "id" not in message or "method" not in message:
        continue
    method, request_id = message["method"], message["id"]
    seen_ids.append(request_id)
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": message["params"].get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"},
        }})
        continue
    if method == "tools/list" and mode == "many_tools":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "tools": [{"name": f"t{n}", "inputSchema": {"type": "object"}} for n in range(10001)]}})
        continue
    if method != "tools/call":
        send({"jsonrpc": "2.0", "id": request_id,
              "error": {"code": -32601, "message": "Method not found"}})
        continue
    text = "ok"
    argument = message["params"]["arguments"].get("text")
    texts.append(str(argument)[:32])
    if argument == "texts?":
        send({"jsonrpc": "2.0", "id": request_id, "result": {"content": [
            {"type": "text", "text": json.dumps({"texts": texts, "cancelled": len(cancelled)})}]}})
        continue
    if argument in ("hold", "hold_and_watch"):
        held_ids.append(request_id)
        hold(argument == "hold_and_watch")
    elif argument == "cancelled?":
        text = json.dumps({"cancelled": cancelled, "early": early, "held": held_ids})
    elif mode == "close_stdin" and argument == "close":
        # Closes its input for good, says so, and keeps running with its output open.
        os.close(0)
        send({"jsonrpc": "2.0", "id": request_id,
              "result": {"content": [{"type": "text", "text": "ok"}]}})
        while True:
            time.sleep(1)
    elif mode == "stderr_flood":
        sys.stderr.buffer.write(b"server log line that nobody reads\n" * 32000)
        sys.stderr.buffer.flush()
    elif mode == "bad_utf8":
        out.write(b"\xff\xfe\xfd this line is not UTF-8\n")
        out.write(b"{this line is not JSON\n")
        out.flush()
    elif mode == "server_request":
        # A ping that reuses the id of the pending call, then a request the client does not offer.
        send({"jsonrpc": "2.0", "id": request_id, "method": "ping"})
        send({"jsonrpc": "2.0", "id": "server-2", "method": "roots/list"})
        replies = {}
        for _ in range(2):
            reply = json.loads(stdin.readline())
            replies[str(reply["id"])] = reply
        ping = replies.get(str(request_id), {})
        other = replies.get("server-2", {})
        if ping.get("result") == {} and other.get("error", {}).get("code") == -32601:
            text = "pong-ok"
        else:
            text = "unexpected replies: " + json.dumps(replies)
    elif mode == "oversized" and argument == "big_from_the_server":
        # A notification and a request of the server's own over the line cap, then the reply.
        filler = b"x" * (17 * 1024 * 1024)
        out.write(b'{"jsonrpc": "2.0", "method": "notifications/message", "params": {"data": "'
                  + filler + b'"}}\n')
        out.write(b'{"jsonrpc": "2.0", "id": %d, "method": "sampling/createMessage", "params": "'
                  % request_id + filler + b'"}\n')
        out.flush()
        # Only the request is answered, and the server waits for that.
        reply = json.loads(stdin.readline())
        if reply.get("id") != request_id or reply.get("error", {}).get("code") != -32600:
            text = "unexpected reply: " + json.dumps(reply)
    elif mode == "oversized" and argument == "big_with_another":
        # Waits for the next request, so that both are pending, then answers this one over the
        # line cap and the other one normally.
        open(HOLDING, "w").close()
        other = json.loads(stdin.readline())
        out.write(b'{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "'
                  % request_id + b"x" * (17 * 1024 * 1024) + b'"}]}}\n')
        out.flush()
        send({"jsonrpc": "2.0", "id": other["id"],
              "result": {"content": [{"type": "text", "text": "ok"}]}})
        continue
    elif mode == "oversized" and argument == "big":
        # A reply longer than the client's 16 MiB line cap.
        out.write(b'{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "'
                  % request_id + b"x" * (17 * 1024 * 1024) + b'"}]}}\n')
        out.flush()
        continue
    elif argument == "long_result":
        # 3,000 numbered lines, an image and a second text.
        send({"jsonrpc": "2.0", "id": request_id, "result": {"content": [
            {"type": "text", "text": "\n".join("line %d" % n for n in range(1, 3001))},
            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
            {"type": "text", "text": "second"}]}})
        continue
    elif argument == "reply_not_json":
        out.write(b'{"jsonrpc": "2.0", "id": %d, "result": {"content": oops\n' % request_id)
        out.flush()
        continue
    elif argument == "log_request":
        # A server that logs what it reads on stdout, quoting the request, before it answers.
        out.write(b"received " + line)
        out.write(line.rstrip()[:-1] + b", ...\n")
        out.flush()
        text = "ran"
    elif argument == "many_requests":
        # Eight pings, whose long ids fill the pipe with replies while nothing is read.
        ids = ["%d%s" % (n, "x" * 200_000) for n in range(8)]
        for ping in ids:
            send({"jsonrpc": "2.0", "id": ping, "method": "ping"})
        time.sleep(0.5)
        replies = [json.loads(stdin.readline()) for _ in ids]
        refused = [reply["error"]["code"] for reply in replies if "error" in reply]
        text = "%s %s" % (sorted(reply["id"] for reply in replies) == ids, refused)
    elif argument == "reply_not_utf8":
        out.write(b'{"jsonrpc": "2.0", "id": %d, "result": "\xff\xfe"}\n' % request_id)
        out.flush()
        continue
    elif argument == "error_with_token":
        send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message":
              "the token %s was refused (level %s, region %s)" % (
                  os.environ["ISH_TEST_TOKEN"], os.environ["ISH_TEST_LEVEL"],
                  os.environ["ISH_TEST_REGION"])}})
        continue
    elif argument == "exit_with_token":
        sys.stderr.write("fatal: the token %s has expired\n" % os.environ["ISH_TEST_TOKEN"])
        sys.stderr.flush()
        os._exit(3)
    elif argument == "long_error_with_token":
        # The token lies across the end of the head an error keeps.
        send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message":
              "x" * 2990 + os.environ["ISH_TEST_TOKEN"] + "y" * 5000}})
        continue
    elif argument == "exit_with_token_across_the_tail":
        # The last 8,192 bytes of stderr start inside the token.
        sys.stderr.write(os.environ["ISH_TEST_TOKEN"] + " " + "B" * (8192 - 10) + "\n")
        sys.stderr.flush()
        os._exit(3)
    elif argument == "long_error":
        send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message":
              "first words " + "e" * 50000 + " last words"}})
        continue
    elif argument == "many_parts":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "content": [{"type": "text", "text": "a"}] * 12000}})
        continue
    elif argument == "carriage_returns":
        # 2,000 numbered records that end in a carriage return alone: 22,893 characters.
        text = "".join("record %d\r" % n for n in range(1, 2001))
    elif mode == "env":
        text = json.dumps(sorted(os.environ.keys()))
    elif mode == "exit":
        sys.stderr.write("fatal: boom-marker\n")
        sys.stderr.flush()
        os._exit(3)
    send({"jsonrpc": "2.0", "id": request_id,
          "result": {"content": [{"type": "text", "text": text}]}})
"#;

struct Server {
    _dir: tempfile::TempDir,
    python: Vec<String>,
    script: PathBuf,
    pid_file: PathBuf,
}

/// Writes the fake server, or returns `None` (after printing why) when no Python 3 is found outside
/// CI.
fn server() -> Option<Server> {
    let python = support::python_for("mcp_stdio_robustness")?;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake_mcp_server.py");
    std::fs::write(&script, SERVER).unwrap();
    let pid_file = dir.path().join("pids");
    Some(Server {
        _dir: dir,
        python,
        script,
        pid_file,
    })
}

impl Server {
    fn command(&self, mode: &str, record_pids: bool) -> Vec<String> {
        let mut command = self.python.clone();
        command.push(self.script.to_string_lossy().into_owned());
        command.push(mode.to_string());
        if record_pids {
            command.push(self.pid_file.to_string_lossy().into_owned());
        }
        command
    }

    async fn start(&self, mode: &str, timeout_secs: f64) -> Result<NativeMcpClient, String> {
        NativeMcpClient::start_stdio(self.command(mode, false), None, None, timeout_secs).await
    }

    /// Waits until the server says that it holds a call: from then on it reads nothing, until
    /// [`Server::release`].
    async fn holding(&self) {
        let marker = self.script.with_file_name("holding");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "the server never held a call");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the server says that the next message has begun to arrive.
    async fn receiving(&self) {
        let marker = self.script.with_file_name("receiving");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "no message began to arrive");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Lets the server go on after a call it holds.
    fn release(&self) {
        std::fs::write(self.script.with_file_name("release"), "").unwrap();
    }

    /// The server and the child it started, identified when the pid file appears.
    async fn pids(&self) -> [Proc; 2] {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(text) = std::fs::read_to_string(&self.pid_file) {
                let mut parts = text
                    .split_whitespace()
                    .map(|p| Proc::new(p.parse().unwrap()));
                return [parts.next().unwrap(), parts.next().unwrap()];
            }
            assert!(Instant::now() < deadline, "the server never wrote its pids");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A process identified by pid and start time, so a reused pid or a zombie is not taken for it.
#[derive(Clone, Copy, Debug)]
struct Proc {
    pid: u32,
    start: Option<u64>,
}

impl Proc {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            start: procid::start_time(pid),
        }
    }

    /// Running (not exited, not a zombie) and still the same process.
    fn alive(&self) -> bool {
        self.start.is_some() && procid::start_time(self.pid) == self.start
    }

    /// Ends a process a failed check left behind, so a failing run leaks nothing.
    fn kill(&self) {
        if let Some(start) = self.start {
            #[cfg(unix)]
            procid::signal_if_same(self.pid, start, libc::SIGKILL);
            #[cfg(windows)]
            procid::terminate_if_same(self.pid, start);
        }
    }
}

async fn assert_gone(procs: &[Proc]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while procs.iter().any(Proc::alive) {
        if Instant::now() >= deadline {
            let left: Vec<_> = procs.iter().filter(|p| p.alive()).collect();
            for proc in &left {
                proc.kill();
            }
            panic!("processes still running: {left:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn assert_running(procs: &[Proc]) {
    for proc in procs {
        assert!(proc.alive(), "process {} is not running", proc.pid);
    }
}

async fn call(client: &NativeMcpClient, text: &str) -> Result<String, String> {
    client.call_tool("echo", &json!({ "text": text })).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_floods_stderr_keeps_answering() {
    let Some(server) = server() else { return };
    let client = server.start("stderr_flood", 15.0).await.unwrap();
    // Each call makes the server write about 1 MB to stderr before it answers.
    for _ in 0..3 {
        assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    }
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_never_finishes_initialize_is_ended_with_its_children() {
    let Some(server) = server() else { return };
    // The server answers the first request only after its pid file exists, so the request that
    // times out (and leads to the kill) starts after the pids are recorded; the timeout leaves
    // start-up slack even when that first answer is late.
    let start = tokio::spawn(NativeMcpClient::start_stdio(
        server.command("hang", true),
        None,
        None,
        3.0,
    ));
    let procs = server.pids().await;
    assert_running(&procs);
    let error = start.await.unwrap().err().expect("initialize should fail");
    assert!(error.contains("timed out"), "{error}");
    assert_gone(&procs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_ends_the_server_and_its_children() {
    let Some(server) = server() else { return };
    let client = NativeMcpClient::start_stdio(server.command("plain", true), None, None, 15.0)
        .await
        .unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    let procs = server.pids().await;
    assert_running(&procs);
    client.close().await;
    assert_gone(&procs).await;
    let error = call(&client, "again").await.unwrap_err();
    assert!(error.contains("closed"), "{error}");
}

/// The server exits as soon as its input closes, leaving a child that needs a moment to stop
/// after SIGTERM: closing gives that child the grace period too instead of killing it at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn close_gives_the_servers_children_the_grace_period_after_the_server_exits() {
    let Some(server) = server() else { return };
    let client =
        NativeMcpClient::start_stdio(server.command("graceful_child", true), None, None, 15.0)
            .await
            .unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    let procs = server.pids().await;
    let ready = PathBuf::from(format!("{}.ready", server.pid_file.display()));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        if Instant::now() >= deadline {
            procs.iter().for_each(Proc::kill);
            panic!("the child never installed its SIGTERM handler");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_running(&procs);
    client.close().await;
    assert_gone(&procs).await;
    let finished = PathBuf::from(format!("{}.term", server.pid_file.display()));
    assert_eq!(
        std::fs::read_to_string(&finished).ok().as_deref(),
        Some("finished"),
        "the server's child was killed before it could finish stopping"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_client_ends_the_server_and_its_children() {
    let Some(server) = server() else { return };
    let client = NativeMcpClient::start_stdio(server.command("plain", true), None, None, 15.0)
        .await
        .unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    let procs = server.pids().await;
    assert_running(&procs);
    drop(client);
    assert_gone(&procs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_that_is_not_utf8_is_skipped_and_the_client_stays_usable() {
    let Some(server) = server() else { return };
    let client = server.start("bad_utf8", 15.0).await.unwrap();
    for _ in 0..3 {
        assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    }
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_requests_are_answered_and_never_taken_as_replies() {
    let Some(server) = server() else { return };
    let client = server.start("server_request", 15.0).await.unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "pong-ok");
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_reading_fails_a_large_request_after_the_timeout() {
    let Some(server) = server() else { return };
    // The server stops reading once initialized; the 3 s timeout leaves start-up slack.
    let client = server.start("stop_reading", 3.0).await.unwrap();
    let large = "x".repeat(4 * 1024 * 1024);
    let started = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(20), call(&client, &large)).await;
    let error = outcome
        .expect("the request hung instead of timing out")
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10), "{error}");
    assert!(error.contains("stopped reading"), "{error}");
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_exits_fails_calls_at_once_with_its_stderr() {
    let Some(server) = server() else { return };
    let client = server.start("exit", 30.0).await.unwrap();
    let started = Instant::now();
    let error = call(&client, "die").await.unwrap_err();
    assert_eq!(error.matches("boom-marker").count(), 1, "{error}");
    let again = Instant::now();
    let error = call(&client, "again").await.unwrap_err();
    assert_eq!(error.matches("boom-marker").count(), 1, "{error}");
    assert!(again.elapsed() < Duration::from_secs(2), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10), "{error}");
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_exits_at_start_reports_its_stderr_once() {
    let Some(server) = server() else { return };
    let error = server
        .start("exit_at_start", 30.0)
        .await
        .err()
        .expect("start should fail");
    assert_eq!(error.matches("start-marker").count(), 1, "{error}");
    assert_eq!(error.matches("server stderr").count(), 1, "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_over_the_line_cap_fails_its_request_clearly() {
    let Some(server) = server() else { return };
    let client = server.start("oversized", 30.0).await.unwrap();
    let started = Instant::now();
    let error = call(&client, "big").await.unwrap_err();
    assert!(error.contains("larger than"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20), "{error}");
    // The client stays usable.
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

/// Linux only: a server started by a host that is then killed with SIGKILL (no chance to close
/// it) dies too. The test runs itself again as that host; the server ignores the end of its input,
/// so only the death signal can end it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn on_linux_a_server_dies_with_a_host_killed_by_sigkill() {
    const HOST_COMMAND: &str = "ISH_MCP_TEST_HOST_COMMAND";
    if let Ok(command) = std::env::var(HOST_COMMAND) {
        let command: Vec<String> = serde_json::from_str(&command).unwrap();
        let _client = NativeMcpClient::start_stdio(command, None, None, 15.0)
            .await
            .unwrap();
        // Bounded, in case the test that started this host failed before killing it.
        tokio::time::sleep(Duration::from_secs(60)).await;
        return;
    }
    let Some(server) = server() else { return };
    let command = serde_json::to_string(&server.command("stop_reading", true)).unwrap();
    /// The host and the server's own child (which the death signal does not cover): killed and
    /// reaped when the test returns or fails, so a failed run leaves nothing running.
    struct Cleanup {
        host: std::process::Child,
        child: Option<Proc>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.host.kill();
            let _ = self.host.wait();
            if let Some(child) = self.child {
                child.kill();
            }
        }
    }
    let mut cleanup = Cleanup {
        host: std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "on_linux_a_server_dies_with_a_host_killed_by_sigkill",
                "--nocapture",
            ])
            .env(HOST_COMMAND, command)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
        child: None,
    };
    let [server_proc, child_proc] = server.pids().await;
    cleanup.child = Some(child_proc);
    assert_running(&[server_proc]);
    cleanup.host.kill().unwrap();
    cleanup.host.wait().unwrap();
    assert_gone(&[server_proc]).await;
}

/// A server named by a bare command found on the child's PATH through a launcher script, as
/// `npx some-server` and `uvx some-server` are: on Windows a `.cmd` shim (which the standard
/// library does not find by bare name), elsewhere an executable shell script. It starts, and its
/// environment has what node and Python tools need (Windows: the profile and system folders;
/// Unix: HOME) plus the spec's own variables.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_started_through_a_launcher_script_on_path_starts_with_a_usable_environment() {
    let Some(server) = server() else { return };
    let shims = tempfile::tempdir().unwrap();
    let words: Vec<String> = server.command("env", false);
    #[cfg(windows)]
    {
        let line: Vec<String> = words.iter().map(|word| format!("\"{word}\"")).collect();
        std::fs::write(
            shims.path().join("fake-mcp-server.cmd"),
            format!("@echo off\r\n{} %*\r\n", line.join(" ")),
        )
        .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let line: Vec<String> = words.iter().map(|word| format!("'{word}'")).collect();
        let shim = shims.path().join("fake-mcp-server");
        std::fs::write(
            &shim,
            format!("#!/bin/sh\nexec {} \"$@\"\n", line.join(" ")),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths(std::iter::once(shims.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap()
    .into_string()
    .unwrap();
    let env = std::collections::HashMap::from([
        ("PATH".to_string(), path),
        (
            "ISH_TEST_SPEC_VARIABLE".to_string(),
            "from-spec".to_string(),
        ),
    ]);
    let client =
        NativeMcpClient::start_stdio(vec!["fake-mcp-server".to_string()], None, Some(env), 30.0)
            .await
            .unwrap_or_else(|error| panic!("the server did not start: {error}"));
    let names: Vec<String> = serde_json::from_str(&call(&client, "env").await.unwrap()).unwrap();
    client.close().await;
    let has = |wanted: &str| names.iter().any(|name| name.eq_ignore_ascii_case(wanted));
    let needed: &[&str] = if cfg!(windows) {
        &[
            "PATH",
            "PATHEXT",
            "SystemRoot",
            "TEMP",
            "APPDATA",
            "LOCALAPPDATA",
            "USERPROFILE",
            "ISH_TEST_SPEC_VARIABLE",
        ]
    } else {
        &["PATH", "HOME", "ISH_TEST_SPEC_VARIABLE"]
    };
    for wanted in needed {
        assert!(has(wanted), "{wanted} missing from {names:?}");
    }
}

/// What the server saw of cancellations: the request ids it was told to cancel, those of them it
/// had not read yet when the cancellation came, and the ids of the calls it held.
#[derive(Debug)]
struct Cancellations {
    cancelled: Vec<u64>,
    early: Vec<u64>,
    held: Vec<u64>,
}

/// Asks the server (which must be reading again) until it has seen a cancellation.
async fn cancellations(client: &NativeMcpClient) -> Cancellations {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = call(client, "cancelled?").await.unwrap();
        let seen: serde_json::Value = serde_json::from_str(&text).unwrap();
        let ids = |key: &str| -> Vec<u64> {
            seen[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_u64().unwrap())
                .collect()
        };
        let seen = Cancellations {
            cancelled: ids("cancelled"),
            early: ids("early"),
            held: ids("held"),
        };
        if !seen.cancelled.is_empty() {
            return seen;
        }
        assert!(Instant::now() < deadline, "no cancellation came: {seen:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A call whose run is cancelled while its message is only partly written (the server is busy
/// and reads nothing) still reaches the server whole: the next call is not glued to a fragment,
/// and the server, which fails on a line that is not JSON, keeps answering.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_dropped_in_the_middle_of_its_message_does_not_break_the_next_one() {
    let Some(server) = server() else { return };
    let client = Arc::new(server.start("plain", 30.0).await.unwrap());
    let held = tokio::spawn({
        let client = client.clone();
        async move { call(&client, "hold").await }
    });
    server.holding().await;
    // Far more than any pipe buffer, and the server reads nothing: the write is still going
    // when the call is dropped.
    let large = "x".repeat(4 * 1024 * 1024);
    let dropped = tokio::time::timeout(Duration::from_millis(300), call(&client, &large)).await;
    assert!(
        dropped.is_err(),
        "the large call was expected to be dropped"
    );
    server.release();
    assert_eq!(held.await.unwrap().unwrap(), "ok");
    assert_eq!(call(&client, "after").await.unwrap(), "ok");
    client.close().await;
}

/// A call that times out is cancelled on the server with its request id.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_times_out_is_cancelled_on_the_server() {
    let Some(server) = server() else { return };
    // Only a tool call has the short limit: starting the server keeps its slack.
    let timeouts = McpTimeouts {
        request: Duration::from_secs(30),
        tool_call: Duration::from_secs(2),
    };
    let client = NativeMcpClient::start_stdio_with_client_info(
        server.command("plain", false),
        None,
        None,
        timeouts,
        None,
        None,
    )
    .await
    .unwrap();
    let error = call(&client, "hold").await.unwrap_err();
    assert!(error.contains("timed out after 2s"), "{error}");
    server.release();
    let seen = cancellations(&client).await;
    assert_eq!(seen.held.len(), 1, "{seen:?}");
    assert_eq!(seen.cancelled, seen.held, "{seen:?}");
    assert!(seen.early.is_empty(), "{seen:?}");
    client.close().await;
}

/// A call whose run is cancelled (its future dropped) is cancelled on the server too.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_is_cancelled_on_the_server() {
    let Some(server) = server() else { return };
    let client = Arc::new(server.start("plain", 30.0).await.unwrap());
    let held = tokio::spawn({
        let client = client.clone();
        async move { call(&client, "hold").await }
    });
    server.holding().await;
    held.abort();
    assert!(held.await.unwrap_err().is_cancelled());
    server.release();
    let seen = cancellations(&client).await;
    assert_eq!(seen.held.len(), 1, "{seen:?}");
    assert_eq!(seen.cancelled, seen.held, "{seen:?}");
    assert!(seen.early.is_empty(), "{seen:?}");
    client.close().await;
}

/// A call dropped the moment it was made (its run was cancelled just then), before its message
/// was started, is not sent, and nothing is cancelled. One worker thread, and the call made and
/// dropped inside a task, so the task that writes the message has not run yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_call_dropped_at_once_is_not_sent() {
    use std::future::Future;
    let Some(server) = server() else { return };
    let client = Arc::new(server.start("plain", 30.0).await.unwrap());
    tokio::spawn({
        let client = client.clone();
        async move {
            let mut made = std::pin::pin!(call(&client, "hi"));
            std::future::poll_fn(|context| {
                assert!(made.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
    })
    .await
    .unwrap();
    let seen: serde_json::Value =
        serde_json::from_str(&call(&client, "texts?").await.unwrap()).unwrap();
    assert_eq!(seen, json!({"texts": ["texts?"], "cancelled": 0}));
    client.close().await;
}

/// A server that ends on any first message but `initialize` (as the 2025 protocol lets it) is
/// started again and opened with `initialize`, and works.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_accepts_only_initialize_first_starts() {
    let Some(server) = server() else { return };
    let client = server.start("initialize_first", 30.0).await.unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

/// The same for a server that first answers the other message with an error and is gone only
/// when the client's `initialize` has been written: it is started again all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_the_first_message_and_then_exits_starts() {
    let Some(server) = server() else { return };
    let client = server
        .start("initialize_first_says_so", 30.0)
        .await
        .unwrap();
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

/// A reply over the line cap fails only the request it answers (its id is read from the start of
/// the line); a request waiting at the same time gets its own answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_over_the_line_cap_fails_only_its_own_request() {
    let Some(server) = server() else { return };
    let client = server.start("oversized", 30.0).await.unwrap();
    let (big, other) = tokio::join!(call(&client, "big_with_another"), async {
        // Sent once the server has read the first call and waits for this one.
        server.holding().await;
        call(&client, "hi").await
    });
    let error = big.unwrap_err();
    assert!(error.contains("larger than"), "{error}");
    assert_eq!(other.unwrap(), "ok");
    client.close().await;
}

/// When the server stops reading (its input closed) while it keeps running, the failed write is
/// the reason every later call gives, not "MCP client is closed".
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_is_the_reason_later_calls_give() {
    let Some(server) = server() else { return };
    let client = server.start("close_stdin", 30.0).await.unwrap();
    // The server answers this call after it has closed its input.
    assert_eq!(call(&client, "close").await.unwrap(), "ok");
    let first = call(&client, "one").await.unwrap_err();
    assert!(first.contains("Failed to write"), "{first}");
    let later = call(&client, "two").await.unwrap_err();
    assert!(later.contains("Failed to write"), "{later}");
    assert!(!later.contains("MCP client is closed"), "{later}");
    client.close().await;
}

/// A listing of more tools than a client takes fails clearly instead of being held whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_of_too_many_tools_is_refused() {
    let Some(server) = server() else { return };
    let client = server.start("many_tools", 30.0).await.unwrap();
    let error = client.list_tools().await.unwrap_err();
    assert!(error.contains("more than 10000"), "{error}");
    client.close().await;
}

/// A result with more text than the output cap reaches a model cut as the sandbox tools cut
/// theirs, with its whole text stored in a private folder of the client that only this client's
/// reader pages through; the folder goes with the client. A host that calls the tool itself gets
/// the whole result.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_result_is_cut_for_a_model_and_its_whole_text_stays_readable() {
    use ish_data_plane::types::MessagePart;
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let other = server.start("plain", 30.0).await.unwrap();
    let arguments = json!({"text": "long_result"});
    let lines: Vec<String> = (1..=3000).map(|n| format!("line {n}")).collect();
    let whole = format!("{}\nsecond", lines.join("\n"));
    let image = MessagePart::image("image/png", "iVBORw0KGgo=");

    let direct = client.call_tool_output("echo", &arguments).await.unwrap();
    assert_eq!(
        direct.parts,
        [
            MessagePart::text(lines.join("\n")),
            image.clone(),
            MessagePart::text("second")
        ]
    );
    assert_eq!(client.stored_output_folder(), None);

    // A short result is not touched and nothing is stored.
    let short = client
        .call_tool_for_model("echo", &json!({"text": "hi"}), "read_mcp_output")
        .await
        .unwrap();
    assert_eq!(short.parts, [MessagePart::text("ok")]);
    assert!(short.stored.is_none());
    assert_eq!(client.stored_output_folder(), None);

    let cut = client
        .call_tool_for_model("../a tool", &arguments, "read_mcp_output")
        .await
        .unwrap();
    let stored = cut.stored.clone().expect("the whole text is stored");
    let path = stored.raw_output_path.clone();
    let folder = client
        .stored_output_folder()
        .expect("a folder of stored results");
    assert_eq!(path.parent(), Some(folder.as_path()));
    let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(file_name.starts_with("mcp-atool-"), "{file_name}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);
    let total = whole.chars().count();
    let expected = format!(
        "{}\n[… {} characters omitted; full output: {} — use read_mcp_output with offset to see more]\n{}",
        &whole[..4_000],
        total - 12_000,
        path.display(),
        &whole[total - 8_000..]
    );
    assert_eq!(cut.parts, [MessagePart::text(expected), image]);
    assert!(stored.truncated);
    assert_eq!(stored.omitted_chars, total - 12_000);
    assert_eq!(stored.raw_bytes, whole.len() as u64);

    // The reader pages through the stored text; nothing else can be read with it, and another
    // client's reader does not read this client's results.
    let page = client
        .read_stored_output(json!({"path": path, "offset": 1500, "limit": 2}))
        .await
        .unwrap();
    assert!(
        page.contains("line 1500") && page.contains("line 1501"),
        "{page}"
    );
    assert!(
        !page.contains("line 1502") && !page.contains("line 1499"),
        "{page}"
    );
    let refused = client
        .read_stored_output(json!({"path": server.script}))
        .await
        .unwrap_err();
    assert!(refused.contains("Access denied"), "{refused}");
    let refused = other
        .read_stored_output(json!({"path": path}))
        .await
        .unwrap_err();
    assert!(
        refused.contains("is not a stored MCP tool result"),
        "{refused}"
    );

    other.close().await;
    client.close().await;
    drop(client);
    assert!(!folder.exists(), "{} is left behind", folder.display());
}

/// A carriage return in a result is a character like any other: a long result whose lines end
/// in one alone is cut with the marker and stored whole, byte for byte. (Read as a shell's
/// output, where a carriage return starts the line over, it would shrink to its last record and
/// reach the model without a marker and with nothing stored.)
#[tokio::test(flavor = "multi_thread")]
async fn a_long_result_with_carriage_returns_is_cut_and_stored_as_it_is() {
    use ish_data_plane::types::MessagePart;
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let whole: String = (1..=2000).map(|n| format!("record {n}\r")).collect();
    let total = whole.chars().count();
    assert_eq!(total, 22_893);

    let cut = client
        .call_tool_for_model(
            "echo",
            &json!({"text": "carriage_returns"}),
            "read_mcp_output",
        )
        .await
        .unwrap();
    let stored = cut.stored.clone().expect("the whole text is stored");
    assert_eq!(
        std::fs::read_to_string(&stored.raw_output_path).unwrap(),
        whole
    );
    assert_eq!(stored.raw_bytes, whole.len() as u64);
    assert_eq!(stored.omitted_chars, total - 12_000);
    let expected = format!(
        "{}\n[… {} characters omitted; full output: {} — use read_mcp_output with offset to see more]\n{}",
        &whole[..4_000],
        total - 12_000,
        stored.raw_output_path.display(),
        &whole[total - 8_000..]
    );
    assert_eq!(cut.parts, [MessagePart::text(expected)]);
    // every record is in the stored text the reader gives
    let page = client
        .read_stored_output(json!({"path": stored.raw_output_path}))
        .await
        .unwrap();
    assert!(
        page.contains("record 1\r") && page.contains("record 1000\r"),
        "{}",
        &page[..200.min(page.len())]
    );
    client.close().await;
}

/// A reply that cannot be read (not JSON, or not UTF-8) fails its request at once with the
/// reason, where the request would otherwise wait out its time limit and say only that it timed
/// out. The connection stays usable.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_cannot_be_read_fails_its_request_at_once_with_the_reason() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 120.0).await.unwrap();
    let started = Instant::now();
    assert_eq!(
        call(&client, "reply_not_json").await.unwrap_err(),
        "MCP server sent a reply that is not valid JSON; it was discarded"
    );
    assert_eq!(
        call(&client, "reply_not_utf8").await.unwrap_err(),
        "MCP server sent a reply that is not valid UTF-8; it was discarded"
    );
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(call(&client, "hi").await.unwrap(), "ok");
    client.close().await;
}

const TOKEN: &str = "tok-4f9a61c07d2e";

fn env_with_token() -> Option<std::collections::HashMap<String, String>> {
    Some(
        [
            ("ISH_TEST_TOKEN", TOKEN),
            ("ISH_TEST_LEVEL", "debug"),
            ("ISH_TEST_REGION", "eu-north-1"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into(),
    )
}

/// No error of the client repeats a value of the environment variables the server was given: a
/// server may say its token in an error it answers and in what it writes to stderr, and both
/// are in errors a host logs and a session stores. The name stands in the value's place; a
/// value of fewer than eight characters (a switch, a level) is left.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_does_not_repeat_a_value_of_the_servers_environment_variables() {
    let Some(server) = server() else { return };
    let start = |mode: &str| {
        NativeMcpClient::start_stdio(server.command(mode, false), None, env_with_token(), 30.0)
    };
    let client = start("plain").await.unwrap();
    assert_eq!(
        call(&client, "error_with_token").await.unwrap_err(),
        "the token [value of ISH_TEST_TOKEN] was refused (level debug, region [value of \
         ISH_TEST_REGION])"
    );
    let exited = call(&client, "exit_with_token").await.unwrap_err();
    assert!(
        exited.ends_with("fatal: the token [value of ISH_TEST_TOKEN] has expired"),
        "{exited}"
    );
    assert!(!exited.contains(TOKEN), "{exited}");
    client.close().await;

    let failed = start("exit_at_start_with_token").await.err().unwrap();
    assert!(
        failed.ends_with("fatal: the token [value of ISH_TEST_TOKEN] has expired"),
        "{failed}"
    );
    assert!(!failed.contains(TOKEN), "{failed}");
}

/// A server's error message of any length reaches a model as at most 4,000 characters of it
/// and a marker that says how many are left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_error_of_a_server_is_cut_with_a_marker() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let error = call(&client, "long_error").await.unwrap_err();
    assert_eq!(
        error,
        format!(
            "first words {}\n[... 46023 characters of the MCP server's message left out \
             ...]\n{} last words",
            "e".repeat(2988),
            "e".repeat(989)
        )
    );
    client.close().await;
}

/// A call dropped before any byte of it was written (another call's message is still going into
/// the pipe) is not sent afterwards: the server never sees it, and no cancellation for it either.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_dropped_before_its_message_is_started_is_never_sent() {
    let Some(server) = server() else { return };
    let client = Arc::new(server.start("plain", 60.0).await.unwrap());
    let holder = client.clone();
    let held = tokio::spawn(async move { call(&holder, "hold_and_watch").await });
    server.holding().await;
    // more than a pipe holds, to a server that reads nothing: this write waits, with the lock
    let big = client.clone();
    let writing = tokio::spawn(async move { call(&big, &"x".repeat(4 * 1024 * 1024)).await });
    server.receiving().await;
    let dropped = tokio::time::timeout(Duration::from_millis(500), call(&client, "dropped")).await;
    assert!(dropped.is_err(), "{dropped:?}");
    server.release();
    assert_eq!(held.await.unwrap().unwrap(), "ok");
    assert_eq!(writing.await.unwrap().unwrap(), "ok");
    let seen: serde_json::Value =
        serde_json::from_str(&call(&client, "texts?").await.unwrap()).unwrap();
    assert_eq!(
        seen,
        json!({"texts": ["hold_and_watch", "x".repeat(32), "texts?"], "cancelled": 0})
    );
    client.close().await;
}

/// A call whose message could not be written in time closes the connection while it still holds
/// the pipe, so a message waiting behind it is not appended to the half-written one: it fails
/// with the same reason, at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_waiting_behind_a_write_that_timed_out_is_not_written_after_it() {
    let Some(server) = server() else { return };
    let timeouts = McpTimeouts {
        request: Duration::from_secs(90),
        tool_call: Duration::from_secs(3),
    };
    let client = Arc::new(
        NativeMcpClient::start_stdio_with_client_info(
            server.command("stop_reading", false),
            None,
            None,
            timeouts,
            None,
            None,
        )
        .await
        .unwrap(),
    );
    let big = client.clone();
    let writing = tokio::spawn(async move { call(&big, &"x".repeat(4 * 1024 * 1024)).await });
    server.receiving().await;
    let started = Instant::now();
    let waiting = client.list_tools().await.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(45), "{waiting}");
    assert!(waiting.contains("stopped reading its input"), "{waiting}");
    assert!(writing.await.unwrap().is_err());
    client.close().await;
}

/// The cap is about the text a model gets, the newlines that join its parts included: 12,000
/// one-character parts are 23,999 characters, and are cut.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_of_many_short_text_parts_is_cut_by_its_joined_length() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let output = client
        .call_tool_for_model("echo", &json!({"text": "many_parts"}), "read_mcp_output")
        .await
        .unwrap();
    assert_eq!(output.parts.len(), 1, "{}", output.parts.len());
    let stored = output.stored.as_ref().expect("the result is stored");
    assert_eq!(stored.raw_bytes, 23_999);
    assert_eq!(stored.omitted_chars, 11_999);
    client.close().await;
}

/// The marker of a cut result names the one tool that can read the stored text: a run with MCP
/// tools need not have a shell, and a sandbox's shell need not reach the file.
#[tokio::test(flavor = "multi_thread")]
async fn the_marker_of_a_cut_result_names_the_reader_alone() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let output = client
        .call_tool_for_model(
            "echo",
            &json!({"text": "carriage_returns"}),
            "read_mcp_output",
        )
        .await
        .unwrap();
    let path = &output.stored.as_ref().unwrap().raw_output_path;
    let text = output.text();
    let marker = format!(
        "\n[\u{2026} 10893 characters omitted; full output: {} \u{2014} use read_mcp_output with \
         offset to see more]\n",
        path.display()
    );
    assert!(text.contains(&marker), "{}", &text[3900..4300]);
    client.close().await;
}

/// A server that sends more requests at once than are answered beside each other gets an answer to each: an error to
/// those past the fourth.
#[tokio::test(flavor = "multi_thread")]
async fn each_of_many_requests_of_the_server_at_once_is_answered() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    assert_eq!(
        call(&client, "many_requests").await.unwrap(),
        "True [-32000, -32000, -32000, -32000]"
    );
    client.close().await;
}

/// A line a server logs on stdout that quotes a request names that request's id, and is not its
/// reply: the request waits for the reply, which follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_logged_line_that_quotes_a_request_is_not_taken_for_its_reply() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    assert_eq!(call(&client, "log_request").await.unwrap(), "ran");
    client.close().await;
}

/// A value is taken out before an error is cut, so that a cut through it leaves no part of it,
/// and a stderr tail that starts inside a value does not keep the value's end.
#[tokio::test(flavor = "multi_thread")]
async fn no_part_of_a_value_is_left_by_cutting_an_error_or_the_stderr_tail() {
    let Some(server) = server() else { return };
    let start = || {
        NativeMcpClient::start_stdio(server.command("plain", false), None, env_with_token(), 30.0)
    };
    let client = start().await.unwrap();
    let long = call(&client, "long_error_with_token").await.unwrap_err();
    assert!(!long.contains("tok-4f9a"), "{}", &long[2900..3100]);
    let exited = call(&client, "exit_with_token_across_the_tail")
        .await
        .unwrap_err();
    assert!(
        !exited.contains("07d2e"),
        "{}",
        &exited[..200.min(exited.len())]
    );
    client.close().await;
}

/// A value that also occurs in the label that stands for another is not replaced inside it.
#[tokio::test(flavor = "multi_thread")]
async fn a_label_that_stands_for_a_value_is_not_itself_replaced() {
    let Some(server) = server() else { return };
    let mut env = env_with_token().unwrap();
    env.insert("ISH_TEST_WORDS".to_string(), "value of".to_string());
    let client =
        NativeMcpClient::start_stdio(server.command("plain", false), None, Some(env), 30.0)
            .await
            .unwrap();
    let error = call(&client, "error_with_token").await.unwrap_err();
    assert!(
        error.starts_with("the token [value of ISH_TEST_TOKEN] was refused"),
        "{error}"
    );
    client.close().await;
}

/// A store of cut results keeps at most its limit: the oldest go to make room, the newest
/// stays. Clients that share a store read each other's results, also after the one that stored
/// them is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_store_of_results_is_bounded_and_outlives_its_first_client() {
    let Some(server) = server() else { return };
    // room for two of the 22,893-byte results
    let store = Arc::new(McpOutputStore::with_limit(50_000));
    let first = server.start("plain", 30.0).await.unwrap();
    first.share_output_store(store.clone());
    let mut paths = Vec::new();
    for _ in 0..3 {
        let output = first
            .call_tool_for_model(
                "echo",
                &json!({"text": "carriage_returns"}),
                "read_mcp_output",
            )
            .await
            .unwrap();
        paths.push(output.stored.unwrap().raw_output_path);
    }
    let kept: Vec<bool> = paths.iter().map(|path| path.exists()).collect();
    assert_eq!(kept, [false, true, true]);
    first.close().await;
    drop(first);

    let second = server.start("plain", 30.0).await.unwrap();
    second.share_output_store(store.clone());
    let page = second
        .read_stored_output(json!({"path": paths[2]}))
        .await
        .unwrap();
    assert!(page.contains("record 2000"), "{}", &page[..200]);
    let gone = second
        .read_stored_output(json!({"path": paths[0]}))
        .await
        .unwrap_err();
    assert!(gone.contains("call the tool again"), "{gone}");
    second.close().await;
    drop(second);
    drop(store);
    assert!(!paths[2].exists(), "{} is left behind", paths[2].display());
}

/// A process that dies leaves its folder of stored results behind. The next one that stores a
/// result removes it: a folder is left alone while its owner holds the lock on its marker, and
/// a folder without the marker is not one of these.
#[tokio::test(flavor = "multi_thread")]
async fn the_stored_results_of_a_process_that_is_gone_are_removed() {
    let Some(server) = server() else { return };
    let store_one = |client: NativeMcpClient| async move {
        let output = client
            .call_tool_for_model(
                "echo",
                &json!({"text": "carriage_returns"}),
                "read_mcp_output",
            )
            .await
            .unwrap();
        (client, output.stored.unwrap().raw_output_path)
    };
    let (alive, kept) = store_one(server.start("plain", 30.0).await.unwrap()).await;
    let root = kept.parent().unwrap().parent().unwrap().to_path_buf();
    let dead = tempfile::tempdir_in(&root).unwrap().keep();
    std::fs::write(dead.join(".mcp-owner"), "").unwrap();
    std::fs::write(dead.join("mcp-echo.out"), "left behind").unwrap();
    let other = tempfile::tempdir_in(&root).unwrap();
    std::fs::write(other.path().join("job.log"), "not an MCP folder").unwrap();

    let (next, _) = store_one(server.start("plain", 30.0).await.unwrap()).await;
    assert!(!dead.exists(), "{} is left", dead.display());
    assert!(kept.exists(), "a live owner's results were removed");
    assert!(other.path().join("job.log").exists());
    alive.close().await;
    next.close().await;
}

/// Asking where a client's stored results are makes no folder for them.
#[tokio::test(flavor = "multi_thread")]
async fn asking_for_the_folder_of_stored_results_does_not_make_it() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    client.share_output_store(Arc::new(McpOutputStore::default()));
    assert_eq!(client.stored_output_folder(), None);
    let refused = client
        .read_stored_output(json!({"path": "/nowhere"}))
        .await
        .unwrap_err();
    assert!(refused.contains("call the tool again"), "{refused}");
    assert_eq!(client.stored_output_folder(), None);
    client.close().await;
}

/// With the disk nearly full the result is cut as ever, nothing is stored, and the text says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_is_cut_without_a_stored_copy_when_the_disk_is_nearly_full() {
    let Some(server) = server() else { return };
    let client = server.start("plain", 30.0).await.unwrap();
    let full = McpOutputStore::default().with_min_free(u64::MAX);
    client.share_output_store(Arc::new(full));
    let output = client
        .call_tool_for_model(
            "echo",
            &json!({"text": "carriage_returns"}),
            "read_mcp_output",
        )
        .await
        .unwrap();
    assert!(output.stored.is_none());
    let text = output.text();
    assert!(text
        .contains("characters omitted; the full output was not stored: the disk is nearly full"));
    assert!(!text.contains("read_mcp_output"), "{text}");
    assert!(text.chars().count() < 12_200);
    let folder = client.stored_output_folder().unwrap();
    let stored = std::fs::read_dir(folder).unwrap().flatten();
    let stored: Vec<_> = stored
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".out"))
        .collect();
    assert!(stored.is_empty(), "{stored:?}");
    client.close().await;
}

/// The results a session stored outlive its store and every sweep, however old they are, until
/// the session is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_stored_results_stay_until_it_is_deleted() {
    let Some(server) = server() else { return };
    let id = format!("sweep-{}", std::process::id());
    let store_one = |store: Arc<McpOutputStore>| async {
        let client = server.start("plain", 30.0).await.unwrap();
        client.share_output_store(store);
        let output = client
            .call_tool_for_model(
                "echo",
                &json!({"text": "carriage_returns"}),
                "read_mcp_output",
            )
            .await
            .unwrap();
        client.close().await;
        output.stored.unwrap().raw_output_path
    };
    // of a stored session: where the caller says, and private
    let root = tempfile::tempdir().unwrap();
    let results = root.path().join("sessions.db.mcp");
    // (a session that is deleted stores nothing again, so this is another)
    let none = McpOutputStore::for_session(Some(results.clone()), "none");
    assert!(!none.remove().unwrap());
    let stored = McpOutputStore::for_session(Some(results.clone()), &id);
    let beside = store_one(Arc::new(stored)).await;
    let folder = ish_data_plane::paths::canonicalize(results.join(&id)).unwrap();
    assert_eq!(beside.parent().unwrap(), folder);
    #[cfg(unix)]
    for folder in [&results, &folder] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
    }

    let session = Arc::new(McpOutputStore::for_session(None, &id));
    let kept = store_one(session.clone()).await;
    drop(session);
    assert!(kept.exists(), "a session's results went with its store");

    store_one(Default::default()).await;
    assert!(kept.exists(), "a session's results were swept");

    let old = std::time::SystemTime::now() - Duration::from_secs(400 * 24 * 60 * 60);
    for entry in std::fs::read_dir(kept.parent().unwrap()).unwrap() {
        std::fs::File::options()
            .write(true)
            .open(entry.unwrap().path())
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    store_one(Default::default()).await;
    assert!(kept.exists(), "an old session's results were swept");
    assert!(McpOutputStore::for_session(None, &id).remove().unwrap());
    assert!(!kept.exists(), "{} is left", kept.display());

    assert!(beside.exists());
    let stored = McpOutputStore::for_session(Some(results.clone()), &id);
    assert!(stored.remove().unwrap());
    assert!(!folder.exists() && results.exists());
    // a link in its place is left alone, with what it names
    #[cfg(unix)]
    {
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &folder).unwrap();
        assert!(stored.remove().is_err());
        assert!(other.exists());
    }
}

/// A message that waits for the pipe longer than its own time limit fails alone: the message
/// before it is still being taken, so the connection stays and both calls before it end well.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_waits_too_long_for_the_pipe_fails_alone() {
    let Some(server) = server() else { return };
    let timeouts = McpTimeouts {
        // also bounds the start of the server, which a busy machine can take seconds for
        request: Duration::from_secs(10),
        tool_call: Duration::from_secs(90),
    };
    let client = Arc::new(
        NativeMcpClient::start_stdio_with_client_info(
            server.command("plain", false),
            None,
            None,
            timeouts,
            None,
            None,
        )
        .await
        .unwrap(),
    );
    let holder = client.clone();
    let held = tokio::spawn(async move { call(&holder, "hold_and_watch").await });
    server.holding().await;
    let big = client.clone();
    let writing = tokio::spawn(async move { call(&big, &"x".repeat(4 * 1024 * 1024)).await });
    server.receiving().await;
    let waited = client.list_tools().await.unwrap_err();
    assert!(waited.contains("still being written"), "{waited}");
    server.release();
    assert_eq!(held.await.unwrap().unwrap(), "ok");
    assert_eq!(writing.await.unwrap().unwrap(), "ok");
    assert_eq!(call(&client, "after").await.unwrap(), "ok");
    client.close().await;
}

/// A message of the server's own that is over the line cap, a notification or a request, is no
/// reply to anything: it is discarded and no waiting call fails. The request is refused, so that a
/// server that waits for its answer goes on.
#[tokio::test(flavor = "multi_thread")]
async fn an_over_long_message_of_the_servers_own_fails_no_call() {
    let Some(server) = server() else { return };
    let client = server.start("oversized", 60.0).await.unwrap();
    assert_eq!(call(&client, "big_from_the_server").await.unwrap(), "ok");
    client.close().await;
}
