//! ACP conformance suite (Rust level): an in-memory mock client against `serve_acp`. Every message in
//! both directions goes through the vendored official schema (see `test_support`).

use super::pump::{answer_from_client, plan_from_client, question_from_client};
use super::test_support::*;
use super::{serve_acp, AcpServerConfig};
use crate::session::tests::{call, host_with, response, text, FixedTool, WaitTool};
use crate::session::{LoadOptions, ProcessJobs, SessionHost, SessionHostConfig, SessionStore};
use crate::types::ModelResponse;
use ish_data_plane::acp::mapping::{self, Mapper, Outbound};
use ish_data_plane::events::{
    kind, ContentPart, JobInfo, McpServerSpec, NameValue, SandboxMode, StopReason, UiError,
    UiErrorCode,
};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn no_caps() -> Value {
    json!({})
}

/// An absolute path on every platform (`cwd` of `session/new` and `session/load`).
fn tmp() -> String {
    super::test_support::workspace()
}

fn all_caps() -> Value {
    json!({"fs": {"readTextFile": true, "writeTextFile": true}, "terminal": true})
}

fn defaults() -> Options {
    Options::default()
}

/// Sessions whose commands nothing confines: only those go to the client's terminal.
fn unconfined() -> Options {
    Options {
        sandbox: SandboxMode::Off,
        ..Options::default()
    }
}

fn error_code(error: &Value) -> (i64, String) {
    (
        error["code"].as_i64().expect("error code"),
        error["data"]["code"].as_str().unwrap_or("").to_string(),
    )
}

/// Remove every `_meta` member (what a client that ignores extensions sees).
fn strip_meta(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "_meta")
                .map(|(key, value)| (key.clone(), strip_meta(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(strip_meta).collect()),
        other => other.clone(),
    }
}

fn update_kinds(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .map(|u| u["sessionUpdate"].as_str().unwrap_or("").to_string())
        .collect()
}

fn message_text(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .map(|u| u["content"]["text"].as_str().unwrap_or(""))
        .collect()
}

fn permission_requests(client: &MockClient) -> Vec<Value> {
    client.params_of("session/request_permission")
}

// ----- the validator is wired in -----

#[tokio::test]
async fn the_suite_fails_on_a_schema_invalid_message_in_either_direction() {
    let s = setup(vec![], vec![], defaults());
    // client → agent: a checked request with parameters the schema rejects is recorded
    let _ = s
        .client
        .request("session/new", json!({"cwd": 5, "mcpServers": []}))
        .await;
    let failures = s.client.failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("ClientToAgent"));
    // agent → client: the same validator rejects an update that is not an ACP update
    let mut validator = ish_data_plane::acp::schema::Validator::new();
    let bad = json!({"jsonrpc": "2.0", "method": "session/update",
                     "params": {"sessionId": "s", "update": {"sessionUpdate": "no_such_update"}}});
    assert!(validator
        .validate(ish_data_plane::acp::schema::Direction::AgentToClient, &bad)
        .is_err());
}

// ----- handshake -----

#[tokio::test]
async fn handshake_numeric_version_capabilities_auth_methods_and_agent_info() {
    let s = setup(
        vec![],
        vec![],
        Options {
            auth: vec!["ISH_TEST_KEY".into(), "OTHER_KEY".into()],
            ..defaults()
        },
    );
    let init = s.client.initialize(no_caps()).await;
    assert_eq!(init["protocolVersion"], json!(1));
    assert!(
        init["protocolVersion"].is_u64(),
        "the version is a number, not a string"
    );
    assert_eq!(init["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        init["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        init["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    assert_eq!(init["agentCapabilities"]["mcpCapabilities"]["http"], true);
    let methods = init["authMethods"].as_array().unwrap();
    assert_eq!(methods.len(), 2);
    for (method, name) in methods.iter().zip(["ISH_TEST_KEY", "OTHER_KEY"]) {
        // the schema's `agent` kind: no `type`, the variable named in `_meta`
        assert_eq!(method.get("type"), None);
        assert_eq!(method["_meta"]["ish"]["env"], json!([name]));
        assert_eq!(method["id"], format!("env_var:{name}"));
    }
    assert_eq!(init["agentInfo"]["name"], "ish");
    assert!(init["agentInfo"]["version"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
    s.client.finish().await;
}

#[tokio::test]
async fn handshake_answers_version_one_whatever_the_client_asks() {
    let s = setup(vec![], vec![], defaults());
    let init = s
        .client
        .request(
            "initialize",
            json!({"protocolVersion": 7, "clientCapabilities": {}}),
        )
        .await
        .unwrap();
    assert_eq!(init["protocolVersion"], json!(1));
    s.client.finish().await;
}

#[tokio::test]
async fn auth_names_of_the_factory_and_the_api_key_flag_are_deduplicated() {
    let s = setup(vec![], vec![], defaults());
    let mut config = super::AcpServerConfig::new(s.host.clone());
    assert_eq!(config.auth_env_names, ["ISH_TEST_KEY"]);
    config.add_auth_env_names([
        "ISH_TEST_KEY".to_string(),
        "FLAG_KEY".to_string(),
        String::new(),
    ]);
    assert_eq!(config.auth_env_names, ["ISH_TEST_KEY", "FLAG_KEY"]);
    s.client.finish().await;
}

// ----- authenticate -----

#[tokio::test]
async fn authenticate_succeeds_when_any_key_the_model_can_use_is_set() {
    let mut env = HashMap::new();
    env.insert("AZURE_AI_KEY".to_string(), "value".to_string());
    let s = setup(
        vec![],
        vec![],
        Options {
            auth: vec!["OPENAI_API_KEY".into(), "AZURE_AI_KEY".into()],
            env,
            ..defaults()
        },
    );
    s.client.initialize(no_caps()).await;
    for method in ["env_var:OPENAI_API_KEY", "env_var:AZURE_AI_KEY"] {
        s.client
            .request("authenticate", json!({ "methodId": method }))
            .await
            .expect("the agent has a key it can use");
    }
    let unknown = s
        .client
        .request("authenticate", json!({"methodId": "password"}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], -32602);
    s.client.finish().await;
}

/// An empty variable is no key, and neither is the key of a provider the model is not served by.
#[tokio::test]
async fn authenticate_without_a_key_the_model_can_use_fails_with_auth_required() {
    let mut env = HashMap::new();
    env.insert("OPENAI_API_KEY".to_string(), String::new());
    env.insert("ANTHROPIC_API_KEY".to_string(), "value".to_string());
    let s = setup(
        vec![],
        vec![],
        Options {
            auth: vec!["OPENAI_API_KEY".into(), "AZURE_AI_KEY".into()],
            env,
            ..defaults()
        },
    );
    s.client.initialize(no_caps()).await;
    for method in ["env_var:OPENAI_API_KEY", "env_var:AZURE_AI_KEY"] {
        let error = s
            .client
            .request("authenticate", json!({ "methodId": method }))
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), (-32000, "auth_required".to_string()));
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("OPENAI_API_KEY") && message.contains("AZURE_AI_KEY"),
            "{error}"
        );
    }
    s.client.finish().await;
}

#[tokio::test]
async fn authenticate_with_no_credential_variables_succeeds() {
    let s = setup(
        vec![],
        vec![],
        Options {
            auth: vec![],
            ..defaults()
        },
    );
    let init = s.client.initialize(no_caps()).await;
    assert_eq!(init["authMethods"], json!([]));
    s.client
        .request("authenticate", json!({"methodId": "anything"}))
        .await
        .unwrap();
    s.client.finish().await;
}

// ----- session/new -----

#[tokio::test]
async fn session_new_returns_modes_and_config_and_announces_commands() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let result = s
        .client
        .request("session/new", json!({"cwd": tmp(), "mcpServers": []}))
        .await
        .unwrap();
    let id = result["sessionId"].as_str().unwrap().to_string();
    assert_eq!(result["modes"]["currentModeId"], "auto");
    let modes: Vec<&str> = result["modes"]["availableModes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["auto", "ask", "readonly", "plan"]);
    let options = result["configOptions"].as_array().unwrap();
    let effort = options.iter().find(|o| o["id"] == "effort").unwrap();
    assert_eq!(
        (effort["type"].as_str(), effort["currentValue"].as_str()),
        (Some("select"), Some("medium"))
    );
    let verbose = options.iter().find(|o| o["id"] == "verbose").unwrap();
    assert_eq!(
        (verbose["type"].as_str(), verbose["currentValue"].as_str()),
        (Some("select"), Some("off"))
    );
    s.client
        .wait_until("available_commands_update", |_| {
            s.client.updates(&id).iter().any(|u| {
                u["sessionUpdate"] == "available_commands_update"
                    && u["availableCommands"][0]["name"] == "undo"
            })
        })
        .await;
    s.client.finish().await;
}

// ----- MCP servers from the client -----

const STUB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/acp/testdata/mcp_stub.py");

fn stdio_stub(
    python: &[String],
    name: &str,
    prefix: &str,
    pid_file: &std::path::Path,
) -> McpServerSpec {
    McpServerSpec {
        timeout: None,
        name: name.into(),
        transport: "stdio".into(),
        command: Some(python[0].clone()),
        args: python[1..]
            .iter()
            .cloned()
            .chain([
                STUB.into(),
                prefix.into(),
                pid_file.to_str().unwrap().into(),
            ])
            .collect(),
        env: vec![],
        url: None,
        headers: vec![],
    }
}

/// A minimal HTTP MCP server: one JSON-RPC message per POST, answered with a JSON body.
async fn http_stub() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                let body_start;
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&chunk[..n]);
                    if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        body_start = at + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data[..body_start]).to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                while data.len() < body_start + length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                let request: Value = serde_json::from_slice(&data[body_start..body_start + length])
                    .unwrap_or(Value::Null);
                let method = request["method"].as_str().unwrap_or("");
                let (status, body) = match request.get("id") {
                    None => ("202 Accepted", String::new()),
                    Some(id) => {
                        let result = match method {
                            "initialize" => json!({
                                "protocolVersion": request["params"]["protocolVersion"],
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "http-stub", "version": "1"},
                            }),
                            "tools/list" => json!({"tools": [{
                                "name": "ping", "description": "Answer pong.",
                                "inputSchema": {"type": "object", "properties": {}},
                                "annotations": {"readOnlyHint": true},
                            }]}),
                            "tools/call" => {
                                counter.fetch_add(1, Ordering::SeqCst);
                                json!({"content": [{"type": "text", "text": "pong"}]})
                            }
                            _ => json!({}),
                        };
                        (
                            "200 OK",
                            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                        )
                    }
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (url, calls, task)
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: i32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
        .unwrap_or(false)
}

#[tokio::test]
async fn mcp_servers_from_the_client_stdio_tools_reach_the_model_and_stop_with_the_session() {
    let Some(python) = crate::test_python::python_for(
        "mcp_servers_from_the_client_stdio_tools_reach_the_model_and_stop_with_the_session",
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stub.pid");
    let s = setup(
        vec![
            response(
                None,
                vec![call("m1", "mcp__stubfs__echo", json!({"text": "hi"}))],
            ),
            response(Some("all set"), vec![]),
        ],
        vec![],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let servers = mapping::mcp_servers_to_acp(&[
        stdio_stub(&python, "stubfs", "stub", &pid_file),
        McpServerSpec {
            timeout: None,
            name: "broken".into(),
            transport: "stdio".into(),
            command: Some("/nonexistent/ish-mcp-stub".into()),
            args: vec![],
            env: vec![NameValue {
                name: "A".into(),
                value: "b".into(),
            }],
            url: None,
            headers: vec![],
        },
    ]);
    let id = s.client.new_session(servers).await;
    // the failing server reports an error event; the session still works
    s.client
        .wait_until("mcp_server_failed", |_| {
            s.client.session_events(&id).iter().any(|e| {
                e["kind"] == "error"
                    && e["payload"]["code"] == "mcp_server_failed"
                    && e["payload"]["server"] == "broken"
            })
        })
        .await;
    let reply = s.client.prompt(&id, "use the tool").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");

    let seen = s.model.seen.lock().clone();
    assert!(
        seen[0].tools.contains(&"mcp__stubfs__echo".to_string()),
        "{:?}",
        seen[0].tools
    );
    assert!(
        !seen[0].tools.iter().any(|t| t.starts_with("mcp__broken__")),
        "a failing server's tools are absent: {:?}",
        seen[0].tools
    );
    assert!(
        seen[1].history.contains("stub: hi"),
        "the tool answered: {}",
        seen[1].history
    );

    // the server process stops when the session closes
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(pid));
    s.host.close_session(&id).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while process_alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !process_alive(pid),
        "the MCP server stopped with its session"
    );
    s.client.finish().await;
}

#[tokio::test]
async fn mcp_servers_from_the_client_http_tools_are_scoped_to_their_session() {
    let (url, calls, server) = http_stub().await;
    let s = setup(
        vec![
            response(None, vec![call("m1", "mcp__web__ping", json!({}))]),
            response(Some("pong received"), vec![]),
            response(Some("plain"), vec![]),
        ],
        vec![],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let with = s
        .client
        .new_session(mapping::mcp_servers_to_acp(&[McpServerSpec {
            timeout: None,
            name: "web".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some(url),
            headers: vec![NameValue {
                name: "x-test".into(),
                value: "1".into(),
            }],
        }]))
        .await;
    let without = s.client.new_session(json!([])).await;
    assert_eq!(
        s.client.prompt(&with, "ping").await.unwrap()["stopReason"],
        "end_turn"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        s.client.prompt(&without, "plain").await.unwrap()["stopReason"],
        "end_turn"
    );
    let seen = s.model.seen.lock().clone();
    assert!(seen[0].tools.contains(&"mcp__web__ping".to_string()));
    assert!(
        !seen[2].tools.contains(&"mcp__web__ping".to_string()),
        "another session does not see it"
    );
    server.abort();
    s.client.finish().await;
}

// ----- session/prompt -----

#[tokio::test]
async fn prompt_streams_updates_then_the_stop_reason() {
    let s = setup(
        vec![
            response(None, vec![call("c1", "read", json!({"path": "a.txt"}))]),
            response(Some("hello there"), vec![]),
        ],
        vec![FixedTool::new("read", true, "file contents")],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let reply = s.client.prompt(&id, "read it").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(reply["_meta"]["ish"]["stop_reason"], "end_turn");
    assert_eq!(reply["_meta"]["ish"]["event"]["kind"], "turn_end");

    // every update of the turn arrived before the response
    let log = s.client.log();
    let response_at = log
        .iter()
        .position(|l| {
            !l.from_client
                && l.message
                    .get("result")
                    .is_some_and(|r| r.get("stopReason").is_some())
        })
        .unwrap();
    let update_ats: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, l)| l.message["method"] == "session/update")
        .map(|(i, _)| i)
        .collect();
    assert!(!update_ats.is_empty() && update_ats.iter().all(|i| *i < response_at));

    let updates = s.client.updates(&id);
    let kinds = update_kinds(&updates);
    let call_at = kinds
        .iter()
        .position(|k| k == "tool_call")
        .expect("tool_call");
    let done_at = kinds
        .iter()
        .position(|k| k == "tool_call_update")
        .expect("tool_call_update");
    assert!(call_at < done_at);
    assert_eq!(updates[call_at]["toolCallId"], "c1");
    assert_eq!(updates[call_at]["kind"], "read");
    assert_eq!(updates[done_at]["status"], "completed");
    assert_eq!(message_text(&updates), "hello there");
    // usage has no standard form: it travels in _meta.ish
    let ish_events: Vec<Value> = updates
        .iter()
        .flat_map(|u| {
            u["_meta"]["ish"]["ext"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .chain(
            reply["_meta"]["ish"]["ext"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        )
        .collect();
    assert!(
        ish_events.iter().any(|e| e["kind"] == "usage"),
        "{ish_events:?}"
    );
    s.client.finish().await;
}

#[tokio::test]
async fn a_client_that_ignores_meta_and_ish_events_still_completes_the_flow() {
    let s = setup(
        vec![
            response(None, vec![call("c1", "read", json!({"path": "a.txt"}))]),
            response(Some("the answer"), vec![]),
        ],
        vec![FixedTool::new("read", true, "file contents")],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let reply = strip_meta(&s.client.prompt(&id, "go").await.unwrap());
    assert_eq!(reply, json!({"stopReason": "end_turn"}));
    let updates: Vec<Value> = s.client.updates(&id).iter().map(strip_meta).collect();
    let kinds = update_kinds(&updates);
    assert_eq!(kinds.iter().filter(|k| *k == "tool_call").count(), 1);
    assert!(updates
        .iter()
        .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed"));
    assert_eq!(message_text(&updates), "the answer");
    s.client.finish().await;
}

#[tokio::test]
async fn prompt_with_resource_link_and_embedded_resource_reaches_the_model_as_text() {
    let s = setup(vec![response(Some("seen"), vec![])], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let prompt = mapping::blocks_from_parts(&[
        ContentPart::Text {
            text: "please review".into(),
        },
        ContentPart::ResourceLink {
            uri: "file:///work/notes.md".into(),
            name: "notes.md".into(),
            mime_type: Some("text/markdown".into()),
            description: None,
        },
        ContentPart::Resource {
            uri: "file:///work/lib.rs".into(),
            text: Some("fn embedded_marker() {}".into()),
            blob: None,
            mime_type: Some("text/x-rust".into()),
        },
    ]);
    let reply = s
        .client
        .request("session/prompt", json!({"sessionId": id, "prompt": prompt}))
        .await
        .unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    let history = s.model.seen.lock()[0].history.clone();
    assert!(history.contains("please review"));
    assert!(
        history.contains("notes.md") && history.contains("file:///work/notes.md"),
        "{history}"
    );
    assert!(history.contains("fn embedded_marker() {}"), "{history}");
    s.client.finish().await;
}

#[tokio::test]
async fn cancel_mid_turn_answers_cancelled_and_the_next_prompt_runs() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let wait: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![wait],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let turn = s.client.start_prompt(&id, "run it");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    s.client.notify("session/cancel", json!({"sessionId": id}));
    let reply = turn
        .wait()
        .await
        .expect("a cancel is a result, not an error");
    assert_eq!(reply["stopReason"], "cancelled");
    assert_eq!(reply["_meta"]["ish"]["stop_reason"], "cancelled");
    // the session is usable
    let next = s.client.prompt(&id, "again").await.unwrap();
    assert_eq!(next["stopReason"], "end_turn");
    s.client.finish().await;
}

#[tokio::test]
async fn a_cancel_for_an_unknown_session_is_ignored() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    s.client
        .notify("session/cancel", json!({"sessionId": "nope"}));
    s.client
        .notify_unchecked("some/other_notification", json!({}));
    s.client.notify("_ish/unknown_extension", json!({}));
    // the connection still answers
    s.client.new_session(json!([])).await;
    s.client.finish().await;
}

// ----- permissions -----

/// Run a turn in `ask` mode where the model calls `bash` `calls` times; the client answers every
/// request with `option`.
async fn ask_mode_turn(
    option: &'static str,
    calls: usize,
) -> (Setup, Arc<FixedTool>, String, Value) {
    ask_mode_turn_with(select_option(option), calls).await
}

async fn ask_mode_turn_with(
    handler: impl FnMut(&str, &Value) -> Reply + Send + 'static,
    calls: usize,
) -> (Setup, Arc<FixedTool>, String, Value) {
    let bash = FixedTool::new("bash", false, "ran");
    let mut script: Vec<ModelResponse> = (0..calls)
        .map(|n| {
            response(
                None,
                vec![call(
                    &format!("c{}", n + 1),
                    "bash",
                    json!({"command": format!("cmd{n}")}),
                )],
            )
        })
        .collect();
    script.push(response(Some("finished"), vec![]));
    let s = setup(
        script,
        vec![bash.clone() as Arc<dyn ToolBackend>],
        defaults(),
    );
    s.client.set_handler(handler);
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        )
        .await
        .unwrap();
    let reply = s.client.prompt(&id, "go").await.unwrap();
    (s, bash, id, reply)
}

fn bash_calls(bash: &crate::session::tests::FixedTool) -> u64 {
    bash.calls.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn permission_allow_once_runs_the_call_and_asks_again_next_time() {
    let (s, bash, id, reply) = ask_mode_turn("allow_once", 2).await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(bash_calls(&bash), 2);
    let requests = permission_requests(&s.client);
    assert_eq!(requests.len(), 2, "allow_once asks again");
    let first = &requests[0];
    assert_eq!(first["sessionId"], id);
    assert_eq!(first["toolCall"]["toolCallId"], "c1");
    let options: Vec<(&str, &str)> = first["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["optionId"].as_str().unwrap(), o["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(
        options,
        [("allow_once", "allow_once"), ("reject_once", "reject_once"),]
    );
    s.client.finish().await;
}

#[tokio::test]
async fn permission_reject_once_blocks_the_call_and_asks_again() {
    let (s, bash, _, reply) = ask_mode_turn("reject_once", 2).await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(bash_calls(&bash), 0);
    assert_eq!(permission_requests(&s.client).len(), 2);
    s.client.finish().await;
}

/// A rejection answers for its own call alone: the next one is asked about, and runs when it is allowed.
#[tokio::test]
async fn permission_reject_once_and_then_allow_once_run_the_second_call_alone() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    let mut reject = select_option("reject_once");
    let mut allow = select_option("allow_once");
    let handler = move |method: &str, params: &Value| match count
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    {
        0 => reject(method, params),
        _ => allow(method, params),
    };
    let (s, bash, _, reply) = ask_mode_turn_with(handler, 2).await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(bash_calls(&bash), 1);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
    s.client.finish().await;
}

#[tokio::test]
async fn a_dismissed_permission_request_cancels_the_turn() {
    let bash = FixedTool::new("bash", false, "ran");
    let s = setup(
        vec![response(
            None,
            vec![call("c1", "bash", json!({"command": "x"}))],
        )],
        vec![bash.clone() as Arc<dyn ToolBackend>],
        defaults(),
    );
    s.client.set_handler(|method, _| match method {
        "session/request_permission" => Reply::Result(json!({"outcome": {"outcome": "cancelled"}})),
        other => Reply::Error(-32601, other.to_string()),
    });
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        )
        .await
        .unwrap();
    let reply = s.client.prompt(&id, "go").await.unwrap();
    assert_eq!(reply["stopReason"], "cancelled");
    assert_eq!(bash_calls(&bash), 0);
    s.client.finish().await;
}

#[tokio::test]
async fn an_unknown_permission_option_rejects_the_call() {
    let bash = FixedTool::new("bash", false, "ran");
    let model = crate::session::tests::ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "x"}))]),
        response(Some("ok"), vec![]),
    ]);
    let (host, _) = crate::session::tests::host_with(crate::session::tests::TestFactory::new(
        model,
        vec![bash.clone() as Arc<dyn ToolBackend>],
    ));
    let session = host
        .start_session(ish_data_plane::events::SessionOptions {
            mode: Some("ask".into()),
            settings: crate::session::tests::asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let request_id = loop {
        let event = turn.next().await.expect("the stream stays open");
        if event.kind == "permission_requested" {
            break event.payload_str("request_id").unwrap().to_string();
        }
    };
    // an answer naming an option ish never offered: over the protocol the client cannot answer
    // that request again, so the call is rejected
    answer_from_client(
        &session,
        &request_id,
        Ok(json!({"outcome": {"outcome": "selected", "optionId": "maybe"}})),
    );
    assert!(session.pending_permissions().is_empty());
    let end = tokio::time::timeout(WAIT, turn.finish())
        .await
        .expect("the turn goes on without another answer")
        .unwrap();
    assert_eq!(end.payload["stop_reason"], "end_turn");
    assert_eq!(bash_calls(&bash), 0);
}

// ----- mode, config -----

#[tokio::test]
async fn mode_switch_acknowledges_and_sends_current_mode_update() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let result = s
        .client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "readonly"}),
        )
        .await
        .unwrap();
    assert_eq!(result, json!({}));
    s.client
        .wait_until("current_mode_update", |_| {
            s.client.updates(&id).iter().any(|u| {
                u["sessionUpdate"] == "current_mode_update" && u["currentModeId"] == "readonly"
            })
        })
        .await;
    assert_eq!(s.host.session(&id).unwrap().mode().as_str(), "readonly");
    s.client.finish().await;
}

