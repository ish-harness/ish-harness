//! What a process holds open (`/proc/self/fd`): nothing more after a close or a drop than before, round after round.
//! Its own test program with one test, so no other test's files are counted.
#![cfg(target_os = "linux")]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_data_plane::events::{ContentPart, McpServerSpec, SessionOptions};
use ish_data_plane::types::{ChatMessage, ModelResponse};
use ish_engine::acp::{serve_acp, AcpServerConfig};
use ish_engine::session::{
    SessionFactory, SessionHost, SessionHostConfig, SessionStore, SupervisedJobs, TurnAgent,
    TurnBuild,
};
use ish_engine::{ModelBackend, RunnerConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

struct Says;

#[async_trait]
impl ModelBackend for Says {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        Ok(serde_json::from_value(json!({
            "content": "ok", "tool_calls": [], "prompt_tokens": 1, "cached_prompt_tokens": 0,
            "cache_write_tokens": 0, "completion_tokens": 1, "reasoning_tokens": 0, "total_tokens": 2,
            "latency_ms": 0.0, "provider": "mock", "model": "mock", "estimated_cost_usd": null
        }))
        .unwrap())
    }
}

struct Factory;

impl SessionFactory for Factory {
    fn build_turn(
        &self,
        _build: &TurnBuild<'_>,
    ) -> Result<TurnAgent, ish_data_plane::events::UiError> {
        Ok(TurnAgent {
            model: Arc::new(Says),
            tools: Vec::new(),
            config: RunnerConfig::default(),
            system_prompt: Some("test agent".into()),
            host: None,
        })
    }
}

fn open_files() -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy().into_owned();
        if target.starts_with("/proc/") {
            continue;
        }
        // Without inode numbers and the names of temporary folders.
        let kind = match target.split_once(":[") {
            Some((kind, _)) => kind.to_string(),
            None => target.rsplit('/').next().unwrap().to_string(),
        };
        *found.entry(kind).or_insert(0) += 1;
    }
    found
}

fn total(found: &BTreeMap<String, usize>) -> usize {
    found.values().sum()
}

fn host(path: &Path) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(path).unwrap()),
        factory: Arc::new(Factory),
        jobs: SupervisedJobs::new(),
    })
}

const SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "s", "version": "1"}}
    if message["method"] == "tools/list":
        result = {"tools": []}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

async fn use_one(host: &SessionHost, options: SessionOptions) -> String {
    let session = host.start_session(options).await.unwrap();
    let mut turn = session
        .prompt(vec![ContentPart::Text { text: "hi".into() }])
        .await
        .unwrap();
    while turn.next().await.is_some() {}
    session.id().to_string()
}

/// What is open once it is `expected` again, or after ten seconds what it still is.
async fn back_to(expected: &BTreeMap<String, usize>) -> BTreeMap<String, usize> {
    for _ in 0..200 {
        if open_files() == *expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    open_files()
}

/// One ACP connection: a session, a prompt, and the client leaves.
async fn acp_connection(host: &SessionHost, cwd: &Path) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(1 << 16);
    let (read, write) = tokio::io::split(server);
    let mut config = AcpServerConfig::new(host.clone());
    config.close_sessions = Some(std::time::Duration::from_secs(30));
    let serving = tokio::spawn(serve_acp(read, write, config));
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let mut ask = async |id: u64, method: &str, params: Value| -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = lines.next_line().await.unwrap().expect("an answer");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id && reply.get("method").is_none() {
                assert!(reply.get("error").is_none(), "{method}: {reply}");
                return reply["result"].clone();
            }
        }
    };
    ask(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let session = ask(2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    let prompt =
        json!({"sessionId": session["sessionId"], "prompt": [{"type": "text", "text": "go"}]});
    ask(3, "session/prompt", prompt).await;
    drop(write);
    drop(lines);
    serving.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_stays_open_after_a_close_or_a_drop() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("sessions.db");
    let script = dir.path().join("server.py");
    std::fs::write(&script, SERVER).unwrap();
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output();
    assert!(
        python.is_ok_and(|out| out.status.success()),
        "this test needs `python3`: it runs the MCP server whose pipes are counted"
    );
    let server: McpServerSpec = serde_json::from_value(json!(
        {"name": "s", "transport": "stdio", "command": "python3", "args": [script.to_str().unwrap()]}
    ))
    .unwrap();
    let with_server = SessionOptions {
        mcp_servers: vec![server],
        ..SessionOptions::default()
    };

    // What is made once for the process, and then kept, is made now.
    {
        let warm = host(&database);
        let id = use_one(&warm, with_server.clone()).await;
        warm.close_session(&id).await.unwrap();
        // one that cannot be started is an event, not an error: the rounds with a server would open no pipe
        let log = warm.stored_events(&id, 0).unwrap();
        let failed = log
            .iter()
            .find(|event| event.payload["code"] == "mcp_server_failed");
        assert!(failed.is_none(), "{failed:?}");
        acp_connection(&warm, dir.path()).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let nothing = open_files();

    // An open, idle session holds one file: the lock that says which process has it.
    let one = host(&database);
    let mut held = vec![use_one(&one, SessionOptions::default()).await];
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let before = total(&open_files());
    for _ in 0..20 {
        held.push(use_one(&one, SessionOptions::default()).await);
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let after = total(&open_files());
    assert_eq!(after - before, 20, "{:?}", open_files());
    for id in held {
        one.close_session(&id).await.unwrap();
    }
    drop(one);
    assert_eq!(back_to(&nothing).await, nothing, "after sessions held open");

    for round in [
        "close",
        "drop host",
        "drop host, sessions open",
        "fork",
        "delete",
        "load",
        "mcp",
        "acp",
    ] {
        let kept = host(&database);
        for _ in 0..10 {
            match round {
                "close" => {
                    let id = use_one(&kept, SessionOptions::default()).await;
                    kept.close_session(&id).await.unwrap();
                }
                "drop host" => {
                    let own = host(&database);
                    let id = use_one(&own, SessionOptions::default()).await;
                    own.close_session(&id).await.unwrap();
                }
                "drop host, sessions open" => {
                    let own = host(&database);
                    use_one(&own, SessionOptions::default()).await;
                    use_one(&own, with_server.clone()).await;
                }
                "fork" => {
                    let id = use_one(&kept, SessionOptions::default()).await;
                    let fork = kept.fork(&id, None).await.unwrap();
                    kept.close_session(&fork.session_id).await.ok();
                    kept.close_session(&id).await.unwrap();
                }
                "delete" => {
                    let id = use_one(&kept, SessionOptions::default()).await;
                    kept.delete_session(&id).await.unwrap();
                }
                "load" => {
                    let id = use_one(&kept, SessionOptions::default()).await;
                    kept.close_session(&id).await.unwrap();
                    kept.load_session(&id, None).await.unwrap();
                    kept.close_session(&id).await.unwrap();
                }
                "mcp" => {
                    let id = use_one(&kept, with_server.clone()).await;
                    kept.close_session(&id).await.unwrap();
                }
                _ => acp_connection(&kept, dir.path()).await,
            }
        }
        drop(kept);
        assert_eq!(
            back_to(&nothing).await,
            nothing,
            "after ten rounds of {round}"
        );
    }
}
