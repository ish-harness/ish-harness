//! The standalone binary stops on `SIGTERM` (the stop request of systemd and container runtimes;
//! on Windows, Ctrl-Break) the way it stops on Ctrl-C: it closes its live sessions before it
//! exits.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ADMIN: &str = "stop-signal-test-admin-key-at-least-32-characters";

/// Ask the server to stop, as a service manager does.
#[cfg(unix)]
fn ask_to_stop(server: &Child) {
    let asked = Command::new("kill")
        .args(["-TERM", &server.id().to_string()])
        .status()
        .unwrap();
    assert!(asked.success());
}

/// Ask the server to stop with Ctrl-Break, which reaches its own process group only.
#[cfg(windows)]
fn ask_to_stop(server: &Child) {
    const CTRL_BREAK_EVENT: u32 = 1;
    #[link(name = "kernel32")]
    extern "system" {
        fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
    }
    // SAFETY: the call takes two integers and touches no memory of this process.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, server.id()) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

/// The server's own process group, so that a console event sent to it spares the test.
fn own_group(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        std::os::windows::process::CommandExt::creation_flags(command, CREATE_NEW_PROCESS_GROUP);
    }
    command
}

/// The server process, killed if the test fails before it exits.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A test's own folder, removed when the test ends (also when it panics).
struct Root(std::path::PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_stop_request_closes_the_live_sessions_before_the_process_exits() {
    let root = Root(std::env::temp_dir().join(format!("ish-stop-signal-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir_all(&root.0).unwrap();
    let mut child = own_group(&mut Command::new(env!("CARGO_BIN_EXE_ish-server")))
        .args(["serve", "--host", "127.0.0.1", "--port", "0", "--workspace"])
        .arg(&root.0)
        .env("ISH_ADMIN_API_KEY", ADMIN)
        .env_remove("ISH_STUDIO_PORT")
        .env_remove("ISH_DB_PATH")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut server = Server(child);
    let mut lines = BufReader::new(stdout).lines();
    let base = loop {
        let line = lines
            .next()
            .expect("the server prints its address")
            .unwrap();
        if let Some(address) = line.strip_prefix("ish-server listening at ") {
            break address.to_string();
        }
    };

    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{base}/api/sessions"))
        .bearer_auth(ADMIN)
        .json(&json!({"options": {"agent": {
            "provider": "mock",
            "mock_tools": [{"name": "bash", "delay_ms": 60_000}],
            "mock_responses": [{"tool_calls": [{"id": "c1", "name": "bash", "arguments": {}}]}]
        }}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["session_id"].as_str().unwrap().to_string();
    let mut stream = client
        .post(format!("{base}/api/sessions/{id}/prompt"))
        .bearer_auth(ADMIN)
        .json(&json!({"text": "go"}))
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    while !seen.contains("event: tool_start\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(20), stream.chunk())
            .await
            .expect("the turn starts its tool")
            .unwrap()
            .expect("the stream stays open");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    ask_to_stop(&server.0);
    let deadline = Instant::now() + Duration::from_secs(40);
    let status = loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the server did not exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "{status:?}");
    drop(stream);

    let store =
        ish_engine::session::SessionStore::open(&root.0.join(ish_server::SESSION_STORE_FILE))
            .unwrap();
    let kinds: Vec<String> = store
        .events_after(&id, 0, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("session_closed"),
        "{kinds:?}"
    );
}