#[tokio::test]
async fn set_config_option_with_a_select_and_a_boolean() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let result = s
        .client
        .request(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "effort", "value": "high"}),
        )
        .await
        .unwrap();
    let effort = result["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "effort")
        .unwrap()
        .clone();
    assert_eq!(effort["currentValue"], "high");
    let result = s
        .client
        .request(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "verbose", "type": "boolean", "value": true}),
        )
        .await
        .unwrap();
    let verbose = result["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "verbose")
        .unwrap()
        .clone();
    // a client that shows no switch gets a choice of two
    assert_eq!(verbose["currentValue"], "on");
    // the change is a core event too: between turns it arrives as `_ish/session_event`
    s.client
        .wait_until("config_changed", |_| {
            s.client
                .session_events(&id)
                .iter()
                .filter(|e| e["kind"] == "config_changed")
                .count()
                == 2
        })
        .await;
    s.client.finish().await;
}

// ----- between-turn events -----

#[tokio::test]
async fn events_between_turns_arrive_as_ish_session_events() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let session = s.host.session(&id).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    s.jobs.started(
        &id,
        JobInfo {
            job_id: "j1".into(),
            pid: child.id() as i64,
            command: "sleep 60".into(),
            started_at: 1,
            state: String::new(),
            exit_code: None,
            tracking: None,
            log_path: None,
        },
    );
    s.client
        .wait_until("background_job_started", |_| {
            s.client
                .session_events(&id)
                .iter()
                .any(|e| e["kind"] == "background_job_started")
        })
        .await;
    session.end_job("j1").await.unwrap();
    s.client
        .wait_until("background_job_ended", |_| {
            s.client
                .session_events(&id)
                .iter()
                .any(|e| e["kind"] == "background_job_ended" && e["payload"]["job_id"] == "j1")
        })
        .await;
    let _ = child.kill();
    let _ = child.wait();
    // each event arrives once
    let events = s.client.session_events(&id);
    let mut sequences: Vec<u64> = events
        .iter()
        .map(|e| e["sequence"].as_u64().unwrap())
        .collect();
    let before = sequences.len();
    sequences.sort_unstable();
    sequences.dedup();
    assert_eq!(sequences.len(), before);
    s.client.finish().await;
}

// ----- session/load -----

fn replay_expectation(history: &[ish_data_plane::events::CoreEvent]) -> (Vec<Value>, Vec<Value>) {
    let mut mapper = Mapper::replay(history);
    let (mut updates, mut extensions) = (Vec::new(), Vec::new());
    for event in history {
        for out in mapper.map(event) {
            match out {
                Outbound::Update(params) => updates.push(params),
                Outbound::Extension(params) => extensions.push(params),
                _ => panic!("nothing was asked"),
            }
        }
    }
    (updates, extensions)
}

#[tokio::test]
async fn session_load_replays_the_history_view_and_never_asks_for_permission() {
    let bash = FixedTool::new("bash", false, "ran");
    let s = setup(
        vec![
            response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
            response(Some("listed"), vec![]),
        ],
        vec![bash as Arc<dyn ToolBackend>],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        )
        .await
        .unwrap();
    assert_eq!(
        s.client.prompt(&id, "list").await.unwrap()["stopReason"],
        "end_turn"
    );
    assert_eq!(permission_requests(&s.client).len(), 1);
    s.client.finish().await;

    // a new connection loads the session
    let second = serve(&s.host, HashMap::new());
    second.initialize(no_caps()).await;
    let loaded = second
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    assert_eq!(loaded["modes"]["currentModeId"], "ask");
    assert!(loaded["configOptions"].is_array());

    assert!(
        second.params_of("session/request_permission").is_empty(),
        "a replay never asks"
    );
    let history = s.host.stored_history(&id).unwrap();
    let (expected_updates, expected_extensions) = replay_expectation(&history);
    assert_eq!(
        second.params_of("session/update"),
        expected_updates,
        "the updates are the stored history view"
    );
    assert_eq!(second.params_of("_ish/session_event"), expected_extensions);

    // the replayed permission is its tool call's update with the recorded outcome
    let permission = expected_updates
        .iter()
        .find(|p| p["update"]["_meta"]["ish"]["permission"].is_object())
        .expect("the recorded permission");
    assert_eq!(permission["update"]["toolCallId"], "c1");
    assert_eq!(
        permission["update"]["_meta"]["ish"]["permission"]["outcome"],
        "allow_once"
    );
    // turn ends and usage have no update: `_ish/session_event`
    let kinds: Vec<&str> = expected_extensions
        .iter()
        .map(|p| p["event"]["kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"turn_end") && kinds.contains(&"usage"),
        "{kinds:?}"
    );
    assert!(update_kinds(
        &expected_updates
            .iter()
            .map(|p| p["update"].clone())
            .collect::<Vec<_>>()
    )
    .contains(&"user_message_chunk".to_string()));

    // every replayed message arrived before the answer
    let log = second.log();
    let answer_at = log
        .iter()
        .position(|l| !l.from_client && l.message["result"]["modes"].is_object())
        .unwrap();
    let last_update_at = log
        .iter()
        .rposition(|l| l.message["method"] == "session/update")
        .unwrap();
    assert!(last_update_at < answer_at);
    second.finish().await;
}

#[tokio::test]
async fn session_load_of_a_session_stored_mid_turn_shows_it_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let id;
    {
        let store = Arc::new(SessionStore::open(&path).unwrap());
        let (host, _) = (
            SessionHost::new(SessionHostConfig {
                store,
                factory: crate::session::tests::TestFactory::new(
                    crate::session::tests::ScriptModel::new(vec![]),
                    vec![],
                ),
                jobs: ProcessJobs::new(),
            }),
            (),
        );
        let session = host.start_session(Default::default()).await.unwrap();
        id = session.id().to_string();
        // the process "dies" mid-turn: a call in flight and a permission request pending
        session.emit_made_up(
            "turn_start",
            json!({"turn_id": "t1", "prompt": [{"type": "text", "text": "do it"}]}),
        );
        session.emit_made_up("token", json!({"text": "partial", "attempt": 1}));
        session.emit_made_up(
            "tool_start",
            json!({"id": "c1", "name": "bash", "kind": "execute", "title": "ls", "arguments": {}, "locations": []}),
        );
        session.emit_made_up(
            "permission_requested",
            json!({"request_id": "r1", "tool_call_id": "c1", "tool": "bash", "arguments": {}, "options": []}),
        );
    }
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&path).unwrap()),
        factory: crate::session::tests::TestFactory::new(
            crate::session::tests::ScriptModel::new(vec![]),
            vec![],
        ),
        jobs: ProcessJobs::new(),
    });
    let client = serve(&host, HashMap::new());
    client.initialize(no_caps()).await;
    client
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    assert!(
        client.params_of("session/request_permission").is_empty(),
        "never a new request"
    );
    let updates = client.updates(&id);
    let failed = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed")
        .expect("the call in flight ended failed");
    assert_eq!(failed["toolCallId"], "c1");
    assert_eq!(failed["_meta"]["ish"]["outcome"], "interrupted");
    assert!(failed["_meta"]["ish"]["event"]["extra"]["status"].is_null());
    // the pending permission shows as its tool call's update with the interrupted outcome
    let permission_update = updates
        .iter()
        .find(|u| u["_meta"]["ish"]["permission"]["outcome"] == "interrupted")
        .expect("the interrupted permission");
    assert_eq!(permission_update["toolCallId"], "c1");
    // the turn end arrives as `_ish/session_event`, not as a prompt response
    let events = client.session_events(&id);
    let turn_end = events
        .iter()
        .find(|e| e["kind"] == "turn_end")
        .expect("turn_end");
    assert_eq!(turn_end["payload"]["stop_reason"], "interrupted");
    // the loaded session continues
    let reply = client.prompt(&id, "again").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    client.finish().await;
}

// ----- stop reasons -----

/// Plan: with `max_turns` 3 the third request carries the summarise instruction, no tool is run
/// from its reply, and that reply's text is the answer, with the stop reason `max_turns`.
#[tokio::test]
async fn a_session_capped_at_three_turns_summarises_and_says_max_turn_requests() {
    let tool = FixedTool::new("read", true, "file contents");
    let read = |id: &str| call(id, "read", json!({"path": "a.txt"}));
    let s = setup(
        vec![
            response(None, vec![read("c1")]),
            response(None, vec![read("c2")]),
            response(Some("summary of the work"), vec![read("c3")]),
        ],
        vec![tool.clone()],
        Options {
            max_turns: 3,
            ..defaults()
        },
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let reply = s.client.prompt(&id, "read it").await.unwrap();
    assert_eq!(reply["stopReason"], "max_turn_requests");
    assert_eq!(reply["_meta"]["ish"]["stop_reason"], "max_turns");
    assert_eq!(tool.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let seen = s.model.seen.lock();
    assert_eq!(seen.len(), 3);
    let told: Vec<bool> = seen
        .iter()
        .map(|request| request.history.contains(crate::replies::TURN_CAP_PROMPT))
        .collect();
    assert_eq!(told, [false, false, true]);
    let said: String = s
        .client
        .updates(&id)
        .iter()
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|update| update["content"]["text"].as_str())
        .collect();
    assert_eq!(said, "summary of the work");
}

#[test]
fn every_core_stop_reason_maps_to_an_acp_stop_reason_or_an_error_with_a_code() {
    type Expected = Result<&'static str, (&'static str, i64)>;
    let table: [(StopReason, Expected); 8] = [
        (StopReason::EndTurn, Ok("end_turn")),
        (StopReason::EmptyFinal, Ok("end_turn")),
        (StopReason::LengthError, Ok("max_tokens")),
        (StopReason::MaxTurns, Ok("max_turn_requests")),
        (StopReason::Cancelled, Ok("cancelled")),
        (StopReason::Refusal, Ok("refusal")),
        (
            StopReason::ContextOverflow,
            Err(("context_overflow", -32603)),
        ),
        (StopReason::Interrupted, Err(("interrupted", -32603))),
    ];
    for (reason, expected) in table {
        let event = ish_data_plane::events::CoreEvent {
            event_id: "s:1".into(),
            session_id: "s".into(),
            sequence: 1,
            kind: "turn_end".into(),
            payload: json!({"turn_id": "t", "stop_reason": reason.as_str()}),
            time_ms: 0,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        match (mapping::prompt_response(&event, vec![]), expected) {
            (Ok(result), Ok(stop)) => {
                assert_eq!(result["stopReason"], stop, "{reason:?}");
                assert_eq!(result["_meta"]["ish"]["stop_reason"], reason.as_str());
            }
            (Err(error), Err((code, jsonrpc))) => {
                assert_eq!(error.code.as_str(), code);
                assert_eq!(error.code.jsonrpc(), jsonrpc);
            }
            (got, want) => panic!("{reason:?}: got {got:?}, wanted {want:?}"),
        }
    }
    let error_event = ish_data_plane::events::CoreEvent {
        event_id: "s:2".into(),
        session_id: "s".into(),
        sequence: 2,
        kind: "turn_end".into(),
        payload: json!({"turn_id": "t", "stop_reason": "error"}),
        time_ms: 0,
        parent_tool_call_id: None,
        child_sequence: None,
    };
    assert_eq!(
        mapping::prompt_response(&error_event, vec![])
            .unwrap_err()
            .code,
        UiErrorCode::ModelFailure
    );
}

/// Run a real turn that blocks in a tool, inject a `turn_end` with `reason` into the session's log
/// (what the engine writes when a turn ends that way) and return what `session/prompt` answered.
async fn prompt_ended_with(reason: &str) -> Result<Value, Value> {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let wait: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![wait],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let session = s.host.session(&id).unwrap();
    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let turn = s.client.start_prompt(&id, "go");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    let log = s.host.stored_events(&id, 0).unwrap();
    let start = log.iter().find(|event| event.kind == "turn_start").unwrap();
    session.emit_made_up(
        "turn_end",
        json!({"turn_id": start.payload["turn_id"], "stop_reason": reason, "message": format!("ended: {reason}")}),
    );
    let answer = turn.wait().await;
    // clean up the real turn: its own end arrives between prompts, as `_ish/session_event`
    session.cancel();
    s.client
        .wait_until("the real turn's end", |_| {
            s.client
                .session_events(&id)
                .iter()
                .any(|e| e["kind"] == "turn_end")
        })
        .await;
    s.client.finish().await;
    answer
}

#[tokio::test]
async fn stop_reasons_over_the_wire_follow_the_mapping_table() {
    for (reason, stop) in [
        ("end_turn", "end_turn"),
        ("empty_final", "end_turn"),
        ("length_error", "max_tokens"),
        ("max_turns", "max_turn_requests"),
        ("cancelled", "cancelled"),
        ("refusal", "refusal"),
    ] {
        let reply = prompt_ended_with(reason)
            .await
            .unwrap_or_else(|e| panic!("{reason}: {e}"));
        assert_eq!(reply["stopReason"], stop, "{reason}");
        // the exact ish reason always travels in `_meta.ish.stop_reason`
        assert_eq!(reply["_meta"]["ish"]["stop_reason"], reason);
    }
    for (reason, code) in [
        ("context_overflow", "context_overflow"),
        ("interrupted", "interrupted"),
        ("error", "model_failure"),
    ] {
        let error = prompt_ended_with(reason).await.unwrap_err();
        assert_eq!(error_code(&error), (-32603, code.to_string()), "{reason}");
        assert_eq!(error["data"]["details"]["stop_reason"], reason);
    }
}

#[tokio::test]
async fn a_failing_model_is_a_model_failure_error_and_the_session_survives() {
    let (client, _host) = serve_model(Arc::new(FailingModel("provider returned 500")));
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let error = client.prompt(&id, "x").await.unwrap_err();
    assert_eq!(error_code(&error), (-32603, "model_failure".to_string()));
    // the turn's start comes with the update that names the session (event 5; 2 lists the commands), and those of its events that no
    // update carried come with the error
    let ext = |of: &Value| -> Vec<(String, u64)> {
        let events = of["ext"].as_array().unwrap().iter();
        let events = events.map(|event| {
            let kind = event["kind"].as_str().unwrap().to_string();
            (kind, event["sequence"].as_u64().unwrap())
        });
        events.collect()
    };
    let updates = client.updates(&id);
    let named = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "session_info_update")
        .unwrap();
    assert_eq!(
        ext(&named["_meta"]["ish"]),
        [
            ("turn_start".to_string(), 3),
            ("checkpoint_created".to_string(), 4)
        ]
    );
    let details = &error["data"]["details"];
    assert_eq!(ext(details), [("error".to_string(), 6)]);
    // the next prompt runs (and fails the same way): the session and the server are alive
    let again = client.prompt(&id, "y").await.unwrap_err();
    assert_eq!(error_code(&again), (-32603, "model_failure".to_string()));
    client.finish().await;
}

/// A real provider client without a key: the turn fails before any request, and the error names the
/// variables that would have supplied it.
#[tokio::test]
async fn a_turn_without_an_api_key_is_an_auth_required_error() {
    let provider = crate::models::ProviderModel::new(
        "openai_chat".into(),
        "m".into(),
        crate::models::config::default_base_url("openai_chat").into(),
        String::new(),
        None,
    );
    let (client, _host) = serve_model(Arc::new(provider));
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let error = client.prompt(&id, "x").await.unwrap_err();
    assert_eq!(error_code(&error), (-32000, "auth_required".to_string()));
    assert_eq!(
        error["data"]["details"]["variables"],
        json!(["OPENAI_API_KEY", "AZURE_AI_KEY"])
    );
    client.finish().await;
}

#[tokio::test]
async fn the_wait_a_provider_asked_for_reaches_the_client() {
    let (client, _host) = serve_model(Arc::new(FailsWith(
        crate::models::ModelError::ProviderResponse {
            status: Some(429),
            message: "HTTP 429".into(),
            retry_after_seconds: Some(120.5),
        },
    )));
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let error = client.prompt(&id, "x").await.unwrap_err();
    assert_eq!(error_code(&error), (-32603, "model_failure".to_string()));
    assert_eq!(error["data"]["details"]["retry_after_seconds"], 120.5);
    client.finish().await;
}

#[tokio::test]
async fn a_context_overflow_is_a_context_overflow_error() {
    let (client, _host) = serve_model(Arc::new(FailsWith(
        crate::models::ModelError::ContextOverflow("too long".into()),
    )));
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let error = client.prompt(&id, "x").await.unwrap_err();
    assert_eq!(error_code(&error), (-32603, "context_overflow".to_string()));
    client.finish().await;
}

// ----- error codes -----

#[tokio::test]
async fn unknown_sessions_answer_session_not_found_everywhere() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let cases = [
        (
            "session/prompt",
            json!({"sessionId": "nope", "prompt": [{"type": "text", "text": "x"}]}),
        ),
        (
            "session/set_mode",
            json!({"sessionId": "nope", "modeId": "ask"}),
        ),
        (
            "session/set_config_option",
            json!({"sessionId": "nope", "configId": "effort", "value": "low"}),
        ),
        (
            "session/load",
            json!({"sessionId": "nope", "cwd": tmp(), "mcpServers": []}),
        ),
    ];
    for (method, params) in cases {
        let error = s.client.request(method, params).await.unwrap_err();
        // ACP: resource not found, with the session id the request named
        assert_eq!(
            error_code(&error),
            (-32002, "session_not_found".to_string()),
            "{method}"
        );
        assert_eq!(error["data"]["sessionId"], "nope", "{method}: {error}");
    }
    s.client.finish().await;
}

#[tokio::test]
async fn unknown_option_and_invalid_option_value() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let unknown = s
        .client
        .request(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "nope", "value": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error_code(&unknown), (-32602, "unknown_option".to_string()));
    let invalid = s
        .client
        .request(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "effort", "value": "extreme"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_code(&invalid),
        (-32602, "invalid_option_value".to_string())
    );
    let bad_mode = s
        .client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "turbo"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_code(&bad_mode),
        (-32602, "invalid_option_value".to_string())
    );
    // nothing changed
    assert_eq!(s.host.session(&id).unwrap().mode().as_str(), "auto");
    s.client.finish().await;
}

#[tokio::test]
async fn an_empty_prompt_and_an_unsupported_block_are_invalid_params_and_a_second_prompt_is_refused(
) {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let wait: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![wait],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let empty = s
        .client
        .request("session/prompt", json!({"sessionId": id, "prompt": []}))
        .await
        .unwrap_err();
    assert_eq!(empty["code"], -32602, "{empty}");
    let audio = s
        .client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(audio["code"], -32602, "{audio}");

    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let first = s.client.start_prompt(&id, "run");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    let second = s.client.prompt(&id, "again").await.unwrap_err();
    assert_eq!(error_code(&second), (-32600, "turn_running".to_string()));
    // controls still work and the first turn is unharmed
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        )
        .await
        .unwrap();
    s.client.notify("session/cancel", json!({"sessionId": id}));
    assert_eq!(first.wait().await.unwrap()["stopReason"], "cancelled");
    s.client.finish().await;
}

#[tokio::test]
async fn protocol_level_errors_keep_json_rpc_codes() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    // unparseable JSON, then a line that is not a JSON-RPC object
    s.client.send_raw("{this is not json");
    s.client.send_raw("[1, 2, 3]");
    s.client.send_raw(r#"{"hello": "world"}"#);
    s.client
        .wait_until("three error responses", |sent| {
            sent.iter()
                .filter(|m| m["id"].is_null() && m["error"].is_object())
                .count()
                == 3
        })
        .await;
    let codes: Vec<i64> = s
        .client
        .sent_by_agent()
        .iter()
        .filter(|m| m["id"].is_null() && m["error"].is_object())
        .map(|m| m["error"]["code"].as_i64().unwrap())
        .collect();
    assert_eq!(codes, [-32700, -32600, -32600]);

    // unknown methods: -32601 for requests (extensions too), ignored as notifications
    let unknown = s
        .client
        .request_unchecked("nope/method", json!({}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], -32601);
    let extension = s
        .client
        .request("_ish/not_a_method", json!({}))
        .await
        .unwrap_err();
    assert_eq!(extension["code"], -32601);

    // parameters that fail the ACP schema: -32602
    for (method, params) in [
        ("initialize", json!({"protocolVersion": "1"})),
        ("session/new", json!({"cwd": 5, "mcpServers": []})),
        ("session/new", json!({"cwd": "/tmp"})),
        // the folder the session would work in is there (ish does not make it)
        (
            "session/new",
            json!({"cwd": std::env::temp_dir().join("ish-no-such-folder").to_string_lossy(), "mcpServers": []}),
        ),
        // ACP: `cwd` is an absolute path
        (
            "session/new",
            json!({"cwd": "some/folder", "mcpServers": []}),
        ),
        ("session/new", json!({"cwd": "", "mcpServers": []})),
        (
            "session/load",
            json!({"sessionId": "x", "cwd": "./here", "mcpServers": []}),
        ),
        (
            "session/prompt",
            json!({"sessionId": "x", "prompt": "hello"}),
        ),
        ("session/set_mode", json!({"sessionId": "x"})),
        (
            "session/set_config_option",
            json!({"sessionId": "x", "configId": "effort", "value": 3}),
        ),
        ("authenticate", json!({})),
    ] {
        let error = s
            .client
            .request_unchecked(method, params.clone())
            .await
            .unwrap_err();
        assert_eq!(error["code"], -32602, "{method} {params}");
    }
    s.client.finish().await;
}

// ----- client capabilities -----

