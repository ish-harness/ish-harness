//! `ish code serve-acp` through `ish_engine::acp::serve_acp` over in-memory byte streams, against the stub model:
//! initialize, session/new, session/prompt with its session/update notifications, session/cancel, session/load.
//! The `--mode` tests run the `ish` binary itself and speak to it over its stdin and stdout.

mod support;

use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use support::*;
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, WriteHalf};

struct Client {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
    next_id: i64,
    seen: Vec<Value>,
}

impl Client {
    async fn send(&mut self, value: Value) {
        self.write
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), self.lines.next_line())
            .await
            .expect("the server answers in time")
            .unwrap()
            .expect("the server is still connected");
        let value: Value = serde_json::from_str(&line).unwrap();
        self.seen.push(value.clone());
        value
    }

    /// Sends a request and returns its response; everything read on the way stays in `seen`.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.response(id).await
    }

    async fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.read().await;
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn updates(&self, kind: &str) -> usize {
        self.seen
            .iter()
            .filter(|m| {
                m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind
            })
            .count()
    }
}

fn connect(stub: &Stub, dir: &Scratch) -> (Client, tokio::task::JoinHandle<()>) {
    connect_with(stub, dir, &[])
}

fn connect_with(
    stub: &Stub,
    dir: &Scratch,
    extra: &[&str],
) -> (Client, tokio::task::JoinHandle<()>) {
    let (client_end, server_end) = duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_end);
    let args: Vec<String> = [
        "serve-acp",
        "--workspace",
        &dir.path("ws").to_string_lossy(),
        "--model",
        "stub-model",
        "--base-url",
        &stub.base_url,
        "--api-key-env",
        "STUB_KEY",
    ]
    .iter()
    .chain(extra)
    .map(|s| s.to_string())
    .collect();
    let options = ish_code::cli::parse_options_from(args.into_iter()).unwrap();
    let env: ish_code::acp::EnvFn =
        Arc::new(|name| (name == "STUB_KEY").then(|| "stub-secret".to_string()));
    let server = tokio::spawn(async move {
        let _ = ish_code::acp::serve(server_read, server_write, &options, env).await;
    });
    let (read, write) = tokio::io::split(client_end);
    (
        Client {
            lines: BufReader::new(read).lines(),
            write,
            next_id: 1,
            seen: Vec::new(),
        },
        server,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_initialize_new_prompt_updates_cancel_and_load() {
    let dir = Scratch::new("acp");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![Reply::Text("hello from the stub".into()), Reply::Hang]);
    let (mut client, server) = connect(&stub, &dir);

    let init = client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(init["result"]["agentInfo"]["name"], "ish-code", "{init}");
    assert!(
        init["result"]["authMethods"]
            .to_string()
            .contains("STUB_KEY"),
        "{init}"
    );

    let new = client
        .request(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": []}),
        )
        .await;
    let session = new["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_string();
    let options = new["result"]["configOptions"].to_string();
    assert!(options.contains("effort"), "{options}");
    assert!(
        new["result"]["modes"].to_string().contains("readonly"),
        "{new}"
    );

    // A turn: updates stream in before the response; the stub's request carries the coding preset's tools.
    let prompt = client
        .request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "say hello"}]}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    assert!(
        client.updates("agent_message_chunk") >= 1,
        "{:?}",
        client.seen
    );
    let streamed: String = client
        .seen
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|m| {
            m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    assert!(streamed.contains("hello from the stub"), "{streamed}");
    let first = &stub.requests()[0];
    assert_eq!(first.tool_names(), ["bash", "edit", "read", "write"]);
    assert_eq!(first.header("authorization"), Some("Bearer stub-secret"));

    // A turn the model never finishes ends when the client cancels it.
    let id = client.next_id;
    client.next_id += 1;
    client
        .send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": "wait"}]}}),
        )
        .await;
    let asked = async {
        while stub.requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), asked)
        .await
        .expect("the turn asks the model");
    client
        .send(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}),
        )
        .await;
    let cancelled = client.response(id).await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    // The stored session loads again, replaying its history as updates.
    let before = client.updates("agent_message_chunk");
    let load = client
        .request(
            "session/load",
            json!({"sessionId": session, "cwd": dir.path("ws"), "mcpServers": []}),
        )
        .await;
    assert!(load.get("error").is_none(), "{load}");
    assert!(
        client.updates("agent_message_chunk") > before,
        "history replayed"
    );

    drop(client);
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the server stops when the client disconnects")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_readonly_mode_hides_the_write_tools_from_the_model() {
    let dir = Scratch::new("acp-ro");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let (mut client, _server) = connect(&stub, &dir);
    client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    let new = client
        .request(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": []}),
        )
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_string();
    let set = client
        .request(
            "session/set_mode",
            json!({"sessionId": session, "modeId": "readonly"}),
        )
        .await;
    assert!(set.get("error").is_none(), "{set}");
    let prompt = client
        .request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "look"}]}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    assert_eq!(stub.requests()[0].tool_names(), ["glob", "grep", "read"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_ask_mode_requests_permission_before_a_write_and_runs_it_when_allowed() {
    let dir = Scratch::new("acp-ask");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "write".into(),
            args: json!({"path": "made.txt", "content": "by the agent"}),
        },
        Reply::Text("written".into()),
    ]);
    let (mut client, _server) = connect(&stub, &dir);
    client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    let new = client
        .request(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": []}),
        )
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_string();
    let set = client
        .request(
            "session/set_mode",
            json!({"sessionId": session, "modeId": "ask"}),
        )
        .await;
    assert!(set.get("error").is_none(), "{set}");
    let id = client.next_id;
    client.next_id += 1;
    client
        .send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": "write it"}]}}),
        )
        .await;
    let mut asked = false;
    let response = loop {
        let message = client.read().await;
        if message["method"] == "session/request_permission" {
            asked = true;
            assert!(
                !dir.path("ws/made.txt").exists(),
                "the write must wait for the answer"
            );
            let option = message["params"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["kind"] == "allow_once")
                .expect("an allow_once option")["optionId"]
                .clone();
            client
                .send(json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": option}}}))
                .await;
        } else if message["id"] == json!(id) && message.get("method").is_none() {
            break message;
        }
    };
    assert!(asked, "a permission request reached the client");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        std::fs::read_to_string(dir.path("ws/made.txt")).unwrap(),
        "by the agent"
    );
}

