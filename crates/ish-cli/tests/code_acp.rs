//! `ish code serve-acp` through `ish_engine::acp::serve_acp` over in-memory byte streams, against the stub model:
//! initialize, session/new, session/prompt with its session/update notifications, session/cancel, session/load.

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
    while stub.requests().len() < 2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