type Recorded = Arc<parking_lot::Mutex<Vec<(String, Value)>>>;

fn recording_handler(
    recorded: Recorded,
    mut answer: impl FnMut(&str, &Value) -> Reply + Send + 'static,
) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    move |method, params| {
        recorded.lock().push((method.to_string(), params.clone()));
        answer(method, params)
    }
}

#[tokio::test]
async fn fs_delegation_sends_the_exact_requests_and_a_client_error_is_an_error() {
    let s = setup(vec![], vec![], defaults());
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, params| match method {
            "fs/read_text_file" if params["path"] == "/work/missing.txt" => {
                Reply::Error(-32002, "no such file".into())
            }
            "fs/read_text_file" => Reply::Result(json!({"content": "line two\nline three"})),
            "fs/write_text_file" => Reply::Result(json!({})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(all_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let backend = s
        .host
        .session(&id)
        .unwrap()
        .client_backend()
        .expect("fs advertised");
    assert!(backend.has_fs() && backend.has_terminal());

    let content = backend
        .read_text_file(&id, "/work/a.txt", Some(2), Some(2))
        .await
        .unwrap();
    assert_eq!(content, "line two\nline three");
    backend
        .write_text_file(&id, "/work/b.txt", "new content")
        .await
        .unwrap();
    let error = backend
        .read_text_file(&id, "/work/missing.txt", None, None)
        .await
        .unwrap_err();
    assert!(error.contains("no such file"), "{error}");

    let calls = recorded.lock().clone();
    assert_eq!(
        calls[0],
        (
            "fs/read_text_file".to_string(),
            json!({"sessionId": id, "path": "/work/a.txt", "line": 2, "limit": 2})
        )
    );
    assert_eq!(
        calls[1],
        (
            "fs/write_text_file".to_string(),
            json!({"sessionId": id, "path": "/work/b.txt", "content": "new content"})
        )
    );
    assert_eq!(
        calls[2].1,
        json!({"sessionId": id, "path": "/work/missing.txt"})
    );
    s.client.finish().await;
}

#[tokio::test]
async fn nothing_is_sent_to_the_client_when_it_did_not_advertise_the_capability() {
    for capabilities in [
        no_caps(),
        json!({"fs": {"readTextFile": true, "writeTextFile": false}}),
        json!({"fs": {"readTextFile": false, "writeTextFile": true}, "terminal": false}),
    ] {
        let s = setup(vec![response(Some("ok"), vec![])], vec![], defaults());
        s.client.initialize(capabilities.clone()).await;
        let id = s.client.new_session(json!([])).await;
        assert!(
            s.host.session(&id).unwrap().client_backend().is_none(),
            "no backend for {capabilities}: ish falls back to its own sandbox"
        );
        s.client.prompt(&id, "go").await.unwrap();
        let methods: Vec<String> = s
            .client
            .sent_by_agent()
            .iter()
            .filter_map(|m| m["method"].as_str().map(str::to_string))
            .filter(|m| m.starts_with("fs/") || m.starts_with("terminal/"))
            .collect();
        assert!(methods.is_empty(), "{methods:?}");
        s.client.finish().await;
    }
}

#[tokio::test]
async fn a_terminal_only_client_gets_terminal_but_not_fs() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(json!({"terminal": true})).await;
    let id = s.client.new_session(json!([])).await;
    let backend = s
        .host
        .session(&id)
        .unwrap()
        .client_backend()
        .expect("terminal advertised");
    assert!(backend.has_terminal() && !backend.has_fs());
    let error = backend
        .read_text_file(&id, "/a", None, None)
        .await
        .unwrap_err();
    assert!(error.contains("did not advertise"), "{error}");
    s.client.finish().await;
}

#[tokio::test]
async fn terminal_delegation_creates_waits_reads_output_and_releases() {
    let s = setup(vec![], vec![], defaults());
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "terminal/create" => Reply::Result(json!({"terminalId": "t1"})),
            "terminal/wait_for_exit" => Reply::Result(json!({"exitCode": 3})),
            "terminal/output" => Reply::Result(
                json!({"output": "hi\n", "truncated": false, "exitStatus": {"exitCode": 3}}),
            ),
            "terminal/release" => Reply::Result(json!({})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(all_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let backend = s.host.session(&id).unwrap().client_backend().unwrap();
    let shown = parking_lot::Mutex::new(Vec::new());
    let outcome = backend
        .run_command(&id, "/bin/bash", "echo hi", Some("/work"), 300.0, &|t| {
            shown.lock().push(t.to_string())
        })
        .await
        .unwrap();
    assert_eq!(
        (
            outcome.output.as_str(),
            outcome.exit_code,
            outcome.timed_out_after
        ),
        ("hi\n", Some(3), None)
    );
    assert_eq!(*shown.lock(), ["t1"]);
    // the release is sent, not waited for
    wait_for_methods(&s.client, &recorded, &["terminal/release"]).await;
    let calls = recorded.lock().clone();
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        [
            "terminal/create",
            "terminal/wait_for_exit",
            "terminal/output",
            "terminal/release"
        ]
    );
    assert_eq!(
        calls[0].1,
        json!({"sessionId": id, "command": "/bin/bash", "args": ["-c", "echo hi"], "cwd": "/work",
               "outputByteLimit": super::client::OUTPUT_BYTE_LIMIT})
    );
    for (_, params) in &calls[1..] {
        assert_eq!(params, &json!({"sessionId": id, "terminalId": "t1"}));
    }
    s.client.finish().await;
}

#[tokio::test]
async fn terminal_timeout_kills_the_command_and_still_releases() {
    let s = setup(vec![], vec![], defaults());
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "terminal/create" => Reply::Result(json!({"terminalId": "t9"})),
            "terminal/wait_for_exit" => Reply::Never,
            "terminal/kill" | "terminal/release" => Reply::Result(json!({})),
            "terminal/output" => Reply::Result(json!({"output": "partial", "truncated": false})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(all_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let backend = s.host.session(&id).unwrap().client_backend().unwrap();
    let outcome = backend
        .run_command(&id, "/bin/bash", "sleep 100", None, 0.1, &|_| {})
        .await
        .unwrap();
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.timed_out_after, Some(0.1));
    assert_eq!(outcome.output, "partial");
    wait_for_methods(&s.client, &recorded, &["terminal/release"]).await;
    let methods: Vec<String> = recorded.lock().iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(
        methods,
        [
            "terminal/create",
            "terminal/wait_for_exit",
            "terminal/kill",
            "terminal/output",
            "terminal/release"
        ]
    );
    s.client.finish().await;
}

// ----- shutdown -----

#[tokio::test]
async fn a_disconnect_cancels_the_running_turn_and_keeps_the_session_and_its_log() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let wait: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![wait],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let _turn = s.client.start_prompt(&id, "run");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    s.client.finish().await;
    let session = s.host.session(&id).expect("the session is still live");
    assert!(!session.is_closed());
    // The disconnect cancels the turn and waits only a moment for it: its end is what is waited for.
    tokio::time::timeout(WAIT, async {
        while session.turn_running() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the cancelled turn ends");
    let events = s.host.stored_events(&id, 0).unwrap();
    let end = events
        .iter()
        .rfind(|e| e.kind == "turn_end")
        .expect("the turn ended");
    assert_eq!(end.payload["stop_reason"], "cancelled");
}

/// In a folder that takes long to list, a disconnect stops the listing after the cancelled command,
/// so the turn's end is recorded by the time the server is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnect_ends_the_listing_of_a_large_folder_and_records_the_turns_end() {
    const FOLDERS: usize = 200;
    let dir = tempfile::tempdir().unwrap();
    let work = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    for at in 0..FOLDERS {
        std::fs::create_dir(work.join(format!("d{at:03}"))).unwrap();
        std::fs::write(work.join(format!("d{at:03}/f")), "f").unwrap();
    }
    let started = Arc::new(tokio::sync::Notify::new());
    let wait: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release: Arc::default(),
    });
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![wait],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let opened = s
        .client
        .request("session/new", json!({"cwd": work, "mcpServers": []}))
        .await
        .expect("session/new");
    let id = opened["sessionId"].as_str().unwrap().to_string();
    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let _turn = s.client.start_prompt(&id, "run");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    let session = s.host.session(&id).expect("the session is live");
    // Once the turn is cancelled each folder takes a while to list, as in a very large tree.
    let cancel = session.turn_cancel().expect("a turn runs");
    let listed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = listed.clone();
    let slow = move |step: &str, _: &std::path::Path| {
        if step == "listing" && cancel.is_cancelled() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    crate::changes::hooks::WITHIN
        .lock()
        .insert(work.clone(), Arc::new(slow));
    s.client.finish().await;
    let events = s.host.stored_events(&id, 0).unwrap();
    crate::changes::hooks::WITHIN.lock().remove(&work);
    let end = events
        .iter()
        .rfind(|e| e.kind == "turn_end")
        .expect("the turn's end is recorded when the server is done");
    assert_eq!(end.payload["stop_reason"], "cancelled");
    let listed = listed.load(std::sync::atomic::Ordering::SeqCst);
    assert!(listed > 0 && listed < FOLDERS / 4, "{listed} folders");
    assert!(events
        .iter()
        .any(|e| e.kind == "warning" && e.payload["code"] == "checkpoint_files_partial"));
}

/// A server that closes its sessions closes those of this connection only: also one that is still being made, not one
/// that was live before, nor one an SDK handle holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnect_closes_the_sessions_the_connection_opened() {
    use crate::session::integrity_tests::{McpStub, OnDelete};
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.close_sessions = Some(WAIT);
    let client = MockClient::start(config);
    client.initialize(no_caps()).await;
    let before = s.host.start_session(Default::default()).await.unwrap();
    let load = |id: String| {
        client.request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
    };
    load(before.id().to_string()).await.unwrap();
    let own = client.new_session(json!([])).await;
    let loaded = client.new_session(json!([])).await;
    s.host.close_session(&loaded).await.unwrap();
    load(loaded.clone()).await.unwrap();
    let held = client.new_session(json!([])).await;
    let _hold = s.host.session(&held).unwrap().hold();
    // An extension request that loads a stored session is still in flight at the disconnect.
    let stored = s.host.start_session(Default::default()).await.unwrap();
    let stored = stored.id().to_string();
    s.host.close_session(&stored).await.unwrap();
    let loading = s.host.hold_load(&stored).await;
    let asking = client.start_request("_ish/session/rules/list", json!({"sessionId": stored}));
    let making = client.start_request(
        "session/new",
        json!({"cwd": tmp(), "mcpServers": [
            {"type": "http", "name": "slow", "url": stub.spec("slow", "127.0.0.1").url, "headers": []}]}),
    );
    while stub.seen("POST initialize") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let releasing = tokio::spawn(async move {
        loop {
            stub.release.notify_waiters();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    // The load goes on once the server has returned, or after a wait that a server which waits
    // for it sits out.
    let (returned, server_returned) = tokio::sync::oneshot::channel::<()>();
    let unblocking = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), server_returned).await;
        drop(loading);
    });
    client.finish().await;
    releasing.abort();
    let _ = returned.send(());
    unblocking.await.unwrap();
    // (A load that nothing waited for ends now.)
    drop(s.host.hold_load(&stored).await);
    drop((making, asking));
    let live: Vec<String> = s
        .host
        .list_sessions()
        .unwrap()
        .into_iter()
        .map(|session| session.session_id)
        .filter(|id| s.host.session(id).is_ok())
        .collect();
    assert_eq!(s.host.list_sessions().unwrap().len(), 6);
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(live.contains(&held) && live.contains(&before.id().to_string()));
    assert!(s.host.session(&own).is_err() && s.host.session(&loaded).is_err());
    assert!(s.host.session(&stored).is_err());
}

/// `initialize` lists an extension request when it works, and only then.
#[tokio::test]
async fn initialize_lists_the_extension_requests_that_work() {
    let s = setup(vec![], vec![], defaults());
    let init = s.client.initialize(no_caps()).await;
    let listed = init["_meta"]["ish"]["methods"].as_array().unwrap().clone();
    assert!(listed.contains(&json!("_ish/session/info")), "{listed:?}");
    let parts = json!([{"type": "text", "text": "a"}]);
    for name in ish_data_plane::acp::method::ISH_REQUESTS {
        let id = s.client.new_session(json!([])).await;
        // enough for each request that has no body yet to be read
        let mut params = match *name {
            "_ish/session/queue/add" => json!({"parts": parts}),
            "_ish/session/queue/update" => json!({"message_id": "m", "parts": parts}),
            "_ish/session/queue/remove" => json!({"message_id": "m"}),
            "_ish/session/rules/remove" => json!({"rule_id": "r"}),
            "_ish/session/trust/set" => {
                json!({"path": "/", "decision": "trusted", "content_hash": "h"})
            }
            "_ish/session/folders/add" | "_ish/session/folders/remove" => json!({"path": "/"}),
            "_ish/session/plan/answer" => json!({"request_id": "p", "decision": "approved"}),
            "_ish/session/checkpoints/preview" | "_ish/session/checkpoints/restore" => {
                json!({"checkpoint_id": "c", "restore": "files"})
            }
            "_ish/session/jobs/end" | "_ish/session/jobs/output" => json!({"job_id": "j"}),
            "_ish/session/search" => json!({"query": "a"}),
            _ => json!({}),
        };
        if *name != "_ish/session/search" {
            params["sessionId"] = json!(id);
        }
        let answer = s.client.request(name, params).await;
        let not_built =
            matches!(&answer, Err(error) if error["data"]["details"]["reason"] == "not_built");
        assert_eq!(
            listed.contains(&json!(name)),
            !not_built,
            "{name}: {answer:?}"
        );
    }
}

/// Deletes sent as the last thing before the client leaves run to their end, whatever the server does
/// with its sessions then.
#[tokio::test]
async fn deletes_sent_right_before_the_client_leaves_are_carried_out() {
    for close_sessions in [None, Some(WAIT)] {
        let s = setup(vec![], vec![], defaults());
        let mut config = AcpServerConfig::new(s.host.clone());
        config.close_sessions = close_sessions;
        let client = MockClient::start(config);
        client.initialize(no_caps()).await;
        let mut ids = Vec::new();
        for _ in 0..30 {
            ids.push(client.new_session(json!([])).await);
        }
        let sent = ids.iter();
        let sent: Vec<_> = sent
            .map(|id| client.start_request("session/delete", json!({"sessionId": id})))
            .collect();
        client.finish().await;
        drop(sent);
        let gone = async {
            while !s.host.list_sessions().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(WAIT, gone)
            .await
            .expect("every session is deleted");
    }
}

// ----- end to end -----

#[tokio::test]
async fn end_to_end_new_prompt_with_tool_permission_cancel_and_load() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    // the first call goes straight through; the second blocks until the turn is cancelled
    release.notify_one();
    let bash: Arc<dyn ToolBackend> = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let s = setup(
        vec![
            response(None, vec![call("c1", "bash", json!({"command": "build"}))]),
            response(Some("build finished"), vec![]),
            response(None, vec![call("c2", "bash", json!({"command": "serve"}))]),
        ],
        vec![bash, FixedTool::new("read", true, "data")],
        defaults(),
    );
    let init = s.client.initialize(no_caps()).await;
    assert_eq!(init["protocolVersion"], 1);
    let id = s.client.new_session(json!([])).await;

    // turn 1: ask mode, the tool call pauses for permission inside the stream
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        )
        .await
        .unwrap();
    let first = s.client.prompt(&id, "build it").await.unwrap();
    assert_eq!(first["stopReason"], "end_turn");
    assert_eq!(permission_requests(&s.client).len(), 1);
    assert_eq!(message_text(&s.client.updates(&id)), "build finished");

    // turn 2: auto mode, cancelled while the tool runs
    s.client
        .request(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "auto"}),
        )
        .await
        .unwrap();
    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let second = s.client.start_prompt(&id, "serve it");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the second call started");
    s.client.notify("session/cancel", json!({"sessionId": id}));
    assert_eq!(second.wait().await.unwrap()["stopReason"], "cancelled");

    // load into a second connection: the replay is the stored history view
    let second_client = serve(&s.host, HashMap::new());
    second_client.initialize(no_caps()).await;
    let loaded = second_client
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    assert_eq!(loaded["modes"]["currentModeId"], "auto");
    let history = s.host.stored_history(&id).unwrap();
    let (expected_updates, expected_extensions) = replay_expectation(&history);
    assert_eq!(second_client.params_of("session/update"), expected_updates);
    assert_eq!(
        second_client.params_of("_ish/session_event"),
        expected_extensions
    );
    let ends: Vec<&str> = expected_extensions
        .iter()
        .filter(|p| p["event"]["kind"] == "turn_end")
        .map(|p| p["event"]["payload"]["stop_reason"].as_str().unwrap())
        .collect();
    assert_eq!(ends, ["end_turn", "cancelled"]);
    assert!(second_client
        .params_of("session/request_permission")
        .is_empty());
    second_client.finish().await;
    s.client.finish().await;
}

// ----- the transport -----

/// A writer whose every write fails, like stdout whose reader went away.
struct BrokenWriter;

impl tokio::io::AsyncWrite for BrokenWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn the_server_ends_when_its_output_breaks_while_its_input_stays_open() {
    use tokio::io::AsyncWriteExt;
    let s = setup(vec![], vec![], defaults());
    let config = super::AcpServerConfig::new(s.host.clone());
    let (mut client, server_input) = tokio::io::duplex(64 * 1024);
    client
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}\n",
        )
        .await
        .unwrap();
    // `client` stays open: the input never ends
    let served = tokio::time::timeout(
        Duration::from_secs(10),
        super::serve_acp(server_input, BrokenWriter, config),
    )
    .await
    .expect("serve_acp returned once its output broke");
    assert!(served.is_err(), "the broken output is the error");
    drop(client);
    s.client.finish().await;
}

/// What is still to be said to a client that left has nobody to read it: no error. Also when the
/// output is found broken before the end of the input is.
#[tokio::test]
async fn a_client_that_closed_both_ends_is_no_error() {
    let request = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}\n";
    let s = setup(vec![], vec![], defaults());
    for _ in 0..20 {
        let config = super::AcpServerConfig::new(s.host.clone());
        let served = tokio::time::timeout(
            Duration::from_secs(10),
            super::serve_acp(&request[..], BrokenWriter, config),
        )
        .await
        .expect("serve_acp returned");
        assert!(served.is_ok(), "{served:?}");
    }
    s.client.finish().await;
}

// ----- delegation follows the tool's own rules; terminals; paths; subagents; images -----

/// A folder of its own under the temp folder (a workspace `ws` in it), removed at the end.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ish-acp-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(path.join("ws")).unwrap();
        Self(path)
    }

    /// The workspace, as the sandbox resolves it (symlinks such as macOS's `/var` followed).
    fn ws(&self) -> std::path::PathBuf {
        ish_data_plane::paths::canonicalize(self.0.join("ws")).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// ish's own coding tools over `dir`'s workspace, their stored outputs in `dir/out`.
fn coding_tools(dir: &Scratch, default_timeout: Option<f64>) -> Vec<Arc<dyn ToolBackend>> {
    let sandbox = ish_caps::LocalSandbox::new(&dir.ws().to_string_lossy())
        .with_output_dir(dir.0.join("out"))
        .with_command_defaults(ish_caps::SandboxCommandDefaults {
            default_timeout,
            ..Default::default()
        });
    sandbox
        .coding_tools(&ish_caps::ToolSelection::default())
        .tools
}

/// Make `link` lead to the folder `target`: a symbolic link, or on Windows a junction (which,
/// unlike a symbolic link there, any user may create).
fn link_to_folder(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed: {made:?}");
    }
}

async fn new_session_in(client: &MockClient, cwd: &std::path::Path) -> String {
    let result = client
        .request(
            "session/new",
            json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
        )
        .await
        .expect("session/new");
    result["sessionId"].as_str().unwrap().to_string()
}

