//! A stdio MCP server that misbehaves must not hang the client or outlive it.
//!
//! Each case starts a small scripted server (Python, written by the test) that logs heavily,
//! never finishes `initialize`, prints bytes that are not UTF-8, sends its own requests, stops
//! reading its input or exits. The interpreter is the first Python 3 among `python3`, `python` and
//! `py -3` (Windows runners usually have only the last two); without one every case prints a line
//! starting `SKIP mcp_stdio_robustness:` and passes, except in CI (`CI` set), where it fails. They use no POSIX shell and run on Windows too: there the process checks look the pid up with
//! `tasklist`, and the server's processes are ended through its Job Object.

#[path = "support/python.rs"]
mod support;

use ish_caps::jobs::procid;
use ish_caps::mcp::transports::NativeMcpClient;
use serde_json::json;
use std::path::PathBuf;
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

while True:
    line = stdin.readline()
    if not line:
        break
    message = json.loads(line)
    if mode == "stop_reading" and message.get("method") == "notifications/initialized":
        while True:
            time.sleep(1)
    if "id" not in message or "method" not in message:
        continue
    method, request_id = message["method"], message["id"]
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": message["params"].get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"},
        }})
        continue
    if method != "tools/call":
        send({"jsonrpc": "2.0", "id": request_id,
              "error": {"code": -32601, "message": "Method not found"}})
        continue
    text = "ok"
    if mode == "stderr_flood":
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
    elif mode == "oversized" and message["params"]["arguments"].get("text") == "big":
        # A reply longer than the client's 16 MiB line cap.
        out.write(b'{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "'
                  % request_id + b"x" * (17 * 1024 * 1024) + b'"}]}}\n')
        out.flush()
        continue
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
