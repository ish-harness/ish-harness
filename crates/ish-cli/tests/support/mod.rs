//! A stub model server (OpenAI Chat Completions wire) and a runner for the `ish` binary.
#![allow(dead_code)]

/// A user's folder of its own for every test program that takes this module: `serve` in the program itself reads the
/// user's settings file.
#[path = "../../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct Recorded {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.body["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

#[derive(Clone)]
pub enum Reply {
    Text(String),
    Tool {
        name: String,
        args: Value,
    },
    Status(u16, String),
    /// Never answers (the client is killed by the test).
    Hang,
}

static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

pub struct Stub {
    pub base_url: String,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Stub {
    pub fn start(script: Vec<Reply>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(
            script
                .into_iter()
                .collect::<std::collections::VecDeque<_>>(),
        ));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let seen = Arc::clone(&seen);
                let script = Arc::clone(&script);
                std::thread::spawn(move || serve(stream, seen, script));
            }
        });
        Stub {
            base_url: format!("http://{addr}/v1"),
            requests,
        }
    }
    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(
    mut stream: TcpStream,
    seen: Arc<Mutex<Vec<Recorded>>>,
    script: Arc<Mutex<std::collections::VecDeque<Reply>>>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("").to_string();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    let body: Value = serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null);
    let streaming = body["stream"].as_bool().unwrap_or(false);
    seen.lock().unwrap().push(Recorded {
        path,
        headers,
        body,
    });
    let reply = script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Reply::Text("done".into()));
    match reply {
        Reply::Hang => std::thread::sleep(std::time::Duration::from_secs(120)),
        Reply::Status(code, text) => {
            let _ = write!(
                stream,
                "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
        Reply::Text(text) => {
            if streaming {
                let mut out = String::new();
                out.push_str(&format!(
                    "data: {}\n\n",
                    json!({"choices":[{"delta":{"content":text}}]})
                ));
                out.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3}})));
                out.push_str("data: [DONE]\n\n");
                sse(&mut stream, &out);
            } else {
                let body = json!({"choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3}}).to_string();
                plain(&mut stream, &body);
            }
        }
        Reply::Tool { name, args } => {
            let call = json!({"index":0,"id":format!("call_{}", CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)),"type":"function","function":{"name":name,"arguments":args.to_string()}});
            if streaming {
                let mut out = String::new();
                out.push_str(&format!(
                    "data: {}\n\n",
                    json!({"choices":[{"delta":{"tool_calls":[call]}}]})
                ));
                out.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":11,"completion_tokens":3}})));
                out.push_str("data: [DONE]\n\n");
                sse(&mut stream, &out);
            } else {
                let call = json!({"id":format!("call_{}", CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst)),"type":"function","function":{"name":name,"arguments":args.to_string()}});
                let body = json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[call]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":11,"completion_tokens":3}}).to_string();
                plain(&mut stream, &body);
            }
        }
    }
}

fn sse(stream: &mut TcpStream, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
    );
}

fn plain(stream: &mut TcpStream, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        // Tests run in parallel and reuse names: each scratch gets its own folder.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("ish-cli-test-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `ish` with a clean environment: only PATH, a private home folder, the stub's key variable (and, on Windows,
/// `SystemRoot`, without which Winsock cannot initialise and no process can open a socket).
pub fn ish(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ish"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        // where Windows and a set XDG variable put the user's data: the test's home too
        .env("USERPROFILE", home)
        .env("APPDATA", home)
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("STUB_KEY", "stub-secret")
        // never the credential store of whoever runs the tests
        .env("ISH_CREDENTIAL_STORE", "file")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    cmd
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn last_line(bytes: &[u8]) -> String {
    text(bytes).lines().last().unwrap_or("").to_string()
}

pub fn status(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// Prepares `cmd` so that [`interrupt`] can reach the process it starts. On Windows the child gets
/// a process group of its own (a console event is sent to a group) and this process a console to
/// send it through when it has none; on Unix nothing is needed.
pub fn interruptible(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Fails when this process already has a console, which is as good.
        unsafe { console::AllocConsole() };
        cmd.creation_flags(console::CREATE_NEW_PROCESS_GROUP);
    }
    cmd
}

/// Interrupts `child` as its user or a runner would: SIGTERM on Unix, Ctrl-Break on Windows (a
/// process in a group of its own does not get Ctrl-C).
pub fn interrupt(child: &std::process::Child) {
    #[cfg(unix)]
    {
        let sent = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success(), "kill -TERM {}", child.id());
    }
    #[cfg(windows)]
    {
        let sent =
            unsafe { console::GenerateConsoleCtrlEvent(console::CTRL_BREAK_EVENT, child.id()) };
        assert!(
            sent != 0,
            "Ctrl-Break was not sent: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(windows)]
mod console {
    pub const CTRL_BREAK_EVENT: u32 = 1;
    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn AllocConsole() -> i32;
        pub fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
    }
}

/// Waits (at most a minute) until `done` holds, checking every 50 ms.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Waits until the file at `path` stops growing: whatever wrote it has ended.
pub fn wait_until_it_stops_growing(path: &Path) {
    let size = || std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut before = size();
    wait_until("the file stopped growing", || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = size();
        let stopped = now == before;
        before = now;
        stopped
    });
}