/// The `rawOutput` of the last update of tool call `id`.
fn raw_output(client: &MockClient, session: &str, id: &str) -> String {
    client
        .updates(session)
        .iter()
        .rfind(|u| u["toolCallId"] == id && u.get("rawOutput").is_some())
        .and_then(|u| u["rawOutput"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no result for {id}"))
}

fn recorded_methods(recorded: &Recorded) -> Vec<String> {
    recorded.lock().iter().map(|(m, _)| m.clone()).collect()
}

#[tokio::test]
async fn delegated_file_calls_reach_the_client_only_for_paths_the_tools_accept() {
    let dir = Scratch::new("fs-rule");
    let ws = dir.ws();
    std::fs::create_dir_all(dir.0.join("outside")).unwrap();
    std::fs::write(dir.0.join("outside").join("secret.txt"), "TOP-SECRET-TEXT").unwrap();
    let outside = ish_data_plane::paths::canonicalize(dir.0.join("outside")).unwrap();
    std::fs::create_dir_all(dir.0.join("out")).unwrap();
    let stored = dir.0.join("out").join("bash-1.out");
    std::fs::write(&stored, "stored output").unwrap();
    // a link in the workspace that leads out of it
    link_to_folder(&dir.0.join("outside"), &ws.join("link"));
    let secret = outside.join("secret.txt").to_string_lossy().into_owned();
    let mut refused = vec![
        ("up", "read", json!({"path": "../outside/secret.txt"})),
        ("abs", "read", json!({"path": secret})),
        (
            "w-out",
            "write",
            json!({"path": outside.join("new.txt").to_string_lossy(), "content": "x"}),
        ),
        (
            "e-out",
            "edit",
            json!({"path": secret, "old_string": "TOP", "new_string": "BOTTOM"}),
        ),
    ];
    refused.push(("link", "read", json!({"path": "link/secret.txt"})));
    refused.push((
        "w-link",
        "write",
        json!({"path": "link/new.txt", "content": "x"}),
    ));
    let mut script = vec![response(
        None,
        vec![call("in", "read", json!({"path": "inside.txt"}))],
    )];
    script.extend(
        refused
            .iter()
            .map(|(id, tool, arguments)| response(None, vec![call(id, tool, arguments.clone())])),
    );
    script.extend([
        response(
            None,
            vec![call(
                "w-in",
                "write",
                json!({"path": "made.txt", "content": "m"}),
            )],
        ),
        // a stored full output lies in ish's own folder: the local tool reads it
        response(
            None,
            vec![call(
                "stored",
                "read",
                json!({"path": stored.to_string_lossy()}),
            )],
        ),
        response(Some("done"), vec![]),
    ]);
    let tools = coding_tools(&dir, None);
    let options = Options {
        max_turns: script.len(),
        ..defaults()
    };
    let s = setup(script, tools.clone(), options);
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "fs/read_text_file" => Reply::Result(json!({"content": "from the editor"})),
            "fs/write_text_file" => Reply::Result(json!({})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client
        .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
        .await;
    let id = new_session_in(&s.client, &ws).await;
    s.client.prompt(&id, "go").await.unwrap();
    let paths: Vec<(String, String)> = recorded
        .lock()
        .iter()
        .map(|(m, p)| (m.clone(), p["path"].as_str().unwrap_or("").to_string()))
        .collect();
    assert_eq!(
        paths,
        [
            (
                "fs/read_text_file".to_string(),
                ws.join("inside.txt").to_string_lossy().into_owned()
            ),
            (
                "fs/write_text_file".to_string(),
                ws.join("made.txt").to_string_lossy().into_owned()
            ),
        ]
    );
    assert!(raw_output(&s.client, &id, "in").contains("from the editor"));
    // each refusal is the local tool's own, word for word, and nothing of the file is shown
    for (call_id, tool, arguments) in &refused {
        let result = raw_output(&s.client, &id, call_id);
        let local = tools
            .iter()
            .find(|candidate| candidate.name() == *tool)
            .unwrap()
            .call(arguments.clone())
            .await
            .expect_err("the local tool refuses the path");
        // (the loop puts its "Error executing tool" in front of a tool's error)
        assert_eq!(
            result,
            format!("Error executing tool '{tool}': {local}"),
            "{call_id}"
        );
        assert!(result.contains("Access denied"), "{call_id}: {result}");
        assert!(!result.contains("TOP-SECRET-TEXT"), "{call_id}: {result}");
    }
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "TOP-SECRET-TEXT"
    );
    assert!(!outside.join("new.txt").exists());
    // nothing sent to the client holds the refused file's content
    assert!(s
        .client
        .sent_by_agent()
        .iter()
        .all(|m| !m.to_string().contains("TOP-SECRET-TEXT")));
    assert!(raw_output(&s.client, &id, "stored").contains("stored output"));
    s.client.finish().await;
}

/// A client terminal whose command never exits: create, then a wait that is never answered.
fn hanging_terminal(recorded: Recorded) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    recording_handler(recorded, |method, _| match method {
        "terminal/create" => Reply::Result(json!({"terminalId": "t1"})),
        "terminal/wait_for_exit" => Reply::Never,
        "terminal/kill" | "terminal/release" => Reply::Result(json!({})),
        "terminal/output" => Reply::Result(json!({"output": "", "truncated": false})),
        other => Reply::Error(-32601, other.to_string()),
    })
}

async fn wait_for_methods(client: &MockClient, recorded: &Recorded, wanted: &[&str]) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let methods = recorded_methods(recorded);
        if wanted.iter().all(|w| methods.iter().any(|m| m == w)) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {wanted:?}; the client got {methods:?}; the agent sent {:#?}",
            client.sent_by_agent()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_cancelled_or_closed_delegated_command_is_killed_and_its_terminal_released() {
    let dir = Scratch::new("cancel-terminal");
    let ws = dir.ws();
    for stop in ["session/cancel", "session/close"] {
        let s = setup(
            vec![response(
                None,
                vec![call(
                    "b1",
                    "bash",
                    json!({"command": "npm test -- --watch"}),
                )],
            )],
            vec![crate::session::tests::FixedTool::new(
                "bash", false, "LOCAL",
            )],
            defaults(),
        );
        let recorded: Recorded = Default::default();
        s.client.set_handler(hanging_terminal(recorded.clone()));
        s.client.initialize(json!({"terminal": true})).await;
        let id = new_session_in(&s.client, &ws).await;
        let turn = s.client.start_prompt(&id, "watch");
        wait_for_methods(&s.client, &recorded, &["terminal/wait_for_exit"]).await;
        // the command runs with the local `bash` tool's shell, and the call shows its terminal
        let create = recorded.lock()[0].1.clone();
        assert_eq!(
            create["command"],
            ish_caps::shell::resolve_shell().to_string_lossy().as_ref()
        );
        assert_eq!(create["args"], json!(["-c", "npm test -- --watch"]));
        assert_eq!(create["cwd"], ws.to_string_lossy().as_ref());
        let terminal = json!([{"type": "terminal", "terminalId": "t1"}]);
        s.client
            .wait_until("the call shows its terminal", |sent| {
                sent.iter().any(|m| {
                    m["params"]["update"]["toolCallId"] == "b1"
                        && m["params"]["update"]["content"] == terminal
                })
            })
            .await;
        if stop == "session/cancel" {
            s.client.notify(stop, json!({"sessionId": id}));
        } else {
            s.client
                .request(stop, json!({"sessionId": id}))
                .await
                .unwrap();
        }
        let answer = turn.wait().await.unwrap();
        assert_eq!(answer["stopReason"], "cancelled", "{stop}");
        wait_for_methods(&s.client, &recorded, &["terminal/kill", "terminal/release"]).await;
        let methods = recorded_methods(&recorded);
        let kill = methods.iter().position(|m| m == "terminal/kill").unwrap();
        let release = methods
            .iter()
            .position(|m| m == "terminal/release")
            .unwrap();
        assert!(kill < release, "{methods:?}");
        for (_, params) in &recorded.lock()[1..] {
            assert_eq!(params, &json!({"sessionId": id, "terminalId": "t1"}));
        }
        // the call's end no longer names the terminal, which is being released: it says in
        // text how the call ended
        let end = s
            .client
            .updates(&id)
            .into_iter()
            .rfind(|u| u["toolCallId"] == "b1")
            .unwrap();
        let content = end["content"].as_array().unwrap();
        assert!(content.iter().all(|c| c["type"] != "terminal"), "{end}");
        assert_eq!(
            content[0]["content"]["text"],
            crate::history_shape::UNFINISHED_CALL_RESULT
        );
        s.client.finish().await;
    }
}

#[tokio::test]
async fn a_delegated_command_has_the_local_tools_default_timeout_and_output_cap() {
    let dir = Scratch::new("limits");
    let ws = dir.ws();
    let long: String = (0..2_000).map(|i| format!("line {i:05}\n")).collect();
    let script = vec![
        response(
            None,
            vec![call("long", "bash", json!({"command": "print"}))],
        ),
        response(None, vec![call("hang", "bash", json!({"command": "hang"}))]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, Some(0.3)), unconfined());
    let recorded: Recorded = Default::default();
    let output = long.clone();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        move |method, params| match method {
            "terminal/create" => {
                let id = if params["args"][1] == "print" {
                    "t-long"
                } else {
                    "t-hang"
                };
                Reply::Result(json!({"terminalId": id}))
            }
            "terminal/wait_for_exit" if params["terminalId"] == "t-long" => {
                Reply::Result(json!({"exitCode": 0}))
            }
            "terminal/wait_for_exit" => Reply::Never,
            "terminal/output" if params["terminalId"] == "t-long" => {
                Reply::Result(json!({"output": output, "truncated": false}))
            }
            "terminal/output" => Reply::Result(json!({"output": "so far", "truncated": false})),
            "terminal/kill" | "terminal/release" => Reply::Result(json!({})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(json!({"terminal": true})).await;
    let id = new_session_in(&s.client, &ws).await;
    s.client.prompt(&id, "go").await.unwrap();
    let creates: Vec<Value> = recorded
        .lock()
        .iter()
        .filter(|(m, _)| m == "terminal/create")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(creates.len(), 2);
    for create in &creates {
        assert_eq!(create["outputByteLimit"], super::client::OUTPUT_BYTE_LIMIT);
        assert_eq!(create["cwd"], ws.to_string_lossy().as_ref());
    }
    // over 12,000 characters: the head and tail, and the whole output stored where the local tool keeps it
    let capped = raw_output(&s.client, &id, "long");
    assert!(capped.chars().count() < long.chars().count(), "{capped}");
    assert!(capped.starts_with("line 00000"), "{capped}");
    assert!(capped.contains("line 01999"), "{capped}");
    let path = capped
        .split("full output: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no stored output in {capped}"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), long);
    // no timeout asked for: the sandbox's default stops it, and the terminal is still released
    let stopped = raw_output(&s.client, &id, "hang");
    assert!(stopped.starts_with("so far"), "{stopped}");
    assert!(stopped.contains("timed out after 0.3 s"), "{stopped}");
    let methods = recorded_methods(&recorded);
    assert_eq!(
        methods.iter().filter(|m| *m == "terminal/kill").count(),
        1,
        "{methods:?}"
    );
    assert_eq!(
        methods.iter().filter(|m| *m == "terminal/release").count(),
        2,
        "{methods:?}"
    );
    s.client.finish().await;
}

#[tokio::test]
async fn a_command_the_client_cannot_start_runs_with_the_local_tool() {
    let dir = Scratch::new("no-terminal");
    let ws = dir.ws();
    let script = vec![
        response(
            None,
            vec![call(
                "c1",
                "bash",
                json!({"command": "echo local-ran > made.txt && echo printed"}),
            )],
        ),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), unconfined());
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "terminal/create" => Reply::Error(-32603, "spawn failed: no such program".into()),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(json!({"terminal": true})).await;
    let id = new_session_in(&s.client, &ws).await;
    s.client.prompt(&id, "go").await.unwrap();
    // the client was asked once, with the shell the local tool uses, and for nothing else
    let calls = recorded.lock().clone();
    assert_eq!(recorded_methods(&recorded), ["terminal/create"]);
    let shell = ish_caps::shell::resolve_shell();
    assert_eq!(calls[0].1["command"], shell.to_string_lossy().as_ref());
    assert!(std::path::Path::new(calls[0].1["command"].as_str().unwrap()).is_absolute());
    // the command ran here, once, and the call ends as a local call does
    assert_eq!(
        std::fs::read_to_string(ws.join("made.txt")).unwrap().trim(),
        "local-ran"
    );
    assert!(raw_output(&s.client, &id, "c1").contains("printed"));
    let end = s
        .client
        .updates(&id)
        .into_iter()
        .rfind(|u| u["toolCallId"] == "c1")
        .unwrap();
    assert_eq!(end["status"], "completed", "{end}");
    assert!(
        s.client
            .updates(&id)
            .iter()
            .all(|u| !u.to_string().contains("\"terminal\"")),
        "no terminal is shown for a command that ran locally"
    );
    // and the session says why it did not run in the client's terminal
    let warnings: Vec<Value> = s
        .host
        .stored_events(&id, 0)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "warning")
        .map(|event| event.payload)
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["code"], "client_terminal_not_started");
    assert!(
        warnings[0]["message"]
            .as_str()
            .unwrap()
            .contains("spawn failed: no such program"),
        "{warnings:?}"
    );
    s.client.finish().await;
}