/// A one-pixel PNG.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// The content of the one user message the provider got for a prompt of a text and an image part.
async fn provider_user_content(name: &str, flags: &[&str]) -> Value {
    let dir = Scratch::new(name);
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![Reply::Text("a red pixel".into())]);
    let (mut client, _server) = connect_with(&stub, &dir, flags);
    let init = client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(
        init["result"]["agentCapabilities"]["promptCapabilities"]["image"], true,
        "{init}"
    );
    let new = client
        .request(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": []}),
        )
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_string();
    let prompt = client
        .request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [
                {"type": "text", "text": "what colour is this?"},
                {"type": "image", "mimeType": "image/png", "data": PIXEL_PNG},
            ]}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    let body = &stub.requests()[0].body;
    let user: Vec<&Value> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user.len(), 1, "{body}");
    user[0]["content"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_prompt_with_text_and_an_image_sends_both_to_the_provider() {
    let content = provider_user_content("acp-image", &["--images", "on"]).await;
    assert_eq!(
        content,
        json!([
            {"type": "text", "text": "what colour is this?"},
            {"type": "image_url",
             "image_url": {"url": format!("data:image/png;base64,{PIXEL_PNG}")}},
        ])
    );
}

/// With image input off (here: a model ish knows nothing about, and no `--images on`), the
/// provider gets the text and a note in the image's place, as for an image a tool returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_prompt_image_becomes_a_note_for_a_model_that_takes_no_images() {
    let content = provider_user_content("acp-image-off", &[]).await;
    let text = content.as_str().unwrap_or_else(|| panic!("{content}"));
    assert!(text.starts_with("what colour is this?"), "{text}");
    assert!(text.contains("[image not shown: "), "{text}");
    assert!(!text.contains(PIXEL_PNG), "{text}");
}