#[tokio::test]
async fn tool_call_locations_and_diff_paths_are_absolute() {
    let dir = Scratch::new("paths");
    let ws = dir.ws();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src").join("f.txt"), "before").unwrap();
    let s = setup(
        vec![
            response(
                None,
                vec![call(
                    "e",
                    "edit",
                    json!({"path": "src/./sub/../f.txt", "old_string": "before", "new_string": "after"}),
                )],
            ),
            response(Some("done"), vec![]),
        ],
        coding_tools(&dir, None),
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = new_session_in(&s.client, &ws).await;
    s.client.prompt(&id, "edit").await.unwrap();
    let expected = ws.join("src").join("f.txt").to_string_lossy().into_owned();
    let updates = s.client.updates(&id);
    let start = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call" && u["toolCallId"] == "e")
        .unwrap();
    assert_eq!(start["locations"][0]["path"], expected.as_str(), "{start}");
    let end = updates.iter().rfind(|u| u["toolCallId"] == "e").unwrap();
    assert_eq!(end["locations"][0]["path"], expected.as_str(), "{end}");
    let diff = end["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "diff")
        .unwrap_or_else(|| panic!("no diff in {end}"));
    assert_eq!(diff["path"], expected.as_str());
    assert_eq!(diff["newText"], "after");
    s.client.finish().await;
}

/// A tool that forwards a subagent's thought and text into the session under its own call, as a
/// child run does, giving way between chunks so two of them interleave.
struct ChildTool;

#[async_trait::async_trait]
impl ToolBackend for ChildTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        "runs a subagent"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        let call_id = crate::subagents::CURRENT_CALL
            .try_with(|scope| scope.call_id.clone())
            .map_err(|_| "no call id".to_string())?;
        for (kind, text) in [
            ("thought", format!("child {call_id} thinks")),
            ("token", format!("child {call_id} says ")),
            ("token", "hi".to_string()),
        ] {
            let _ = crate::session::forward_child_event(
                &call_id,
                crate::types::StreamEvent {
                    event_type: kind.into(),
                    data: json!(text),
                    ..Default::default()
                },
            );
            tokio::task::yield_now().await;
        }
        Ok(format!("the answer of {call_id}"))
    }
    fn read_only(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_subagents_text_is_content_of_its_tool_call_and_never_the_agents_own_message() {
    let s = setup(
        vec![
            response(
                None,
                vec![
                    call("sub-1", "task", json!({})),
                    call("sub-2", "task", json!({})),
                ],
            ),
            response(Some("parent reply"), vec![]),
        ],
        vec![Arc::new(ChildTool)],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client.prompt(&id, "delegate").await.unwrap();
    let texts = |update: &Value| -> Vec<String> {
        update["content"]
            .as_array()
            .unwrap_or_else(|| panic!("no content in {update}"))
            .iter()
            .map(|item| item["content"]["text"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let check = |updates: &[Value]| {
        let chunks: Vec<&Value> = updates
            .iter()
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_thought_chunk")
                )
            })
            .collect();
        assert!(
            chunks.iter().all(|c| !c["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("child")),
            "{chunks:#?}"
        );
        assert_eq!(message_text(updates), "parent reply");
        for call_id in ["sub-1", "sub-2"] {
            // while it runs, the call shows what its own subagent thought and said so far ...
            let running: Vec<&Value> = updates
                .iter()
                .filter(|u| {
                    u["sessionUpdate"] == "tool_call_update"
                        && u["toolCallId"] == call_id
                        && u.get("status").is_none()
                })
                .collect();
            // (the last letter of the thought came by itself: a secret can begin with it)
            assert_eq!(running.len(), 4, "{call_id}: {running:#?}");
            assert_eq!(
                texts(running[3]),
                [
                    format!("child {call_id} thinks"),
                    format!("child {call_id} says hi")
                ]
            );
            for update in &running {
                assert_eq!(
                    update["_meta"]["ish"]["event"]["parent_tool_call_id"], call_id,
                    "{update}"
                );
            }
            // ... and its end shows the result
            let end = updates
                .iter()
                .rfind(|u| u["toolCallId"] == call_id)
                .unwrap();
            assert_eq!(end["status"], "completed", "{end}");
            assert_eq!(texts(end), [format!("the answer of {call_id}")]);
        }
    };
    check(&s.client.updates(&id));
    // a replay shows them the same way
    let replay = serve(&s.host, HashMap::new());
    replay.initialize(no_caps()).await;
    replay
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    check(&replay.updates(&id));
    replay.finish().await;
    s.client.finish().await;
}

/// What [`SteppedChild`] does next.
enum Step {
    Token,
    /// A subagent event with no standard ACP form: it waits to ride on the next update.
    Warning,
    End,
}

/// A subagent tool that forwards one event per step the test sends and counts them.
struct SteppedChild {
    steps: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Step>>,
    emitted: tokio::sync::watch::Sender<u64>,
}

#[async_trait::async_trait]
impl ToolBackend for SteppedChild {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        "runs a subagent"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        let call_id = crate::subagents::CURRENT_CALL
            .try_with(|scope| scope.call_id.clone())
            .map_err(|_| "no call id".to_string())?;
        let mut steps = self.steps.lock().await;
        let mut count = 0;
        while let Some(step) = steps.recv().await {
            let (kind, data) = match step {
                Step::Token => ("token", json!(format!("t{count} "))),
                Step::Warning => ("warning", json!({"code": "test", "message": "a note"})),
                Step::End => break,
            };
            let _ = crate::session::forward_child_event(
                &call_id,
                crate::types::StreamEvent {
                    event_type: kind.into(),
                    data,
                    ..Default::default()
                },
            );
            count += 1;
            self.emitted.send_replace(count);
        }
        Ok("done".into())
    }
    fn read_only(&self) -> bool {
        true
    }
}

/// Wait until [`SteppedChild`] has forwarded `wanted` events.
async fn forwarded(count: &mut tokio::sync::watch::Receiver<u64>, wanted: u64) {
    tokio::time::timeout(WAIT, count.wait_for(|n| *n >= wanted))
        .await
        .expect("the tool did not forward its events")
        .expect("the tool is gone");
}

/// The sequences of the core events one agent message carries, in the order it carries them.
fn sequences_in(message: &Value) -> Vec<u64> {
    let ish = match message["method"].as_str() {
        Some("session/update") => &message["params"]["update"]["_meta"]["ish"],
        Some("_ish/session_event") => {
            return message["params"]["event"]["sequence"]
                .as_u64()
                .into_iter()
                .collect()
        }
        _ => &message["result"]["_meta"]["ish"],
    };
    let mut out: Vec<u64> = ish["ext"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| event["sequence"].as_u64())
        .collect();
    out.extend(ish["event"]["sequence"].as_u64());
    out
}

/// A load's replay reads the log up to the event it starts after, not to the end of a log that
/// grows as fast as it is read: here the subagent logs an event before every page that is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_is_answered_while_the_log_grows_with_every_page_read() {
    const GIVE_UP: u64 = 2000;
    let (steps, queue) = tokio::sync::mpsc::unbounded_channel();
    let (emitted, mut count) = tokio::sync::watch::channel(0u64);
    let s = setup(
        vec![
            response(None, vec![call("sub", "task", json!({}))]),
            response(Some("parent reply"), vec![]),
        ],
        vec![Arc::new(SteppedChild {
            steps: tokio::sync::Mutex::new(queue),
            emitted,
        })],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let prompt = s.client.start_prompt(&id, "delegate");
    steps.send(Step::Token).ok();
    forwarded(&mut count, 1).await;
    let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (grow, child, grown) = (reads.clone(), steps.clone(), count.clone());
    s.host.on_stored_page(Some(Box::new(move || {
        if grow.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= GIVE_UP {
            return;
        }
        // (the worker is handed on: the subagent's task may be next in its queue)
        tokio::task::block_in_place(|| {
            let before = *grown.borrow();
            child.send(Step::Token).ok();
            let started = std::time::Instant::now();
            while *grown.borrow() == before {
                assert!(started.elapsed() < WAIT, "the subagent logged nothing");
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    })));
    let load = s.client.start_request(
        "session/load",
        json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
    );
    load.wait().await.unwrap();
    s.host.on_stored_page(None);
    let reads = reads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(reads > 0 && reads < 10, "pages read: {reads}");
    steps.send(Step::End).ok();
    assert_eq!(prompt.wait().await.unwrap()["stopReason"], "end_turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_during_a_running_turn_replays_then_follows_with_every_event_once_and_in_order() {
    let (steps, queue) = tokio::sync::mpsc::unbounded_channel();
    let (emitted, mut count) = tokio::sync::watch::channel(0u64);
    let s = setup(
        vec![
            response(None, vec![call("sub", "task", json!({}))]),
            response(Some("parent reply"), vec![]),
        ],
        vec![Arc::new(SteppedChild {
            steps: tokio::sync::Mutex::new(queue),
            emitted,
        })],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let prompt = s.client.start_prompt(&id, "delegate");
    // the turn is running: three chunks are on the wire ...
    for _ in 0..3 {
        steps.send(Step::Token).ok();
    }
    forwarded(&mut count, 3).await;
    s.client
        .wait_until("three subagent chunks", |sent| {
            sent.iter()
                .filter(|m| m["params"]["update"]["toolCallId"] == "sub")
                .filter(|m| m["params"]["update"].get("status").is_none())
                .count()
                == 3
        })
        .await;
    // ... and one event is in the log with nothing on the wire for it yet
    steps.send(Step::Warning).ok();
    forwarded(&mut count, 4).await;
    // the load, while the subagent keeps talking
    let load = s.client.start_request(
        "session/load",
        json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
    );
    for _ in 0..40 {
        steps.send(Step::Token).ok();
    }
    let state = load.wait().await.unwrap();
    assert_eq!(state["modes"]["currentModeId"], "auto");
    for _ in 0..3 {
        steps.send(Step::Token).ok();
    }
    forwarded(&mut count, 47).await;
    steps.send(Step::End).ok();
    let answer = prompt.wait().await.unwrap();
    assert_eq!(answer["stopReason"], "end_turn");

    // the wire: [live][replay][load response][live ... the prompt's response]. The replay starts
    // at the log's first event again, somewhere after the load request (events the pump sent
    // before the server took the request are still on the wire after it).
    let stored: Vec<u64> = s
        .host
        .stored_events(&id, 0)
        .unwrap()
        .iter()
        .map(|event| event.sequence)
        .collect();
    let log = s.client.log();
    let asked = log
        .iter()
        .position(|entry| entry.from_client && entry.message["method"] == "session/load")
        .unwrap();
    let request = log[asked].message["id"].clone();
    let answered = log
        .iter()
        .position(|entry| !entry.from_client && entry.message["id"] == request)
        .unwrap();
    let restart = (asked..answered)
        .find(|at| {
            !log[*at].from_client && sequences_in(&log[*at].message).first() == stored.first()
        })
        .expect("no replay between the load and its response");
    let carried = |range: std::ops::Range<usize>| -> Vec<u64> {
        log[range]
            .iter()
            .filter(|entry| !entry.from_client)
            .flat_map(|entry| sequences_in(&entry.message))
            .collect()
    };
    let (before, replayed, live) = (
        carried(0..restart),
        carried(restart..answered),
        carried(answered..log.len()),
    );
    let end = *replayed.last().expect("the load replayed nothing");
    // the replay is the log up to one event, each event once and in order ...
    let (head, tail): (Vec<u64>, Vec<u64>) = stored.iter().partition(|sequence| **sequence <= end);
    assert_eq!(replayed, head, "the replay is not the log up to {end}");
    // ... it holds everything the client was sent before ...
    assert!(before.iter().all(|sequence| *sequence <= end), "{before:?}");
    // ... and the events after it follow the load's response, each once and in order, the turn's
    // end last, in the prompt's response
    assert_eq!(live, tail, "after the replay up to {end}");
    assert_eq!(
        answer["_meta"]["ish"]["event"]["sequence"].as_u64(),
        stored.last().copied()
    );
    assert!(tail.len() > 3, "the turn went on after the load: {tail:?}");
    // the call's content goes on from what the replay showed
    let updates = s.client.updates(&id);
    let last_running = updates
        .iter()
        .rfind(|u| u["toolCallId"] == "sub" && u.get("status").is_none())
        .unwrap();
    let said: String = (0..47)
        .filter(|n| *n != 3)
        .map(|n| format!("t{n} "))
        .collect();
    assert_eq!(last_running["content"][0]["content"]["text"], said.as_str());
    s.client.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_sent_as_soon_as_the_last_one_answered_is_accepted() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    for round in 0..200 {
        let answer = s.client.prompt(&id, "again").await;
        assert!(answer.is_ok(), "round {round}: {answer:?}");
    }
    s.client.finish().await;
}

#[tokio::test]
async fn a_permission_request_names_the_call_that_asks_whatever_the_order() {
    use crate::session::InFlightCall;
    use ish_data_plane::events::ToolKind;
    let (client, host) = serve_model(Arc::new(FailingModel("unused")));
    // the test answers the request itself
    client.set_handler(|_, _| Reply::Never);
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let session = host.session(&id).unwrap();
    session.set_mode("ask").unwrap();
    for call_id in ["c1", "c2"] {
        session.in_flight.lock().push(InFlightCall {
            id: call_id.into(),
            name: "bash".into(),
            path: None,
            old_text: None,
            kind: ToolKind::Execute,
            locations: vec![],
            gated: false,
            refused: None,
            terminal_id: None,
            signal: None,
            unfinished: false,
        });
    }
    // the second call reaches the gate first
    let gate = {
        let session = session.clone();
        tokio::spawn(crate::subagents::CURRENT_CALL.scope(
            crate::subagents::CallScope::new("c2"),
            async move {
                let call = crate::session::gate::GatedCall {
                    id: "c2",
                    tool: "bash",
                    arguments: &json!({}),
                    declared: &json!({}),
                    owner: &crate::session::rules::ToolOwner::App { read_only: false },
                    rule: crate::session::gate::GateRule::plain(false),
                    can_ask: true,
                    records_change: true,
                    file: None,
                    client: None,
                };
                session.before_call(&call).await.map(drop)
            },
        ))
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    let requested = loop {
        let events = host.stored_events(&id, 0).unwrap();
        if let Some(event) = events.iter().find(|e| e.kind == "permission_requested") {
            break event.payload.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no permission request"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(requested["tool_call_id"], "c2", "{requested}");
    session
        .answer_permission(requested["request_id"].as_str().unwrap(), "reject_once")
        .unwrap();
    assert!(gate.await.unwrap().is_err(), "the call was rejected");
    let rejected: Vec<String> = session
        .in_flight
        .lock()
        .iter()
        .filter(|call| call.refused.is_some())
        .map(|call| call.id.clone())
        .collect();
    assert_eq!(rejected, ["c2"]);
    client.finish().await;
}

#[tokio::test]
async fn session_close_and_delete_are_advertised_and_answered() {
    let s = setup(vec![], vec![], defaults());
    let init = s.client.initialize(no_caps()).await;
    let mut capabilities =
        json!({"additionalDirectories": {}, "close": {}, "delete": {}, "list": {}, "resume": {}});
    if crate::session::built("session.set_title") {
        capabilities["title"] = json!({});
    }
    assert_eq!(
        init["agentCapabilities"]["sessionCapabilities"],
        capabilities
    );
    let closed = s.client.new_session(json!([])).await;
    s.client.prompt(&closed, "hi").await.unwrap();
    assert_eq!(
        s.client
            .request("session/close", json!({"sessionId": closed}))
            .await
            .unwrap(),
        json!({})
    );
    assert!(
        s.host.session(&closed).is_err(),
        "closed sessions are not live"
    );
    // closing again (or a stored session that is not open) frees nothing and succeeds
    s.client
        .request("session/close", json!({"sessionId": closed}))
        .await
        .unwrap();
    let deleted = s.client.new_session(json!([])).await;
    assert_eq!(
        s.client
            .request("session/delete", json!({"sessionId": deleted}))
            .await
            .unwrap(),
        json!({})
    );
    let deadline = tokio::time::Instant::now() + WAIT;
    while s.host.stored_events(&deleted, 0).is_ok() {
        assert!(tokio::time::Instant::now() < deadline, "the log stays");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // closing or deleting a session that is already closed or deleted, or never existed,
    // succeeds silently (ACP: both are idempotent)
    for (method, gone) in [
        ("session/delete", deleted.as_str()),
        ("session/delete", "no-such-session"),
        ("session/close", closed.as_str()),
        ("session/close", deleted.as_str()),
        ("session/close", "no-such-session"),
    ] {
        assert_eq!(
            s.client
                .request(method, json!({"sessionId": gone}))
                .await
                .unwrap(),
            json!({}),
            "{method} {gone}"
        );
    }
    // the closed one loads again
    s.client
        .request(
            "session/load",
            json!({"sessionId": closed, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    s.client.finish().await;
}

/// A one-pixel PNG.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[tokio::test]
async fn an_image_block_is_checked_and_comes_back_in_a_replay() {
    let s = setup(vec![response(Some("I see it"), vec![])], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [
                {"type": "text", "text": "what is this?"},
                {"type": "image", "mimeType": "image/png", "data": PIXEL_PNG},
            ]}),
        )
        .await
        .unwrap();
    // an image block without data, with a media type that is not an image, or with bytes that are
    // no image is an invalid parameter: which part and why are in the details
    let stored = s.host.stored_events(&id, 0).unwrap().len();
    for (bad, why) in [
        (
            json!({"type": "image", "mimeType": "image/png", "data": ""}),
            "no data",
        ),
        (
            json!({"type": "image", "mimeType": "text/plain", "data": PIXEL_PNG}),
            "'text/plain' is not an image media type",
        ),
        (
            json!({"type": "image", "mimeType": "image/png", "data": "bm90IGFuIGltYWdl"}),
            "image could not be decoded",
        ),
    ] {
        let part = ContentPart::Image {
            data: bad["data"].as_str().unwrap().into(),
            mime_type: bad["mimeType"].as_str().unwrap().into(),
            uri: None,
        };
        let session = s.host.session(&id).unwrap();
        let refused = session
            .prompt(vec![text("look").remove(0), part])
            .await
            .err()
            .unwrap();
        let error = s
            .client
            .request_unchecked(
                "session/prompt",
                json!({"sessionId": id, "prompt": [{"type": "text", "text": "look"}, bad]}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error_code(&error),
            (-32602, "invalid_argument".to_string()),
            "{error}"
        );
        let details = &error["data"]["details"];
        assert_eq!(details["kind"], "invalid_image", "{error}");
        assert_eq!(details["index"], 1, "{error}");
        let reason = details["reason"].as_str().unwrap_or_default();
        assert!(reason.contains(why), "{error}");
        // the session host refuses it with the same code and details
        assert_eq!(error["data"]["code"], refused.code.as_str(), "{error}");
        assert_eq!(&refused.details, details, "{error}");
    }
    assert_eq!(s.host.stored_events(&id, 0).unwrap().len(), stored);
    let replay = serve(&s.host, HashMap::new());
    replay.initialize(no_caps()).await;
    replay
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap();
    let user: Vec<Value> = replay
        .updates(&id)
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["content"].clone())
        .collect();
    assert_eq!(
        user,
        [
            json!({"type": "text", "text": "what is this?"}),
            json!({"type": "image", "data": PIXEL_PNG, "mimeType": "image/png"}),
        ]
    );
    replay.finish().await;
    s.client.finish().await;
}

/// The user messages of the `request`th model request, as the model backend got them.
fn user_messages(model: &crate::session::tests::ScriptModel, request: usize) -> Vec<Value> {
    let history: Value = serde_json::from_str(&model.seen.lock()[request].history).unwrap();
    history
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].clone())
        .collect()
}

#[tokio::test]
async fn an_image_block_reaches_the_model() {
    let s = setup(
        vec![
            response(Some("I see it"), vec![]),
            response(Some("again"), vec![]),
            response(Some("yes"), vec![]),
        ],
        vec![],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let image = json!({"type": "image", "mimeType": "image/png", "data": PIXEL_PNG});
    let sent_image = json!({"type": "image", "media_type": "image/png", "data": PIXEL_PNG});
    // text, an image, then two more text-like parts: the model gets them in that order
    s.client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [
                {"type": "text", "text": "what is this?"},
                image,
                {"type": "text", "text": "and this:"},
                {"type": "resource_link", "uri": "file:///w/a.rs", "name": "a.rs"},
            ]}),
        )
        .await
        .unwrap();
    let first = json!([
        {"type": "text", "text": "what is this?"},
        sent_image,
        {"type": "text", "text": "and this:\n\n[Resource: a.rs](file:///w/a.rs)"},
    ]);
    assert_eq!(user_messages(&s.model, 0), std::slice::from_ref(&first));
    // a prompt that is only an image is a message with only the image, after the first turn's
    s.client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [image]}),
        )
        .await
        .unwrap();
    assert_eq!(
        user_messages(&s.model, 1),
        [first.clone(), json!([sent_image])]
    );
    // bytes that are no image: the prompt is refused as an invalid parameter before any turn
    // starts; nothing of it is stored and no model is called
    let stored = s.host.stored_events(&id, 0).unwrap().len();
    let error = s
        .client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [
                {"type": "text", "text": "and that?"},
                {"type": "image", "mimeType": "image/png", "data": "bm90IGFuIGltYWdl"},
            ]}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_code(&error),
        (-32602, "invalid_argument".to_string()),
        "{error}"
    );
    let details = &error["data"]["details"];
    assert_eq!(details["kind"], "invalid_image", "{error}");
    assert_eq!(details["index"], 1, "{error}");
    let reason = details["reason"].as_str().unwrap_or_default();
    assert!(reason.starts_with("image could not be decoded"), "{error}");
    assert_eq!(s.host.stored_events(&id, 0).unwrap().len(), stored);
    assert_eq!(s.model.seen.lock().len(), 2, "the model was called");
    // the session takes the next prompt, whose request holds the two earlier messages only
    s.client.prompt(&id, "still there?").await.unwrap();
    assert_eq!(
        user_messages(&s.model, 2),
        [
            first,
            json!([sent_image]),
            json!([{"type": "text", "text": "still there?"}])
        ]
    );
    s.client.finish().await;
}

/// The race a client meets when it sends its next prompt the moment the last one is answered,
/// at its narrowest: as soon as a turn's `turn_end` is in the log, a prompt is accepted.
#[test]
fn a_session_takes_a_prompt_as_soon_as_its_turn_end_is_logged() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let factory = crate::session::tests::TestFactory::new(
        crate::session::tests::ScriptModel::new(vec![]),
        vec![],
    );
    let (host, _jobs) = crate::session::tests::host_with(factory);
    let session = runtime
        .block_on(host.start_session(ish_data_plane::events::SessionOptions::default()))
        .unwrap();
    let last_turn_start = || {
        host.stored_events(session.id(), 0)
            .unwrap()
            .into_iter()
            .rfind(|e| e.kind == "turn_start")
            .unwrap()
            .sequence
    };
    let mut turn = runtime.block_on(session.prompt(text("go"))).unwrap();
    // the `turn_start` of the turn that is running
    let mut started = last_turn_start();
    for round in 0..300 {
        // try again and again while the turn runs, noting how far the log was before each try
        let mut refused_at = Vec::new();
        let deadline = std::time::Instant::now() + WAIT;
        let next = loop {
            let seen = session.last_sequence();
            match runtime.block_on(session.prompt(text("again"))) {
                Ok(next) => break next,
                Err(_) => refused_at.push(seen),
            }
            assert!(
                std::time::Instant::now() < deadline,
                "round {round}: no turn end"
            );
        };
        let ended = host
            .stored_events(session.id(), started)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "turn_end")
            .unwrap()
            .sequence;
        let late: Vec<u64> = refused_at.into_iter().filter(|s| *s >= ended).collect();
        assert!(
            late.is_empty(),
            "round {round}: refused after turn_end ({ended}) was logged, at {late:?}"
        );
        drop(std::mem::replace(&mut turn, next));
        started = last_turn_start();
    }
    drop(turn);
    runtime.block_on(session.close());
}

/// ACP: a request other than `initialize` that arrives before initialization is refused with
/// -32600, and nothing of it is carried out.
#[tokio::test]
async fn requests_before_initialize_are_refused() {
    let s = setup(vec![], vec![], defaults());
    for (method, params) in [
        ("session/new", json!({"cwd": tmp(), "mcpServers": []})),
        (
            "session/load",
            json!({"sessionId": "x", "cwd": tmp(), "mcpServers": []}),
        ),
        (
            "session/prompt",
            json!({"sessionId": "x", "prompt": [{"type": "text", "text": "hi"}]}),
        ),
        ("session/close", json!({"sessionId": "x"})),
        ("session/delete", json!({"sessionId": "x"})),
        ("authenticate", json!({"methodId": "env_var:X"})),
    ] {
        let error = s.client.request(method, params).await.unwrap_err();
        assert_eq!(error["code"], -32600, "{method}: {error}");
    }
    assert!(s.host.list_sessions().unwrap().is_empty());
    // a method the server does not have is refused the same way before initialization
    let unknown = s
        .client
        .request_unchecked("no/such_method", json!({}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], -32600, "{unknown}");
    // once initialized, the same connection serves them
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    s.client.prompt(&id, "hi").await.unwrap();
    s.client.finish().await;
}

/// `session/load` names the folder the session works in from now on: a session open here moves
/// to it, and so does one that is loaded from the store.
#[tokio::test]
async fn a_loaded_session_works_in_the_folder_the_load_names() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let id = new_session_in(&s.client, dir.path()).await;
    let cwd_of = |id: &str| {
        s.host
            .session(id)
            .unwrap()
            .cwd()
            .map(std::path::PathBuf::from)
    };
    assert_eq!(cwd_of(&id).as_deref(), Some(dir.path()));
    let load = |cwd: &std::path::Path| {
        s.client.request(
            "session/load",
            json!({"sessionId": id, "cwd": cwd.to_string_lossy(), "mcpServers": []}),
        )
    };
    // open here
    load(&first).await.unwrap();
    assert_eq!(cwd_of(&id).as_deref(), Some(first.as_path()));
    // from the store
    s.client
        .request("session/close", json!({"sessionId": id}))
        .await
        .unwrap();
    load(&second).await.unwrap();
    assert_eq!(cwd_of(&id).as_deref(), Some(second.as_path()));
    s.client.finish().await;
}

// ----- a command's signal; the terminal in a replay; a client that answers late or never -----

/// A client terminal whose command prints `output` and ends as `exit` says (the answer to
/// `terminal/wait_for_exit`); `status` is the `exitStatus` of `terminal/output`.
fn ended_terminal(
    recorded: Recorded,
    output: &'static str,
    exit: Value,
    status: Value,
) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    recording_handler(recorded, move |method, _| match method {
        "terminal/create" => Reply::Result(json!({"terminalId": "t1"})),
        "terminal/wait_for_exit" => Reply::Result(exit.clone()),
        "terminal/output" => Reply::Result(
            json!({"output": output, "truncated": false, "exitStatus": status.clone()}),
        ),
        "terminal/kill" | "terminal/release" => Reply::Result(json!({})),
        other => Reply::Error(-32601, other.to_string()),
    })
}

#[tokio::test]
async fn a_delegated_command_ended_by_a_signal_says_so_to_the_model_and_in_its_end() {
    // the signal as `terminal/wait_for_exit` gives it, and as only `terminal/output` has it
    for (exit, status) in [
        (
            json!({"exitCode": null, "signal": "SIGKILL"}),
            json!({"exitCode": null, "signal": "SIGKILL"}),
        ),
        (json!({}), json!({"exitCode": null, "signal": "SIGKILL"})),
    ] {
        let dir = Scratch::new("signal");
        let script = vec![
            response(None, vec![call("sig", "bash", json!({"command": "build"}))]),
            response(Some("done"), vec![]),
        ];
        let s = setup(script, coding_tools(&dir, None), unconfined());
        let recorded: Recorded = Default::default();
        s.client
            .set_handler(ended_terminal(recorded.clone(), "half way\n", exit, status));
        s.client.initialize(json!({"terminal": true})).await;
        let id = new_session_in(&s.client, &dir.ws()).await;
        s.client.prompt(&id, "go").await.unwrap();
        // the model reads what the command printed and that a signal ended it
        let result = raw_output(&s.client, &id, "sig");
        assert!(result.starts_with("half way"), "{result}");
        assert!(result.contains("[stopped by signal SIGKILL"), "{result}");
        let history = s.model.seen.lock()[1].history.clone();
        assert!(history.contains("[stopped by signal SIGKILL"), "{history}");
        // and the call's end names the signal
        let end = s
            .host
            .stored_events(&id, 0)
            .unwrap()
            .into_iter()
            .find(|event| event.kind == kind::TOOL_END && event.payload["id"] == "sig")
            .expect("the call's end");
        assert_eq!(end.payload["signal"], "SIGKILL", "{}", end.payload);
        assert_eq!(end.payload["status"], "failed", "{}", end.payload);
        s.client.finish().await;
    }
}

/// A command that ended with neither an exit code nor a signal says so, instead of reading as a
/// command that succeeded.
#[tokio::test]
async fn a_delegated_command_with_no_exit_status_says_so() {
    let dir = Scratch::new("no-status");
    let script = vec![
        response(None, vec![call("gone", "bash", json!({"command": "x"}))]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), unconfined());
    let recorded: Recorded = Default::default();
    s.client.set_handler(ended_terminal(
        recorded.clone(),
        "some text\n",
        json!({"exitCode": null, "signal": null}),
        Value::Null,
    ));
    s.client.initialize(json!({"terminal": true})).await;
    let id = new_session_in(&s.client, &dir.ws()).await;
    s.client.prompt(&id, "go").await.unwrap();
    let result = raw_output(&s.client, &id, "gone");
    assert!(
        result.contains("[the terminal gave no exit code]"),
        "{result}"
    );
    let end = s
        .client
        .updates(&id)
        .into_iter()
        .rfind(|u| u["toolCallId"] == "gone")
        .unwrap();
    assert_eq!(end["status"], "failed", "{end}");
    s.client.finish().await;
}

/// The content entries of every update of call `id` (extensions left out).
fn call_content(updates: &[Value], id: &str) -> Vec<Vec<Value>> {
    updates
        .iter()
        .filter(|u| u["toolCallId"] == id)
        .filter_map(|u| strip_meta(u)["content"].as_array().cloned())
        .collect()
}

/// A terminal belongs to the connection that created it and is released when its command ended:
/// only the live update of the running call names it. The call's end, and a replay for a client
/// that never had the terminal, show the output as text.
#[tokio::test]
async fn only_the_running_call_names_its_terminal_its_end_and_a_replay_show_the_output_as_text() {
    let dir = Scratch::new("replay-terminal");
    let script = vec![
        response(None, vec![call("b1", "bash", json!({"command": "make"}))]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), unconfined());
    let recorded: Recorded = Default::default();
    s.client.set_handler(ended_terminal(
        recorded.clone(),
        "built 3 targets\n",
        json!({"exitCode": 0}),
        json!({"exitCode": 0}),
    ));
    s.client.initialize(json!({"terminal": true})).await;
    let id = new_session_in(&s.client, &dir.ws()).await;
    s.client.prompt(&id, "go").await.unwrap();
    let terminal = json!({"type": "terminal", "terminalId": "t1"});
    let output =
        json!({"type": "content", "content": {"type": "text", "text": "built 3 targets\n"}});
    // live: the running call shows its terminal, its end shows what the command printed
    let live = call_content(&s.client.updates(&id), "b1");
    assert_eq!(
        live,
        [vec![terminal.clone()], vec![output.clone()]],
        "{live:?}"
    );
    // a replay never names the terminal, and shows the same output
    let replay = serve(&s.host, HashMap::new());
    replay.initialize(json!({"terminal": true})).await;
    replay
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": dir.ws().to_string_lossy(), "mcpServers": []}),
        )
        .await
        .unwrap();
    let replayed = call_content(&replay.updates(&id), "b1");
    assert_eq!(replayed, [vec![output]], "{replayed:?}");
    replay.finish().await;
    s.client.finish().await;
}

/// The id of the agent's request named `method` (the first one).
fn request_id(client: &MockClient, method: &str) -> Value {
    client
        .sent_by_agent()
        .iter()
        .find(|m| m["method"] == method && m.get("id").is_some())
        .map(|m| m["id"].clone())
        .unwrap_or_else(|| panic!("the agent sent no {method}"))
}

/// A turn cancelled while the client is still creating the terminal: when the client's answer
/// comes after all, the terminal it names is stopped and released. An answer that comes twice
/// changes nothing.
#[tokio::test]
async fn a_terminal_the_client_creates_after_the_cancel_is_killed_and_released() {
    let s = setup(
        vec![response(
            None,
            vec![call("b1", "bash", json!({"command": "npm start"}))],
        )],
        vec![FixedTool::new("bash", false, "LOCAL")],
        defaults(),
    );
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "terminal/create" => Reply::Never,
            "terminal/kill" | "terminal/release" => Reply::Result(json!({})),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client.initialize(json!({"terminal": true})).await;
    let id = s.client.new_session(json!([])).await;
    let turn = s.client.start_prompt(&id, "start");
    wait_for_methods(&s.client, &recorded, &["terminal/create"]).await;
    s.client.notify("session/cancel", json!({"sessionId": id}));
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "cancelled");
    // the client's answer arrives now, twice
    let create = request_id(&s.client, "terminal/create");
    let answer = json!({"jsonrpc": "2.0", "id": create, "result": {"terminalId": "late"}});
    s.client.send_raw(&answer.to_string());
    s.client.send_raw(&answer.to_string());
    wait_for_methods(&s.client, &recorded, &["terminal/kill", "terminal/release"]).await;
    // the connection still serves: by the time this turn is answered the second answer was read
    s.client.prompt(&id, "again").await.unwrap();
    let late = json!({"sessionId": id, "terminalId": "late"});
    let sent: Vec<(String, Value)> = recorded.lock()[1..].to_vec();
    assert_eq!(
        sent,
        [
            ("terminal/kill".to_string(), late.clone()),
            ("terminal/release".to_string(), late)
        ]
    );
    s.client.finish().await;
}

/// A client that answers nothing after it created the terminal.
fn silent_terminal(recorded: Recorded) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    recording_handler(recorded, |method, _| match method {
        "terminal/create" => Reply::Result(json!({"terminalId": "t1"})),
        _ => Reply::Never,
    })
}

/// Stopping a command needs no answer from the client: a cancelled call sends `terminal/kill` and
/// `terminal/release` to a client that answers neither.
#[tokio::test]
async fn a_cancelled_command_is_killed_and_released_when_the_client_answers_neither() {
    let s = setup(
        vec![response(
            None,
            vec![call("b1", "bash", json!({"command": "npm start"}))],
        )],
        vec![FixedTool::new("bash", false, "LOCAL")],
        defaults(),
    );
    let recorded: Recorded = Default::default();
    s.client.set_handler(silent_terminal(recorded.clone()));
    s.client.initialize(json!({"terminal": true})).await;
    let id = s.client.new_session(json!([])).await;
    let turn = s.client.start_prompt(&id, "start");
    wait_for_methods(&s.client, &recorded, &["terminal/wait_for_exit"]).await;
    s.client.notify("session/cancel", json!({"sessionId": id}));
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "cancelled");
    wait_for_methods(&s.client, &recorded, &["terminal/kill", "terminal/release"]).await;
    assert_eq!(
        recorded_methods(&recorded),
        [
            "terminal/create",
            "terminal/wait_for_exit",
            "terminal/kill",
            "terminal/release"
        ]
    );
    s.client.finish().await;
}

/// A command that timed out in a client that answers neither `terminal/kill` nor
/// `terminal/output`: the call ends with an error after the answer wait, and the terminal is
/// released all the same.
#[tokio::test]
async fn a_timed_out_command_does_not_wait_for_ever_for_a_client_that_stopped_answering() {
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.answer_wait = Duration::from_millis(50);
    let client = MockClient::start(config);
    let recorded: Recorded = Default::default();
    client.set_handler(silent_terminal(recorded.clone()));
    client.initialize(json!({"terminal": true})).await;
    let id = client.new_session(json!([])).await;
    let backend = s.host.session(&id).unwrap().client_backend().unwrap();
    let outcome = tokio::time::timeout(
        WAIT,
        backend.run_command(&id, "/bin/bash", "sleep 100", None, 0.05, &|_| {}),
    )
    .await
    .expect("the call ends although the client answers nothing");
    assert_eq!(
        outcome.unwrap_err(),
        crate::session::CommandError::Failed(
            "the client did not answer terminal/output within 0.05 s".into()
        )
    );
    wait_for_methods(&client, &recorded, &["terminal/release"]).await;
    assert_eq!(
        recorded_methods(&recorded),
        [
            "terminal/create",
            "terminal/wait_for_exit",
            "terminal/kill",
            "terminal/output",
            "terminal/release"
        ]
    );
    client.finish().await;
    s.client.finish().await;
}

// ----- what a client can make the server hold -----

#[tokio::test]
async fn a_message_over_the_size_limit_is_skipped_and_refused_and_the_next_one_is_served() {
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.max_message_bytes = 512;
    let client = MockClient::start(config);
    client.initialize(no_caps()).await;
    // a request that would start a session, in a line of 4 KiB
    let long = json!({"jsonrpc": "2.0", "id": 77, "method": "session/new",
                      "params": {"cwd": tmp(), "mcpServers": [], "_meta": {"pad": "x".repeat(4096)}}});
    client.send_raw(&long.to_string());
    client
        .wait_until("the refusal", |sent| {
            sent.iter()
                .any(|m| m["id"].is_null() && m["error"]["code"] == -32600)
        })
        .await;
    let refusal = client
        .sent_by_agent()
        .into_iter()
        .find(|m| m["id"].is_null() && m.get("error").is_some())
        .unwrap();
    assert_eq!(
        refusal["error"]["message"],
        "a message of more than 512 bytes was skipped"
    );
    // the connection goes on, and the long request was never served
    let id = client.new_session(json!([])).await;
    assert_eq!(s.host.list_sessions().unwrap().len(), 1);
    assert!(client.sent_by_agent().iter().all(|m| m["id"] != 77));
    client.prompt(&id, "hi").await.unwrap();
    client.finish().await;
    s.client.finish().await;
}

#[tokio::test]
async fn a_message_is_read_whole_up_to_the_limit_and_dropped_whole_above_it() {
    use super::{read_message, Message};
    // a reader that hands out three bytes at a time: every line spans several reads
    let input = b"12345678\n123456789\n\nlast";
    let mut reader = tokio::io::BufReader::with_capacity(3, &input[..]);
    let mut buffer = Vec::new();
    let mut read = Vec::new();
    loop {
        let message = read_message(&mut reader, &mut buffer, &mut Vec::new(), 8)
            .await
            .unwrap();
        read.push((
            format!("{message:?}"),
            String::from_utf8(buffer.clone()).unwrap(),
        ));
        if message == Message::End {
            break;
        }
    }
    let expected = [
        ("Line", "12345678"),
        ("TooLong", ""),
        ("Line", ""),
        ("Line", "last"),
        ("End", ""),
    ];
    assert_eq!(
        read,
        expected.map(|(kind, text)| (kind.to_string(), text.to_string()))
    );
}

/// A read the client answers keeps the local tool's byte budget, however much text the client
/// sends back; a single line over the whole budget is read by the local tool, in pieces.
#[tokio::test]
async fn a_delegated_read_keeps_the_local_tools_byte_budget() {
    let dir = Scratch::new("read-budget");
    let ws = dir.ws();
    let budget = ish_caps::file_tools::READ_MAX_BYTES;
    let lines = format!("{0}\n{0}\n{0}\n", "a".repeat(30_000));
    let wide = "w".repeat(60_000);
    std::fs::write(ws.join("lines.txt"), &lines).unwrap();
    std::fs::write(ws.join("wide.txt"), &wide).unwrap();
    let script = vec![
        response(
            None,
            vec![call("lines", "read", json!({"path": "lines.txt"}))],
        ),
        response(
            None,
            vec![call("wide", "read", json!({"path": "wide.txt"}))],
        ),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), defaults());
    let recorded: Recorded = Default::default();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        move |method, params| match method {
            "fs/read_text_file" => {
                let path = params["path"].as_str().unwrap_or("");
                let content = if path.ends_with("lines.txt") {
                    &lines
                } else {
                    &wide
                };
                Reply::Result(json!({"content": content}))
            }
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client
        .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
        .await;
    let id = new_session_in(&s.client, &ws).await;
    s.client.prompt(&id, "go").await.unwrap();
    // one line of 30,000 bytes fits; the second would pass the budget
    let read = raw_output(&s.client, &id, "lines");
    assert_eq!(
        read,
        format!("1: {}\n[continue with offset=2]", "a".repeat(30_000))
    );
    // a line over the whole budget: the local tool's piece of it
    let piece = raw_output(&s.client, &id, "wide");
    assert!(piece.len() <= budget + 100, "{} bytes", piece.len());
    assert!(piece.starts_with("1: www"), "{}", &piece[..40]);
    assert!(piece.contains("byte_offset="), "{} bytes", piece.len());
    s.client.finish().await;
}

// ----- a prompt right after a turn's end (deterministic) -----

/// A model made for one turn. Dropping the first one (when its turn's task ends) waits until the
/// test lets it go, so the test acts while that task is still on its way out.
struct HeldModel {
    /// The first model's: sends when the drop began, then waits for the release.
    hold: parking_lot::Mutex<
        Option<(
            tokio::sync::mpsc::UnboundedSender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
}

impl HeldModel {
    fn new(
        hold: Option<(
            tokio::sync::mpsc::UnboundedSender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    ) -> Self {
        Self {
            hold: parking_lot::Mutex::new(hold),
        }
    }
}

#[async_trait::async_trait]
impl crate::ModelBackend for HeldModel {
    async fn generate(
        &self,
        _history: &[crate::types::ChatMessage],
    ) -> Result<ModelResponse, String> {
        Ok(response(Some("done"), vec![]))
    }
}

impl Drop for HeldModel {
    fn drop(&mut self) {
        if let Some((dropping, release)) = self.hold.get_mut().take() {
            let _ = dropping.send(());
            // the worker's other tasks move to another thread while this one waits
            let _ = tokio::task::block_in_place(|| release.recv_timeout(WAIT));
        }
    }
}

/// Gives every turn a model of its own; the first turn's is the held one.
struct HeldTurns {
    first: parking_lot::Mutex<Option<HeldModel>>,
}

impl crate::session::SessionFactory for HeldTurns {
    fn build_turn(
        &self,
        _build: &crate::session::TurnBuild<'_>,
    ) -> Result<crate::session::TurnAgent, UiError> {
        let model = self
            .first
            .lock()
            .take()
            .unwrap_or_else(|| HeldModel::new(None));
        Ok(crate::session::TurnAgent {
            model: Arc::new(model),
            tools: vec![],
            config: crate::RunnerConfig::default(),
            system_prompt: None,
            host: None,
        })
    }
}

/// The turn's response is its `turn_end`; whatever its task still does after recording it (here:
/// it is held while it lets go of the turn's model), the session takes the next prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_sent_while_the_ended_turns_task_is_still_finishing_is_accepted() {
    let (dropping, mut began) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel();
    let (host, _) = host_with(Arc::new(HeldTurns {
        first: parking_lot::Mutex::new(Some(HeldModel::new(Some((dropping, held))))),
    }));
    let client = serve(&host, HashMap::new());
    client.initialize(no_caps()).await;
    let id = client.new_session(json!([])).await;
    let first = client.prompt(&id, "one").await.unwrap();
    assert_eq!(first["stopReason"], "end_turn");
    // the first turn's task is now held on its way out, after its `turn_end`
    tokio::time::timeout(WAIT, began.recv())
        .await
        .expect("the turn's model is dropped when its turn ended")
        .unwrap();
    let second = client.prompt(&id, "two").await;
    release.send(()).unwrap();
    assert_eq!(second.unwrap()["stopReason"], "end_turn");
    client.finish().await;
}

/// A cancelled turn does not wait for a file or permission request the client never answered, and
/// an answer that comes after the cancel (here twice) changes nothing.
#[tokio::test]
async fn a_cancel_ends_a_turn_waiting_for_a_request_the_client_never_answers() {
    // (before it asks about a change, the gate reads the text the change is to)
    for (tool, ask, wanted) in [
        ("read", false, "fs/read_text_file"),
        ("write", false, "fs/write_text_file"),
        ("write", true, "session/request_permission"),
        ("write", true, "fs/read_text_file"),
    ] {
        let dir = Scratch::new("unanswered");
        let ws = dir.ws();
        std::fs::write(ws.join("a.txt"), "local").unwrap();
        let script = vec![response(
            None,
            vec![call("c1", tool, json!({"path": "a.txt", "content": "new"}))],
        )];
        let s = setup(script, coding_tools(&dir, None), defaults());
        let recorded: Recorded = Default::default();
        let answers_the_read = wanted == "session/request_permission";
        s.client.set_handler(recording_handler(
            recorded.clone(),
            move |method, _| match method {
                "fs/read_text_file" if answers_the_read => {
                    Reply::Result(json!({"content": "local"}))
                }
                _ => Reply::Never,
            },
        ));
        s.client
            .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
            .await;
        let id = new_session_in(&s.client, &ws).await;
        if ask {
            s.client
                .request(
                    "session/set_mode",
                    json!({"sessionId": id, "modeId": "ask"}),
                )
                .await
                .unwrap();
        }
        let turn = s.client.start_prompt(&id, "go");
        wait_for_methods(&s.client, &recorded, &[wanted]).await;
        s.client.notify("session/cancel", json!({"sessionId": id}));
        assert_eq!(
            turn.wait().await.unwrap()["stopReason"],
            "cancelled",
            "{wanted}"
        );
        let result = if wanted == "session/request_permission" {
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
        } else if wanted == "fs/read_text_file" {
            json!({"content": "late"})
        } else {
            json!({})
        };
        let answer =
            json!({"jsonrpc": "2.0", "id": request_id(&s.client, wanted), "result": result});
        s.client.send_raw(&answer.to_string());
        s.client.send_raw(&answer.to_string());
        let next = s.client.prompt(&id, "again").await.unwrap();
        assert_eq!(next["stopReason"], "end_turn", "{wanted}");
        let mut asked = recorded_methods(&recorded);
        if answers_the_read {
            assert_eq!(asked.remove(0), "fs/read_text_file");
        }
        assert_eq!(asked, [wanted]);
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "local");
        s.client.finish().await;
    }
}

/// Preparing a prompt (here: checking its image, with the only blocking thread taken) holds up
/// nothing else the client sends, and a cancel that arrives meanwhile cancels that prompt.
#[test]
fn the_server_reads_on_while_a_prompt_is_being_prepared_and_a_cancel_reaches_it() {
    prompt_stopped_while_prepared("session/cancel");
}

/// A `session/close` sent after a prompt cancels it as if its turn already ran.
#[test]
fn a_close_sent_while_a_prompt_is_being_prepared_cancels_that_prompt() {
    prompt_stopped_while_prepared("session/close");
}

fn prompt_stopped_while_prepared(stop: &'static str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let s = setup(vec![], vec![], defaults());
        s.client.initialize(no_caps()).await;
        let id = s.client.new_session(json!([])).await;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = held.recv_timeout(WAIT);
        });
        let image = json!({"type": "image", "mimeType": "image/png", "data": PIXEL_PNG});
        let prompt = s.client.start_request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [image]}),
        );
        let mode = tokio::time::timeout(
            WAIT / 2,
            s.client.request(
                "session/set_mode",
                json!({"sessionId": id, "modeId": "ask"}),
            ),
        )
        .await
        .expect("another request is answered while the prompt is prepared");
        assert!(mode.is_ok(), "{mode:?}");
        let close = if stop == "session/cancel" {
            s.client.notify(stop, json!({"sessionId": id}));
            None
        } else {
            Some(s.client.start_request(stop, json!({"sessionId": id})))
        };
        // the answer to a later request: the cancel has been read
        s.client
            .request(
                "session/set_mode",
                json!({"sessionId": id, "modeId": "auto"}),
            )
            .await
            .unwrap();
        release.send(()).unwrap();
        blocker.await.unwrap();
        assert_eq!(prompt.wait().await.unwrap()["stopReason"], "cancelled");
        assert!(s.model.seen.lock().is_empty(), "the model was not called");
        if let Some(close) = close {
            assert_eq!(close.wait().await.unwrap(), json!({}));
        }
        s.client.finish().await;
    });
}

/// A client that writes requests and reads nothing is not read either, so the answers it leaves
/// unread stay few; once it reads, every request is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_reads_nothing_is_not_read_until_it_does() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.max_queued_bytes = 4_096;
    let (client_side, agent_side) = tokio::io::duplex(4_096);
    let (agent_read, agent_write) = tokio::io::split(agent_side);
    let server = tokio::spawn(serve_acp(agent_read, agent_write, config));
    let (client_read, mut client_write) = tokio::io::split(client_side);
    let mut writing = tokio::spawn(async move {
        for n in 0..5_000 {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{n},\"method\":\"no/such\"}}\n");
            client_write.write_all(line.as_bytes()).await.unwrap();
        }
        client_write
    });
    // the server takes no more than a few kilobytes of them
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut writing)
            .await
            .is_err(),
        "the server read every request although nothing was read back"
    );
    let mut answers = tokio::io::BufReader::new(client_read).lines();
    for _ in 0..5_000 {
        tokio::time::timeout(WAIT, answers.next_line())
            .await
            .expect("an answer for every request")
            .unwrap()
            .unwrap();
    }
    drop(writing.await.unwrap().shutdown().await);
    tokio::time::timeout(WAIT, server)
        .await
        .expect("the server ends")
        .unwrap()
        .unwrap();
    s.client.finish().await;
}

// ----- session/list -----

/// `session/list` is what `session/delete` deletes from: the stored sessions with their folders,
/// the most recently used first, in pages, optionally only those of one folder.
#[tokio::test]
async fn sessions_are_listed_in_pages_by_folder_and_leave_the_list_when_deleted() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let list = |params: Value| s.client.request("session/list", params);
    assert_eq!(list(json!({})).await.unwrap(), json!({"sessions": []}));
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    std::fs::create_dir(&one).unwrap();
    std::fs::create_dir(&two).unwrap();
    let mut ids = Vec::new();
    for n in 0..102 {
        let cwd = if n == 0 { &two } else { &one };
        ids.push(new_session_in(&s.client, cwd).await);
    }
    let of = |answer: &Value| -> Vec<Value> { answer["sessions"].as_array().unwrap().clone() };
    let first = list(json!({})).await.unwrap();
    assert_eq!(of(&first).len(), 100);
    let rest = list(json!({"cursor": first["nextCursor"]})).await.unwrap();
    assert_eq!(of(&rest).len(), 2);
    assert!(rest.get("nextCursor").is_none(), "{rest}");
    let mut listed: Vec<String> = of(&first)
        .iter()
        .chain(&of(&rest))
        .map(|info| info["sessionId"].as_str().unwrap().to_string())
        .collect();
    listed.sort();
    let mut all = ids.clone();
    all.sort();
    assert_eq!(listed, all, "every session once");
    // only one folder's
    let filtered = of(&list(json!({"cwd": two.to_string_lossy()})).await.unwrap());
    assert_eq!(filtered.len(), 1, "{filtered:?}");
    assert_eq!(filtered[0]["sessionId"], ids[0]);
    assert_eq!(filtered[0]["cwd"], two.to_string_lossy().as_ref());
    let updated = filtered[0]["updatedAt"].as_str().unwrap();
    assert!(
        chrono::DateTime::parse_from_rfc3339(updated).is_ok(),
        "{updated}"
    );
    // a deleted session is no longer listed
    s.client
        .request("session/delete", json!({"sessionId": ids[0]}))
        .await
        .unwrap();
    assert_eq!(
        of(&list(json!({"cwd": two.to_string_lossy()})).await.unwrap()),
        Vec::<Value>::new()
    );
    for params in [json!({"cursor": "nonsense"}), json!({"cwd": "relative"})] {
        let error = list(params.clone()).await.unwrap_err();
        assert_eq!(error["code"], -32602, "{params}: {error}");
    }
    s.client.finish().await;
}

/// A close during a turn answers its prompt `cancelled`, also while a tool of the turn has not
/// returned yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_during_a_turn_answers_the_prompt_cancelled() {
    let (tool, mut began, release) = crate::session::tests::HeldTool::new();
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let session = s.host.session(&id).unwrap();
    let prompt = s.client.start_prompt(&id, "go");
    began.recv().await.unwrap();
    let close = s
        .client
        .start_request("session/close", json!({"sessionId": id}));
    while !session.is_closed() {
        tokio::task::yield_now().await;
    }
    release.send(()).unwrap();
    assert_eq!(
        strip_meta(&prompt.wait().await.unwrap()),
        json!({"stopReason": "cancelled"})
    );
    close.wait().await.unwrap();
    s.client.finish().await;
}

/// A deleted session is gone at once: not listed and not loadable, even while a reader still
/// holds its log and the row has not been removed yet.
#[tokio::test]
async fn a_deleted_session_is_neither_listed_nor_loaded_while_its_log_is_still_read() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let reader = s.host.session(&id).unwrap().events(None);
    s.client
        .request("session/delete", json!({"sessionId": id}))
        .await
        .unwrap();
    let listed = s.client.request("session/list", json!({})).await.unwrap();
    assert_eq!(listed, json!({"sessions": []}));
    let error = s
        .client
        .request(
            "session/load",
            json!({"sessionId": id, "cwd": tmp(), "mcpServers": []}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], -32002, "{error}");
    drop(reader);
    s.client.finish().await;
}

/// A client that neither reads nor lets the server read (it may be blocked in a write of its own)
/// does not hold the connection for ever.
#[tokio::test]
async fn a_client_that_stops_reading_for_good_ends_the_connection() {
    use tokio::io::AsyncWriteExt;
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.max_queued_bytes = 4_096;
    config.stall_limit = Duration::from_millis(300);
    let (client_side, agent_side) = tokio::io::duplex(4_096);
    let (agent_read, agent_write) = tokio::io::split(agent_side);
    let server = tokio::spawn(serve_acp(agent_read, agent_write, config));
    let (client_read, mut client_write) = tokio::io::split(client_side);
    let writing = tokio::spawn(async move {
        for n in 0..5_000 {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{n},\"method\":\"no/such\"}}\n");
            if client_write.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        }
    });
    let served = tokio::time::timeout(WAIT, server)
        .await
        .expect("the server gives up")
        .unwrap();
    assert!(served.is_err(), "{served:?}");
    drop(client_read);
    writing.await.unwrap();
    s.client.finish().await;
}

/// A prompt that found its session and is then overtaken by a close answers what a prompt sent a
/// moment later gets: the session is not found.
#[test]
fn a_prompt_overtaken_by_a_close_of_its_session_answers_session_not_found() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let s = setup(vec![], vec![], defaults());
        s.client.initialize(no_caps()).await;
        let id = s.client.new_session(json!([])).await;
        let session = s.host.session(&id).unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = held.recv_timeout(WAIT);
        });
        let image = json!({"type": "image", "mimeType": "image/png", "data": PIXEL_PNG});
        let prompt = s.client.start_request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [image]}),
        );
        // the answer to a later request: the prompt has found its session and is being prepared
        s.client
            .request(
                "session/set_mode",
                json!({"sessionId": id, "modeId": "ask"}),
            )
            .await
            .unwrap();
        let closing = tokio::spawn({
            let session = session.clone();
            async move { session.close().await }
        });
        while !session.is_closed() {
            tokio::task::yield_now().await;
        }
        release.send(()).unwrap();
        blocker.await.unwrap();
        let error = prompt.wait().await.unwrap_err();
        assert_eq!(error["code"], -32002, "{error}");
        assert_eq!(error["data"]["sessionId"], id.as_str(), "{error}");
        closing.await.unwrap();
        s.client.finish().await;
    });
}

/// A load whose history cannot be read because the session is gone names the session, as every
/// request for an unknown session does.
#[tokio::test]
async fn a_load_that_loses_its_session_names_it_in_the_error() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let (out, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let answer = super::load_answer(
        super::Link::new(out, 1_000_000),
        json!(7),
        json!({"sessionId": id}),
        super::LoadedHere {
            session: s.host.session(&id).unwrap(),
            caps: Default::default(),
            resumed: false,
        },
    );
    answer(Err(ish_data_plane::events::UiError::session_not_found(&id)));
    let line: Value = serde_json::from_slice(&lines.try_recv().unwrap()).unwrap();
    assert_eq!(line["error"]["code"], -32002, "{line}");
    assert_eq!(line["error"]["data"]["sessionId"], id.as_str(), "{line}");
    s.client.finish().await;
}

/// An answer too large to be read fails the request that waits for it, so its call ends.
#[tokio::test]
async fn an_answer_over_the_size_limit_fails_the_request_that_waits_for_it() {
    let s = setup(
        vec![
            response(None, vec![call("c1", "read", json!({"path": "/w/big"}))]),
            response(Some("on"), vec![]),
        ],
        vec![FixedTool::new("read", true, "local")],
        defaults(),
    );
    let mut config = AcpServerConfig::new(s.host.clone());
    config.max_message_bytes = 8_192;
    let client = MockClient::start(config);
    client.set_handler(|method, _| match method {
        "fs/read_text_file" => Reply::Result(json!({"content": "x".repeat(20_000)})),
        other => Reply::Error(-32601, other.to_string()),
    });
    client.initialize(all_caps()).await;
    let id = client.new_session(json!([])).await;
    let reply = client.prompt(&id, "go").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    let result = raw_output(&client, &id, "c1");
    assert!(result.contains("more than 8192 bytes"), "{result}");
    client.finish().await;
    s.client.finish().await;
}