/// `ish code serve-acp` as a process: requests go to its stdin, its stdout is read line by line.
struct Process {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    next_id: i64,
    seen: Vec<Value>,
}

impl Process {
    fn start(stub: &Stub, dir: &Scratch, extra: &[&str]) -> Process {
        use std::process::Stdio;
        std::fs::create_dir_all(dir.path("ws")).unwrap();
        let mut command = ish(&dir.path("home"));
        command
            .args(["code", "serve-acp", "--workspace"])
            .arg(dir.path("ws"))
            .arg("--config-dir")
            .arg(dir.path("config"))
            .args(["--model", "stub-model", "--base-url", &stub.base_url])
            .args(["--api-key-env", "STUB_KEY"])
            .args(extra)
            .stdin(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Process {
            child,
            stdin,
            lines,
            next_id: 1,
            seen: Vec::new(),
        }
    }

    fn send(&mut self, value: Value) {
        use std::io::Write;
        let stdin = self.stdin.as_mut().expect("connected");
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the server answers in time");
        let value: Value = serde_json::from_str(&line).unwrap();
        self.seen.push(value.clone());
        value
    }

    /// Sends a request and returns its response. A permission request met on the way is answered
    /// with `allow_once`.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.read();
            if message["method"] == "session/request_permission" {
                self.send(json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}));
            } else if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn permission_requests(&self) -> Vec<&Value> {
        self.seen
            .iter()
            .filter(|m| m["method"] == "session/request_permission")
            .collect()
    }

    /// Closes the server's input and waits for it to exit; returns its exit code.
    fn finish(mut self) -> i32 {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server did not exit after its input closed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One session of `ish code serve-acp <flags>` in which the model asks for one `write`: the mode
/// `session/new` reports, the tools the provider was offered, the permission requests the client
/// got, and whether the file was written.
fn one_write_turn(name: &str, flags: &[&str]) -> (String, Vec<String>, usize, bool) {
    let dir = Scratch::new(name);
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "write".into(),
            args: json!({"path": "made.txt", "content": "by the agent"}),
        },
        Reply::Text("done".into()),
    ]);
    let mut process = Process::start(&stub, &dir, flags);
    let init = process.request(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    assert!(init.get("result").is_some(), "{init}");
    let new = process.request(
        "session/new",
        json!({"cwd": dir.path("ws"), "mcpServers": []}),
    );
    let mode = new["result"]["modes"]["currentModeId"]
        .as_str()
        .unwrap_or_else(|| panic!("no mode in {new}"))
        .to_string();
    let session = new["result"]["sessionId"].as_str().unwrap().to_string();
    let prompt = process.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "write it"}]}),
    );
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    let asked = process.permission_requests().len();
    for request in process.permission_requests() {
        assert_eq!(request["params"]["toolCall"]["name"], "write", "{request}");
    }
    let offered = stub.requests()[0].tool_names();
    assert_eq!(process.finish(), 0);
    (mode, offered, asked, dir.path("ws/made.txt").exists())
}

#[test]
fn serve_acp_mode_readonly_over_stdio_starts_sessions_read_only() {
    let (mode, offered, asked, written) = one_write_turn("acp-flag-ro", &["--mode", "readonly"]);
    assert_eq!(mode, "readonly");
    assert_eq!(offered, ["glob", "grep", "read"]);
    assert_eq!((asked, written), (0, false));
}

#[test]
fn serve_acp_mode_ask_over_stdio_asks_before_the_write() {
    let (mode, offered, asked, written) = one_write_turn("acp-flag-ask", &["--mode", "ask"]);
    assert_eq!(mode, "ask");
    assert_eq!(offered, ["bash", "edit", "read", "write"]);
    assert_eq!((asked, written), (1, true));
}

#[test]
fn serve_acp_without_a_mode_over_stdio_starts_in_auto() {
    for flags in [&[][..], &["--mode", "auto"][..]] {
        let (mode, offered, asked, written) = one_write_turn("acp-flag-auto", flags);
        assert_eq!(mode, "auto");
        assert_eq!(offered, ["bash", "edit", "read", "write"]);
        assert_eq!((asked, written), (0, true));
    }
}