#[test]
fn the_start_of_a_skipped_message_shows_which_request_it_answers() {
    use super::answered_id;
    for (head, id) in [
        (
            r#"{"jsonrpc":"2.0","id":12,"result":{"content":"abc"#,
            Some(12),
        ),
        (r#"{ "id" : 3 , "error" : {"message":"a \"id\": 9"#, Some(3)),
        (r#"{"result":{"id":5},"id":6,"jsonrpc":"2.0"}"#, Some(6)),
        // a request or a notification of the client's, not an answer
        (
            r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"#,
            None,
        ),
        // an id inside the result is not the message's; one cut off is not read
        (r#"{"jsonrpc":"2.0","result":{"id":5,"content":"abc"#, None),
        (r#"{"jsonrpc":"2.0","result":{},"id":1"#, None),
        (r#"{"jsonrpc":"2.0","id":"text","result":{"#, None),
        ("not json", None),
    ] {
        assert_eq!(answered_id(head.as_bytes()), id, "{head}");
    }
}

/// One large message does not keep its memory for the rest of the connection.
#[tokio::test]
async fn the_read_buffer_is_given_back_after_a_large_message() {
    use super::read_message;
    let mut input = vec![b'x'; 1_000_000];
    input.extend_from_slice(b"\nsmall\n");
    let mut reader = tokio::io::BufReader::new(&input[..]);
    let (mut buffer, mut head) = (Vec::new(), Vec::new());
    for _ in 0..2 {
        read_message(&mut reader, &mut buffer, &mut head, 2_000_000)
            .await
            .unwrap();
    }
    assert_eq!(buffer, b"small");
    assert!(buffer.capacity() <= 64 * 1024, "{}", buffer.capacity());
}

/// A change to a session that is closing answers what it would a moment later: the session is
/// not found.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_to_a_closing_session_answers_session_not_found() {
    let (tool, mut began, release) = crate::session::tests::HeldTool::new();
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let session = s.host.session(&id).unwrap();
    let prompt = s.client.start_prompt(&id, "go");
    began.recv().await.unwrap();
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    while !session.is_closed() {
        tokio::task::yield_now().await;
    }
    for (method, params) in [
        (
            "session/set_mode",
            json!({"sessionId": id, "modeId": "ask"}),
        ),
        (
            "session/set_config_option",
            json!({"sessionId": id, "configId": "effort", "value": "low"}),
        ),
    ] {
        let error = s.client.request(method, params).await.unwrap_err();
        assert_eq!(error["code"], -32002, "{method}: {error}");
        assert_eq!(error["data"]["sessionId"], id.as_str(), "{method}: {error}");
    }
    release.send(()).unwrap();
    closing.await.unwrap();
    prompt.wait().await.unwrap();
    s.client.finish().await;
}

/// A load that names another folder for a session that is already open moves it there, and its
/// MCP servers start again there, also when the load gives no server list.
#[tokio::test]
async fn a_load_into_another_folder_starts_the_live_sessions_mcp_servers_again() {
    let Some(python) = crate::test_python::python_for(
        "a_load_into_another_folder_starts_the_live_sessions_mcp_servers_again",
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stub.pid");
    let (first, second) = (dir.path().join("a"), dir.path().join("b"));
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let (host, _) = host_with(crate::session::tests::TestFactory::new(
        crate::session::tests::ScriptModel::new(vec![]),
        vec![],
    ));
    let session = host
        .start_session(ish_data_plane::events::SessionOptions {
            cwd: Some(first.to_string_lossy().into_owned()),
            mcp_servers: vec![stdio_stub(&python, "stubfs", "stub", &pid_file)],
            ..Default::default()
        })
        .await
        .unwrap();
    let pid = || std::fs::read_to_string(&pid_file).unwrap();
    let before = pid();
    let loaded = host
        .load_session_with(
            session.id(),
            LoadOptions {
                cwd: Some(second.to_string_lossy().into_owned()),
                ..LoadOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(!loaded.newly_live);
    assert_ne!(pid(), before, "the server was not started again");
    loaded.session.close().await;
}

/// A request refused because the store failed the session says so: "session not found" would hide
/// what happened.
#[tokio::test]
async fn a_request_on_a_session_its_store_failed_names_the_store_failure() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let session = s.host.session(&id).unwrap();
    s.host.store().execute_batch(
        "CREATE TRIGGER refuse_events BEFORE INSERT ON ui_events WHEN NEW.kind='turn_start' \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    let error = s.client.prompt(&id, "go").await.expect_err("not stored");
    assert!(
        error["message"].as_str().unwrap().contains("disk full"),
        "{error}"
    );
    tokio::time::timeout(WAIT, async {
        while !session.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the session closes");
    let kept = super::lost_to_close(&session, UiError::invalid_request("session is closed"));
    assert_eq!(kept.code, UiErrorCode::InvalidRequest);
    s.client.finish().await;
}

/// The last messages have the same time limit as the ones before: a client that closes its input
/// and never reads does not keep the server from returning.
#[tokio::test]
async fn a_client_that_leaves_without_reading_does_not_hold_up_the_end() {
    use tokio::io::AsyncWriteExt;
    let s = setup(vec![], vec![], defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.stall_limit = Duration::from_millis(300);
    let (client_side, agent_side) = tokio::io::duplex(4_096);
    let (agent_read, agent_write) = tokio::io::split(agent_side);
    let server = tokio::spawn(serve_acp(agent_read, agent_write, config));
    let (client_read, mut client_write) = tokio::io::split(client_side);
    for n in 0..200 {
        let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{n},\"method\":\"no/such\"}}\n");
        client_write.write_all(line.as_bytes()).await.unwrap();
    }
    client_write.shutdown().await.unwrap();
    let served = tokio::time::timeout(WAIT, server)
        .await
        .expect("the server returns")
        .unwrap();
    assert!(served.is_err(), "{served:?}");
    drop(client_read);
    s.client.finish().await;
}

/// A folder inside a sandbox is not looked for on this machine: the session's own rule says whether it is one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_inside_a_sandbox_is_left_to_the_agents_rule() {
    let here = tempfile::tempdir().unwrap();
    let mut factory = crate::session::FnSessionFactory::new(|_| {
        Err(UiError::invalid_request("no turns in this test"))
    });
    factory.files = crate::session::SessionFiles::Several(Vec::new());
    factory.folder = Some(Arc::new(|cwd: &str| match cwd {
        "/ish-only-inside" => Ok(cwd.to_string()),
        _ => Err(UiError::new(UiErrorCode::InvalidArgument, "outside")),
    }));
    let (host, _) = host_with(Arc::new(factory));
    let client = MockClient::start(AcpServerConfig::new(host.clone()));
    client.initialize(no_caps()).await;
    let ask = |cwd: &str| json!({"cwd": cwd, "mcpServers": []});
    let opened = client.request("session/new", ask("/ish-only-inside")).await;
    let mut load = ask("/ish-only-inside");
    load["sessionId"] = opened.unwrap()["sessionId"].clone();
    client.request("session/load", load).await.unwrap();
    for cwd in [here.path().to_str().unwrap(), "relative"] {
        let refused = client.request_unchecked("session/new", ask(cwd)).await;
        assert_eq!(refused.unwrap_err()["code"], -32602, "{cwd}");
    }
    client.finish().await;
}

/// The messages that wait, through the extension requests: two sessions at once, and a load.
#[tokio::test]
async fn messages_are_left_changed_and_run_over_the_wire() {
    let (started, release) = (Arc::default(), Arc::default());
    let wait = WaitTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let s = setup(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![Arc::new(wait)],
        defaults(),
    );
    s.client.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let other = s.client.new_session(json!([])).await;
    let ask = |method: &str, id: &str, mut params: Value| {
        params["sessionId"] = json!(id);
        s.client.start_request(method, params).wait()
    };
    let text = |words: &str| json!([{"type": "text", "text": words}]);
    let entered = started.notified();
    let turn = s.client.start_prompt(&id, "go");
    tokio::time::timeout(WAIT, entered).await.unwrap();
    for name in ["a", "b"] {
        let message = json!({"parts": text(name), "message_id": name});
        let answer = ask("_ish/session/queue/add", &id, message).await.unwrap();
        assert_eq!(answer["state"], "waiting");
    }
    let edit = json!({"message_id": "b", "parts": text("b2"), "position": 0});
    let edited = ask("_ish/session/queue/update", &id, edit).await.unwrap();
    assert_eq!(edited["position"], 0);
    let gone = json!({"message_id": "a"});
    ask("_ish/session/queue/remove", &id, gone.clone())
        .await
        .unwrap();
    let (code, name) = error_code(
        &ask("_ish/session/queue/remove", &id, gone)
            .await
            .unwrap_err(),
    );
    assert_eq!((code, name.as_str()), (-32602, "item_not_found"));
    let bad = json!({"parts": text("x"), "message_id": "not an id"});
    let (code, name) = error_code(&ask("_ish/session/queue/add", &id, bad).await.unwrap_err());
    assert_eq!((code, name.as_str()), (-32602, "invalid_argument"));
    // The other session has none of them, and runs its own at once.
    let none = ask("_ish/session/queue/list", &other, json!({}))
        .await
        .unwrap();
    assert_eq!(none, json!({"held": false, "messages": []}));
    let own = json!({"parts": text("mine"), "message_id": "a"});
    let own = ask("_ish/session/queue/add", &other, own).await.unwrap();
    assert_eq!(own["state"], "started");

    s.client.notify("session/cancel", json!({"sessionId": id}));
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "cancelled");
    let close = |id: &str| ask("session/close", id, json!({}));
    close(&id).await.unwrap();
    let load = json!({"cwd": tmp(), "mcpServers": []});
    ask("session/load", &id, load).await.unwrap();
    let held = ask("_ish/session/queue/list", &id, json!({}))
        .await
        .unwrap();
    assert_eq!(
        (&held["held"], &held["reason"]),
        (&json!(true), &json!("cancelled"))
    );
    assert_eq!(held["messages"][0]["parts"], text("b2"));
    let resumed = ask("_ish/session/queue/resume", &id, json!({}))
        .await
        .unwrap();
    let turn_id = resumed["turn_id"].as_str().expect("a turn began");
    let of = |id: &str| -> Vec<(String, Value)> {
        let events = s.host.stored_events(id, 0).unwrap();
        let events = events
            .into_iter()
            .filter(|e| e.kind == "queue_changed" || e.kind == "turn_start");
        events.map(|e| (e.kind, e.payload)).collect()
    };
    let events = of(&id);
    let (kind, start) = events.last().unwrap();
    assert_eq!(
        (kind.as_str(), &start["message_id"]),
        ("turn_start", &json!("b"))
    );
    assert_eq!(start["turn_id"], turn_id);
    assert_eq!(of(&other).len(), 3);
    s.client.finish().await;
}

/// A question is a form of the client's and a plan a request with options, in two sessions at once;
/// what an option cannot say goes through the extension request.
#[tokio::test]
async fn questions_and_plans_are_answered_over_the_wire() {
    let presents = |id: &str, plan: &str| {
        let plan = json!({"plan": plan});
        response(None, vec![call(id, "present_plan", plan)])
    };
    let question = json!({"question": "Which?", "multiple": true,
                          "options": [{"label": "red"}, {"label": "blue"}]});
    let s = setup(
        vec![
            presents("p1", "1. look"),
            response(None, vec![call("q1", "ask_user", question)]),
            response(Some("blue it is"), vec![]),
            presents("p2", "1. write"),
            response(Some("written"), vec![]),
        ],
        vec![],
        defaults(),
    );
    let plans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked = plans.clone();
    s.client.set_handler(move |method, _| match method {
        "session/request_permission" => {
            match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Reply::Never,
                _ => Reply::Result(
                    json!({"outcome": {"outcome": "selected", "optionId": "approve_auto"}}),
                ),
            }
        }
        "elicitation/create" => Reply::Result(
            json!({"action": "accept", "content": {"choice": ["o2"], "text": "dark"}}),
        ),
        other => Reply::Error(-32601, other.to_string()),
    });
    s.client
        .initialize(json!({"elicitation": {"form": {}}}))
        .await;
    let planned = s.client.new_session(json!([])).await;
    let other = s.client.new_session(json!([])).await;
    let mode = json!({"sessionId": planned, "modeId": "plan"});
    s.client.request("session/set_mode", mode).await.unwrap();

    let turn = s.client.start_prompt(&planned, "go");
    tokio::time::timeout(WAIT, async {
        while plans.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    // The plan waits; the question of the other session is asked and answered meanwhile.
    let reply = s.client.prompt(&other, "go").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    let forms = s.client.params_of("elicitation/create");
    assert_eq!((forms.len(), &forms[0]["sessionId"]), (1, &json!(other)));
    let payload = |id: &str, kind: &str| -> Vec<Value> {
        let events = s.host.stored_events(id, 0).unwrap();
        let events = events.into_iter().filter(|e| e.kind == kind);
        events.map(|e| e.payload).collect()
    };
    let answer = &payload(&other, "question_resolved")[0];
    assert_eq!(
        (&answer["outcome"], &answer["selected"], &answer["text"]),
        (&json!("answered"), &json!(["o2"]), &json!("dark"))
    );

    let first = payload(&planned, "plan_presented")[0]["request_id"].clone();
    let changes = |id: &str, request: &Value| {
        json!({"sessionId": id, "request_id": request,
               "decision": "changes_requested", "text": "write it"})
    };
    let method = "_ish/session/plan/answer";
    let wrong = s.client.request(method, changes(&other, &first)).await;
    let (code, name) = error_code(&wrong.unwrap_err());
    assert_eq!((code, name.as_str()), (-32602, "item_not_found"));
    s.client
        .request(method, changes(&planned, &first))
        .await
        .unwrap();
    let reply = tokio::time::timeout(WAIT, turn.wait()).await.unwrap();
    assert_eq!(reply.unwrap()["stopReason"], "end_turn");
    assert_eq!(plans.load(std::sync::atomic::Ordering::SeqCst), 2);
    let outcomes: Vec<Value> = payload(&planned, "plan_resolved")
        .into_iter()
        .map(|p| p["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["changes_requested", "approved"]);
    let updates = s.client.updates(&planned).into_iter();
    let mut modes = updates.filter(|u| u["sessionUpdate"] == "current_mode_update");
    assert_eq!(modes.next_back().unwrap()["currentModeId"], "auto");

    let close = json!({"sessionId": planned});
    s.client.request("session/close", close).await.unwrap();
    let load = json!({"sessionId": planned, "cwd": tmp(), "mcpServers": []});
    let loaded = s.client.request("session/load", load).await.unwrap();
    assert_eq!(loaded["modes"]["currentModeId"], "auto");
    let plan = s.host.info(&planned).unwrap().plan.unwrap();
    assert_eq!((plan.text.as_str(), plan.revision), ("1. write", 2));
    let second = payload(&planned, "plan_presented")[1]["request_id"].clone();
    let late = s.client.request(method, changes(&planned, &second)).await;
    assert_eq!(error_code(&late.unwrap_err()).1, "item_not_found");
    s.client.finish().await;
}

/// A resume sends the state as it is now, the decided plan with it, and nothing of the history; it does not read a long
/// log for that. In a turn it goes on with the turn's calls, and the plan that waits is not asked twice.
/// Emits a text in session `id` and waits until the client has it: all that was on its way before it is there.
/// Answers how many updates of the session came before it.
async fn marked(s: &Setup, id: &str) -> usize {
    let marker = format!("marker-{}", uuid::Uuid::new_v4().simple());
    let session = s.host.session(id).unwrap();
    session.emit_made_up(kind::TOKEN, json!({"text": marker, "attempt": 1}));
    let holds = |update: &Value| update.to_string().contains(&marker);
    s.client
        .wait_until("the marker", |sent| sent.iter().any(&holds))
        .await;
    s.client.updates(id).iter().position(holds).unwrap()
}

#[tokio::test]
async fn a_resume_sends_the_state_and_neither_reads_nor_sends_the_history() {
    let presents = |id: &str, plan: &str| {
        let plan = json!({"plan": plan});
        response(None, vec![call(id, "present_plan", plan)])
    };
    let s = setup(
        vec![
            presents("p1", "1. look"),
            response(Some("looked"), vec![]),
            response(Some("resumed"), vec![]),
            presents("p2", "2. write"),
            response(Some("written"), vec![]),
        ],
        vec![],
        defaults(),
    );
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    s.client.set_handler(move |method, _| match method {
        "session/request_permission" => {
            match count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Reply::Result(
                    json!({"outcome": {"outcome": "selected", "optionId": "approve_auto"}}),
                ),
                _ => Reply::Never,
            }
        }
        other => Reply::Error(-32601, other.to_string()),
    });
    s.client.initialize(json!({"plan": {}})).await;
    let id = s.client.new_session(json!([])).await;
    let plan_mode = || async {
        let mode = json!({"sessionId": id, "modeId": "plan"});
        s.client.request("session/set_mode", mode).await.unwrap();
    };
    plan_mode().await;
    s.client.prompt(&id, "go").await.unwrap();
    let session = s.host.session(&id).unwrap();
    for _ in 0..600 {
        session.emit_made_up("x_note", json!({}));
    }
    drop(session);
    let close = json!({"sessionId": id});
    s.client.request("session/close", close).await.unwrap();

    let resume = || async {
        let before = s.client.updates(&id).len();
        let open = json!({"sessionId": id, "cwd": tmp()});
        let answer = s.client.request("session/resume", open).await.unwrap();
        let last = marked(&s, &id).await;
        let mut updates = s.client.updates(&id).split_off(before);
        updates.truncate(last - before);
        (answer, updates)
    };
    let kinds = |updates: &[Value]| -> Vec<String> {
        let kinds = updates.iter().map(|update| &update["sessionUpdate"]);
        kinds.map(|kind| kind.as_str().unwrap().into()).collect()
    };
    // the first resume opens the session, the second finds it open: only that one is measured
    resume().await;
    let largest = || crate::session::store::LARGEST_READ.with(|largest| largest.replace(0));
    largest();
    let (answer, updates) = resume().await;
    assert!(largest() < 100, "the log was read");
    assert_eq!(answer["_meta"]["ish"]["turn_running"], false);
    // (the marker is the one event since)
    let last = s.host.session(&id).unwrap().last_sequence() - 1;
    assert_eq!(answer["_meta"]["ish"]["last_sequence"], last);
    assert!(answer["configOptions"].is_array() && answer["modes"].is_object());
    let sent = kinds(&updates);
    for history in ["user_message_chunk", "agent_message_chunk", "tool_call"] {
        assert!(!sent.iter().any(|kind| kind == history), "{sent:?}");
    }
    let plans = |updates: &[Value]| -> Vec<Value> {
        let updates = updates.iter();
        updates
            .filter(|update| update["sessionUpdate"] == "plan_update")
            .map(|update| update["plan"]["content"].clone())
            .collect()
    };
    assert_eq!(plans(&updates), ["1. look"]);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    let reply = s.client.prompt(&id, "on").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");

    plan_mode().await;
    let turn = s.client.start_prompt(&id, "again");
    tokio::time::timeout(WAIT, async {
        while asked.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let (answer, updates) = resume().await;
    assert_eq!(answer["_meta"]["ish"]["turn_running"], true);
    assert_eq!(plans(&updates), ["2. write"]);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
    let request = s.host.session(&id).unwrap().open_requests().remove(0);
    let approve = json!({"sessionId": id, "request_id": request, "decision": "approved",
        "mode": "auto"});
    let method = "_ish/session/plan/answer";
    s.client.request(method, approve).await.unwrap();
    let reply = tokio::time::timeout(WAIT, turn.wait()).await.unwrap();
    assert_eq!(reply.unwrap()["stopReason"], "end_turn");
    s.client.finish().await;
}

/// A client that does not advertise `plan` gets no plan update: the plan is in the request that asks about it.
#[tokio::test]
async fn a_client_without_the_plan_capability_reads_the_plan_in_the_request() {
    for (capabilities, updates) in [(json!({}), 0), (json!({"plan": {}}), 1)] {
        let presented = json!({"plan": "1. look closely"});
        let s = setup(
            vec![
                response(None, vec![call("p1", "present_plan", presented)]),
                response(Some("done"), vec![]),
            ],
            vec![],
            defaults(),
        );
        s.client.set_handler(move |method, _| match method {
            "session/request_permission" => Reply::Result(
                json!({"outcome": {"outcome": "selected", "optionId": "approve_auto"}}),
            ),
            other => Reply::Error(-32601, other.to_string()),
        });
        s.client.initialize(capabilities).await;
        let id = s.client.new_session(json!([])).await;
        let mode = json!({"sessionId": id, "modeId": "plan"});
        s.client.request("session/set_mode", mode).await.unwrap();
        let reply = s.client.prompt(&id, "go").await.unwrap();
        assert_eq!(reply["stopReason"], "end_turn");
        let sent = s.client.updates(&id);
        let plans = sent.iter().filter(|u| u["sessionUpdate"] == "plan_update");
        assert_eq!(plans.count(), updates, "{sent:?}");
        let asked = s.client.params_of("session/request_permission");
        assert!(
            asked[0].to_string().contains("1. look closely"),
            "{asked:?}"
        );
        s.client.finish().await;
    }
}

/// Two sessions of one client, one of them in a turn that waits: each resume answers and sends what is its own.
#[tokio::test]
async fn a_resume_of_each_of_two_sessions_tells_only_its_own_state() {
    let presents = json!({"plan": "1. only mine"});
    let s = setup(
        vec![
            response(Some("looked"), vec![]),
            response(None, vec![call("p1", "present_plan", presents)]),
            response(Some("written"), vec![]),
        ],
        vec![],
        defaults(),
    );
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    s.client.set_handler(move |method, _| match method {
        "session/request_permission" => {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Reply::Never
        }
        other => Reply::Error(-32601, other.to_string()),
    });
    s.client.initialize(json!({"plan": {}})).await;
    let idle = s.client.new_session(json!([])).await;
    let waiting = s.client.new_session(json!([])).await;
    s.client.prompt(&idle, "go").await.unwrap();
    let mode = json!({"sessionId": waiting, "modeId": "plan"});
    s.client.request("session/set_mode", mode).await.unwrap();
    let turn = s.client.start_prompt(&waiting, "go");
    tokio::time::timeout(WAIT, async {
        while asked.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();

    for (id, other, running, mode) in [
        (&idle, &waiting, false, "auto"),
        (&waiting, &idle, true, "plan"),
    ] {
        let before = s.client.updates(id).len();
        let others = s.client.updates(other).len();
        let open = json!({"sessionId": id, "cwd": tmp()});
        let answer = s.client.request("session/resume", open).await.unwrap();
        assert_eq!(answer["_meta"]["ish"]["turn_running"], running);
        let last = s.host.session(id).unwrap().last_sequence();
        assert_eq!(answer["_meta"]["ish"]["last_sequence"], last);
        assert_eq!(answer["modes"]["currentModeId"], mode);
        let end = marked(&s, id).await;
        let sent = json!(s.client.updates(id)[before..end]).to_string();
        assert_eq!(sent.contains("1. only mine"), running, "{sent}");
        // what was on its way to the other one is there before its own marker
        assert_eq!(marked(&s, other).await, others);
    }
    let cancel = json!({"sessionId": waiting});
    s.client.notify("session/cancel", cancel);
    let reply = tokio::time::timeout(WAIT, turn.wait()).await.unwrap();
    assert_eq!(reply.unwrap()["stopReason"], "cancelled");
    s.client.finish().await;
}

/// A turn in `mode` that calls `tool` and then answers, once the request of kind `asked` is open.
async fn waits_for_the_user(
    mode: &str,
    tool: ModelResponse,
    asked: &str,
) -> (
    crate::session::TurnHandle,
    Arc<crate::session::Session>,
    String,
) {
    let model =
        crate::session::tests::ScriptModel::new(vec![tool, response(Some("went on"), vec![])]);
    let bash = FixedTool::new("bash", false, "ran") as Arc<dyn ToolBackend>;
    let factory = crate::session::tests::TestFactory::new(model, vec![bash]);
    let (host, _) = host_with(factory);
    let session = host
        .start_session(ish_data_plane::events::SessionOptions {
            mode: Some(mode.into()),
            settings: crate::session::tests::asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let request = loop {
        let event = turn.next().await.expect("the stream stays open");
        if event.kind == asked {
            break event.payload_str("request_id").unwrap().to_string();
        }
    };
    (turn, session, request)
}

async fn goes_on(turn: crate::session::TurnHandle) {
    let end = tokio::time::timeout(WAIT, turn.finish()).await.unwrap();
    assert_eq!(end.unwrap().payload["stop_reason"], "end_turn");
}

/// The client's answer comes to a request that was settled after the pump had looked: whatever it
/// says, the turn that went on is not cancelled.
#[tokio::test]
async fn an_answer_that_comes_just_too_late_does_not_cancel_the_turn() {
    let chosen = |option: &str| Ok(json!({"outcome": {"outcome": "selected", "optionId": option}}));
    let dismissed = || Ok(json!({"outcome": {"outcome": "cancelled"}}));

    let bash = || response(None, vec![call("c1", "bash", json!({"command": "x"}))]);
    for late in [
        chosen("allow_once"),
        chosen("maybe"),
        dismissed(),
        Err("gone".into()),
    ] {
        let (turn, session, id) = waits_for_the_user("ask", bash(), "permission_requested").await;
        session.answer_permission(&id, "allow_once").unwrap();
        answer_from_client(&session, &id, late);
        goes_on(turn).await;
    }

    let ask = || {
        response(
            None,
            vec![call("c1", "ask_user", json!({"question": "Which?"}))],
        )
    };
    for late in [
        Ok(json!({"action": "accept", "content": {"text": "b"}})),
        Ok(json!({"action": "cancel"})),
        Ok(json!({"action": 1})),
        Err("gone".into()),
    ] {
        let (turn, session, id) = waits_for_the_user("auto", ask(), "question_requested").await;
        let first = ish_data_plane::events::QuestionAnswer {
            text: Some("a".into()),
            ..Default::default()
        };
        session.answer_question(&id, first).unwrap();
        question_from_client(&session, &id, late);
        goes_on(turn).await;
    }

    let plan = || {
        response(
            None,
            vec![call("c1", "present_plan", json!({"plan": "1. x"}))],
        )
    };
    for late in [
        chosen("approve_ask"),
        chosen("maybe"),
        dismissed(),
        Err("gone".into()),
    ] {
        let (turn, session, id) = waits_for_the_user("plan", plan(), "plan_presented").await;
        let approved = json!({"decision": "approved", "mode": "auto"});
        let approved = serde_json::from_value(approved).unwrap();
        session.answer_plan(&id, approved).unwrap();
        plan_from_client(&session, &id, late);
        goes_on(turn).await;
        assert_eq!(session.mode().as_str(), "auto");
    }
}

/// A dismissal of a request that is still open cancels the turn, as before.
#[tokio::test]
async fn a_dismissed_request_that_is_open_cancels_the_turn() {
    let plan = response(
        None,
        vec![call("c1", "present_plan", json!({"plan": "1. x"}))],
    );
    let (turn, session, id) = waits_for_the_user("plan", plan, "plan_presented").await;
    let dismissed = Ok(json!({"outcome": {"outcome": "cancelled"}}));
    plan_from_client(&session, &id, dismissed);
    let end = tokio::time::timeout(WAIT, turn.finish()).await.unwrap();
    assert_eq!(end.unwrap().payload["stop_reason"], "cancelled");
}

/// Two clients follow one session and both answer: one answer counts, the turn goes on, and it
/// still does when one of them leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_answer_the_same_request_and_one_of_them_leaves() {
    let ask = |id: &str| {
        response(
            None,
            vec![call(id, "ask_user", json!({"question": "Which?"}))],
        )
    };
    let forms = json!({"elicitation": {"form": {}}});
    let s = setup(
        vec![
            ask("q1"),
            response(Some("one"), vec![]),
            ask("q2"),
            response(Some("two"), vec![]),
        ],
        vec![],
        defaults(),
    );
    let other = serve(&s.host, HashMap::new());
    let plain = serve(&s.host, HashMap::new());
    let answers = |word: &'static str| {
        move |_: &str, _: &Value| {
            Reply::Result(json!({"action": "accept", "content": {"text": word}}))
        }
    };
    s.client.set_handler(answers("a"));
    other.set_handler(answers("b"));
    s.client.initialize(forms.clone()).await;
    other.initialize(forms).await;
    plain.initialize(no_caps()).await;
    let id = s.client.new_session(json!([])).await;
    let load = json!({"sessionId": id, "cwd": tmp(), "mcpServers": []});
    other.request("session/load", load.clone()).await.unwrap();
    // The one that came last shows no forms: the others are asked all the same.
    plain.request("session/load", load).await.unwrap();

    let reply = s.client.prompt(&id, "go").await.unwrap();
    assert_eq!(reply["stopReason"], "end_turn");
    let of = |kind: &str| {
        let events = s.host.stored_events(&id, 0).unwrap().into_iter();
        let events = events.filter(|event| event.kind == kind);
        events.map(|event| event.payload).collect::<Vec<_>>()
    };
    let resolved = of("question_resolved");
    assert_eq!(
        (resolved.len(), &resolved[0]["outcome"]),
        (1, &json!("answered"))
    );
    assert!(plain.params_of("elicitation/create").is_empty());

    // One that can answer leaves during a question, then the other: the turn is nobody's to cancel
    // while a client follows the session, and the question ends when nobody can be shown it.
    s.client.set_handler(|_, _| Reply::Never);
    other.set_handler(|_, _| Reply::Never);
    let turn = plain.start_prompt(&id, "again");
    let until = |what: &'static str, count: usize| {
        let of = &of;
        async move {
            tokio::time::timeout(WAIT, async {
                while of(what).len() < count {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect(what)
        }
    };
    until("question_requested", 2).await;
    other.finish().await;
    assert_eq!(of("question_resolved").len(), 1);
    s.client.finish().await;
    until("question_resolved", 2).await;
    assert_eq!(of("question_resolved")[1]["outcome"], "cancelled");
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "end_turn");
    plain.finish().await;
}

/// Two connections that close what they opened: the one that did not open the session keeps it and
/// its turn when the opener leaves, and whoever leaves last closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_two_clients_follow_is_closed_when_the_last_one_leaves() {
    for opener_first in [true, false] {
        let ask = call("q1", "ask_user", json!({"question": "Which?"}));
        let script = vec![response(None, vec![ask]), response(Some("on"), vec![])];
        let s = setup(script, vec![], defaults());
        let connect = || {
            let mut config = AcpServerConfig::new(s.host.clone());
            config.close_sessions = Some(WAIT);
            MockClient::start(config)
        };
        let (opener, other) = (connect(), connect());
        for client in [&opener, &other] {
            client.set_handler(|_, _| Reply::Never);
            let forms = json!({"elicitation": {"form": {}}});
            client.initialize(forms).await;
        }
        let id = opener.new_session(json!([])).await;
        let load = json!({"sessionId": id, "cwd": tmp(), "mcpServers": []});
        other.request("session/load", load).await.unwrap();
        let (first, last) = match opener_first {
            true => (opener, other),
            false => (other, opener),
        };
        let turn = last.start_prompt(&id, "go");
        let session = s.host.session(&id).unwrap();
        tokio::time::timeout(WAIT, async {
            while session.open_requests().is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the question is asked");

        first.finish().await;
        assert!(s.host.session(&id).is_ok() && session.turn_running());
        let answer = ish_data_plane::events::QuestionAnswer {
            text: Some("this".into()),
            ..Default::default()
        };
        let request = session.open_requests().remove(0);
        session.answer_question(&request, answer).unwrap();
        let reply = turn.wait().await.unwrap();
        assert_eq!(reply["stopReason"], "end_turn");

        last.finish().await;
        assert!(s.host.session(&id).is_err(), "opener first: {opener_first}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_the_agent_refuses_is_invalid_params_for_a_new_and_a_loaded_session() {
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let mut factory = crate::session::FnSessionFactory::new(|_| {
        Err(UiError::invalid_request("no turns in this test"))
    });
    let root = allowed.path().to_path_buf();
    factory.folder = Some(Arc::new(move |cwd: &str| {
        if std::path::Path::new(cwd).starts_with(&root) {
            Ok(cwd.to_string())
        } else {
            Err(UiError::new(UiErrorCode::InvalidArgument, "outside"))
        }
    }));
    let (host, _) = host_with(Arc::new(factory));
    let client = MockClient::start(AcpServerConfig::new(host.clone()));
    client.initialize(no_caps()).await;
    let ask = |cwd: &std::path::Path| json!({"cwd": cwd.to_string_lossy(), "mcpServers": []});
    let refused = client
        .request("session/new", ask(outside.path()))
        .await
        .unwrap_err();
    assert_eq!(error_code(&refused), (-32602, "invalid_argument".into()));
    let opened = client
        .request("session/new", ask(allowed.path()))
        .await
        .unwrap();
    let id = opened["sessionId"].as_str().unwrap().to_string();
    let kept = || host.store().load_state(&id).unwrap().unwrap().cwd;
    // live, then stored
    for stored in [false, true] {
        if stored {
            host.close_session(&id).await.unwrap();
        }
        let mut load = ask(outside.path());
        load["sessionId"] = json!(id);
        let refused = client.request("session/load", load).await.unwrap_err();
        assert_eq!(error_code(&refused), (-32602, "invalid_argument".into()));
        assert_eq!(kept().as_deref(), allowed.path().to_str());
    }
    let other = allowed.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let mut load = ask(&other);
    load["sessionId"] = json!(id);
    client.request("session/load", load).await.unwrap();
    assert_eq!(kept().as_deref(), other.to_str());
    client.finish().await;
}

/// A client has left, and the application prompts: a question, a plan and a permission wait for
/// whoever holds the session. A client that loads it is asked; with nobody there, the answer limit
/// settles them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_after_the_last_client_left_waits_for_whoever_holds_the_session() {
    let chosen = |option: &str| json!({"outcome": {"outcome": "selected", "optionId": option}});
    let cases = [
        (
            "auto",
            call("c1", "ask_user", json!({"question": "Which?"})),
            "question_requested",
            "question_resolved",
            json!({"action": "accept", "content": {"text": "this"}}),
        ),
        (
            "plan",
            call("c1", "present_plan", json!({"plan": "1. x"})),
            "plan_presented",
            "plan_resolved",
            chosen("approve_auto"),
        ),
        (
            "ask",
            call("c1", "bash", json!({"command": "x"})),
            "permission_requested",
            "permission_resolved",
            chosen("allow_once"),
        ),
    ];
    for (mode, tool_call, requested, resolved, answer) in cases {
        for returns in [true, false] {
            let script = vec![
                response(None, vec![tool_call.clone()]),
                response(Some("went on"), vec![]),
            ];
            let bash = FixedTool::new("bash", false, "ran") as Arc<dyn ToolBackend>;
            let s = setup(script, vec![bash], defaults());
            let forms = json!({"elicitation": {"form": {}}});
            s.client.initialize(forms.clone()).await;
            let id = s.client.new_session(json!([])).await;
            let set = json!({"sessionId": id, "modeId": mode});
            s.client.request("session/set_mode", set).await.unwrap();
            let session = s.host.session(&id).unwrap();
            if !returns {
                session.state.lock().options.answer_timeout_seconds = Some(1.0);
            }
            s.client.finish().await;

            let mut turn = session.prompt(text("go")).await.unwrap();
            tokio::time::timeout(WAIT, async {
                while turn.next().await.expect("the stream stays open").kind != requested {}
            })
            .await
            .unwrap_or_else(|_| panic!("no {requested}"));
            let back = returns.then(|| serve(&s.host, HashMap::new()));
            if let Some(back) = &back {
                let answer = answer.clone();
                back.set_handler(move |_, _| Reply::Result(answer.clone()));
                back.initialize(forms).await;
                let load = json!({"sessionId": id, "cwd": tmp(), "mcpServers": []});
                back.request("session/load", load).await.unwrap();
            }
            goes_on(turn).await;
            let events = s.host.stored_events(&id, 0).unwrap().into_iter();
            let outcome = events
                .filter(|event| event.kind == resolved)
                .map(|event| event.payload["outcome"].clone())
                .collect::<Vec<_>>();
            let expected = match (returns, resolved) {
                (false, _) => "timed_out",
                (true, "question_resolved") => "answered",
                (true, "plan_resolved") => "approved",
                (true, _) => "allow_once",
            };
            assert_eq!(
                outcome,
                [json!(expected)],
                "{requested}, returns: {returns}"
            );
            if let Some(back) = back {
                back.finish().await;
            }
        }
    }
}

/// Two connections leave a session both follow at the same moment: it is closed, whoever is last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_both_clients_leave_at_the_same_moment_is_closed() {
    for round in 0..50 {
        let s = setup(vec![], vec![], defaults());
        let connect = || {
            let mut config = AcpServerConfig::new(s.host.clone());
            config.close_sessions = Some(WAIT);
            MockClient::start(config)
        };
        let (opener, other) = (connect(), connect());
        for client in [&opener, &other] {
            client.initialize(no_caps()).await;
        }
        let id = opener.new_session(json!([])).await;
        let load = json!({"sessionId": id, "cwd": tmp(), "mcpServers": []});
        other.request("session/load", load).await.unwrap();

        let leave = async { tokio::join!(opener.finish(), other.finish()) };
        tokio::time::timeout(WAIT, leave).await.expect("both leave");
        assert!(s.host.session(&id).is_err(), "round {round}");
    }
}

/// `session/resume` without `mcpServers` changes nothing of them; an empty list is none.
#[tokio::test]
async fn a_resume_that_leaves_the_mcp_servers_out_keeps_them() {
    let s = setup(vec![], vec![], defaults());
    s.client.initialize(no_caps()).await;
    let server =
        json!({"name": "gone", "command": "/nonexistent/ish-mcp-stub", "args": [], "env": []});
    let id = s.client.new_session(json!([server])).await;
    let kept = || {
        let stored = s.host.store().load_state(&id).unwrap().unwrap();
        stored.mcp_servers.len()
    };
    assert_eq!(kept(), 1);
    for (servers, left) in [(None, 1), (Some(json!([])), 0)] {
        let close = json!({"sessionId": id});
        s.client.request("session/close", close).await.unwrap();
        let mut open = json!({"sessionId": id, "cwd": tmp()});
        if let Some(servers) = servers {
            open["mcpServers"] = servers;
        }
        s.client.request("session/resume", open).await.unwrap();
        assert_eq!(kept(), left);
    }
    s.client.finish().await;
}

/// The change a permission request shows is made against the text the client holds, where the tool works on it.
#[tokio::test]
async fn a_permission_request_shows_the_change_of_the_text_the_client_holds() {
    let dir = Scratch::new("held-diff");
    let ws = dir.ws();
    std::fs::write(ws.join("a.txt"), "on disk\n").unwrap();
    let edit = json!({"path": "a.txt", "old_string": "unsaved", "new_string": "edited"});
    let script = vec![
        response(None, vec![call("e1", "edit", edit)]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), defaults());
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recorded: Recorded = Default::default();
    let read = reads.clone();
    s.client.set_handler(recording_handler(
        recorded.clone(),
        move |method, _| match method {
            // the user types between the first request and its answer
            "fs/read_text_file" => {
                let line = match read.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => "one unsaved\n",
                    _ => "two unsaved\n",
                };
                Reply::Result(json!({"content": line}))
            }
            "fs/write_text_file" => Reply::Result(json!({})),
            "session/request_permission" => {
                Reply::Result(json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}))
            }
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client
        .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
        .await;
    let id = new_session_in(&s.client, &ws).await;
    let ask = json!({"sessionId": id, "modeId": "ask"});
    s.client.request("session/set_mode", ask).await.unwrap();
    s.client.prompt(&id, "go").await.unwrap();
    let shown: Vec<String> = permission_requests(&s.client)
        .iter()
        .map(|asked| {
            let content = asked["toolCall"]["content"].as_array().unwrap();
            let diff = content.iter().find(|c| c["type"] == "diff");
            diff.unwrap_or_else(|| panic!("no diff in {asked}"))["oldText"].to_string()
        })
        .collect();
    assert_eq!(
        shown,
        [
            json!("one unsaved\n").to_string(),
            json!("two unsaved\n").to_string()
        ]
    );
    let written = recorded
        .lock()
        .iter()
        .find(|(method, _)| method == "fs/write_text_file")
        .map(|(_, params)| params["content"].clone());
    assert_eq!(written, Some(json!("two edited\n")));
    s.client.finish().await;
}

/// A client that does not answer the read is asked about the change without one.
#[tokio::test]
async fn a_client_that_does_not_answer_the_read_is_asked_without_a_change() {
    let dir = Scratch::new("held-silent");
    let ws = dir.ws();
    std::fs::write(ws.join("a.txt"), "local").unwrap();
    let write = json!({"path": "a.txt", "content": "new"});
    let script = vec![
        response(None, vec![call("w1", "write", write)]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), defaults());
    let mut config = AcpServerConfig::new(s.host.clone());
    config.answer_wait = Duration::from_millis(50);
    let client = MockClient::start(config);
    let recorded: Recorded = Default::default();
    client.set_handler(recording_handler(
        recorded.clone(),
        |method, _| match method {
            "fs/read_text_file" => Reply::Never,
            "session/request_permission" => Reply::Result(
                json!({"outcome": {"outcome": "selected", "optionId": "reject_once"}}),
            ),
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    client
        .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
        .await;
    let id = new_session_in(&client, &ws).await;
    let ask = json!({"sessionId": id, "modeId": "ask"});
    client.request("session/set_mode", ask).await.unwrap();
    client.prompt(&id, "go").await.unwrap();
    let [asked] = &permission_requests(&client)[..] else {
        panic!("one request");
    };
    assert!(!asked.to_string().contains("\"diff\""), "{asked}");
    client.finish().await;
}

/// The old and new text of each permission request of one `write` of `a.txt` by a client whose read `answer` gives;
/// `None`: the request has no diff. `on_asked` runs as each request arrives.
async fn delegated_write_requests(
    name: &str,
    on_disk: Option<&str>,
    mut answer: impl FnMut(usize) -> Reply + Send + 'static,
    mut on_asked: impl FnMut(&std::path::Path) + Send + 'static,
) -> Vec<Option<(Value, Value)>> {
    let dir = Scratch::new(name);
    let ws = dir.ws();
    let file = ws.join("a.txt");
    if let Some(text) = on_disk {
        std::fs::write(&file, text).unwrap();
    }
    let write = json!({"path": "a.txt", "content": "new"});
    let script = vec![
        response(None, vec![call("w1", "write", write)]),
        response(Some("done"), vec![]),
    ];
    let s = setup(script, coding_tools(&dir, None), defaults());
    let mut reads = 0;
    s.client.set_handler(recording_handler(
        Default::default(),
        move |method, _| match method {
            "fs/read_text_file" => {
                reads += 1;
                answer(reads - 1)
            }
            "fs/write_text_file" => Reply::Result(json!({})),
            "session/request_permission" => {
                on_asked(&file);
                Reply::Result(json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}))
            }
            other => Reply::Error(-32601, other.to_string()),
        },
    ));
    s.client
        .initialize(json!({"fs": {"readTextFile": true, "writeTextFile": true}}))
        .await;
    let id = new_session_in(&s.client, &ws).await;
    let ask = json!({"sessionId": id, "modeId": "ask"});
    s.client.request("session/set_mode", ask).await.unwrap();
    s.client.prompt(&id, "go").await.unwrap();
    let shown = permission_requests(&s.client)
        .iter()
        .map(|asked| {
            let content = asked["toolCall"]["content"].as_array();
            let diff = content.and_then(|all| all.iter().find(|c| c["type"] == "diff"));
            diff.map(|diff| (diff["oldText"].clone(), diff["newText"].clone()))
        })
        .collect();
    s.client.finish().await;
    shown
}

fn no_such_file() -> Reply {
    Reply::Error(-32603, "no such file".to_string())
}

#[tokio::test]
async fn a_delegated_write_of_a_new_file_shows_its_change() {
    let shown = delegated_write_requests("held-new", None, |_| no_such_file(), |_| {}).await;
    assert_eq!(shown, [Some((Value::Null, json!("new")))]);
}

#[tokio::test]
async fn a_file_on_disk_the_client_cannot_read_is_asked_about_without_a_change() {
    let shown =
        delegated_write_requests("held-unread", Some("old"), |_| no_such_file(), |_| {}).await;
    assert_eq!(shown, [None]);
}

/// A new file that appears while the user looks at the change is asked about again.
#[tokio::test]
async fn a_new_file_that_appears_before_the_answer_is_asked_about_again() {
    let on_disk = delegated_write_requests(
        "held-appears-disk",
        None,
        |_| no_such_file(),
        |file| std::fs::write(file, "theirs").unwrap(),
    )
    .await;
    assert_eq!(on_disk, [Some((Value::Null, json!("new"))), None]);
    let in_client = delegated_write_requests(
        "held-appears-client",
        None,
        |read| match read {
            0 => no_such_file(),
            _ => Reply::Result(json!({"content": "theirs"})),
        },
        |_| {},
    )
    .await;
    assert_eq!(
        in_client,
        [
            Some((Value::Null, json!("new"))),
            Some((json!("theirs"), json!("new")))
        ]
    );
}

/// A client that answers no second read did not say the file changed: the answer given stands.
#[tokio::test]
async fn a_client_silent_after_the_answer_is_not_asked_again() {
    let shown = delegated_write_requests(
        "held-silent-after",
        Some("old"),
        |read| match read {
            0 => Reply::Result(json!({"content": "old"})),
            _ => Reply::Never,
        },
        |_| {},
    )
    .await;
    assert_eq!(shown, [Some((json!("old"), json!("new")))]);
}
