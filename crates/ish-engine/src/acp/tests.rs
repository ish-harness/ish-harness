//! ACP conformance suite (Rust level): an in-memory mock client against `serve_acp`. Every message in
//! both directions goes through the vendored official schema (see `test_support`).

use super::pump::answer_from_client;
use super::test_support::*;
use crate::session::tests::{call, response, text, FixedTool, WaitTool};
use crate::session::{ProcessJobs, SessionHost, SessionHostConfig, SessionStore};
use crate::types::ModelResponse;
use ish_data_plane::acp::mapping::{self, Mapper, Outbound};
use ish_data_plane::events::{
    ContentPart, JobInfo, McpServerSpec, NameValue, StopReason, UiErrorCode,
};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn no_caps() -> Value {
    json!({})
}

fn all_caps() -> Value {
    json!({"fs": {"readTextFile": true, "writeTextFile": true}, "terminal": true})
}

fn defaults() -> Options {
    Options::default()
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
        assert_eq!(method["type"], "env_var");
        assert_eq!(method["id"], format!("env_var:{name}"));
        assert_eq!(method["vars"][0]["name"], name);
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
async fn authenticate_succeeds_with_the_variable_set_and_fails_with_auth_required() {
    let mut env = HashMap::new();
    env.insert("ISH_TEST_KEY".to_string(), "value".to_string());
    env.insert("EMPTY_KEY".to_string(), String::new());
    let s = setup(
        vec![],
        vec![],
        Options {
            auth: vec![
                "ISH_TEST_KEY".into(),
                "OTHER_KEY".into(),
                "EMPTY_KEY".into(),
            ],
            env,
            ..defaults()
        },
    );
    s.client.initialize(no_caps()).await;
    s.client
        .request("authenticate", json!({"methodId": "env_var:ISH_TEST_KEY"}))
        .await
        .expect("a set variable authenticates");
    for unset in ["OTHER_KEY", "EMPTY_KEY"] {
        let error = s
            .client
            .request(
                "authenticate",
                json!({"methodId": format!("env_var:{unset}")}),
            )
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), (-32000, "auth_required".to_string()));
        assert!(
            error["message"].as_str().unwrap().contains(unset),
            "{error}"
        );
    }
    let unknown = s
        .client
        .request("authenticate", json!({"methodId": "password"}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], -32602);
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
    let s = setup(
        vec![],
        vec![],
        Options {
            commands: vec![json!({"name": "help", "description": "Show help"})],
            ..defaults()
        },
    );
    s.client.initialize(no_caps()).await;
    let result = s
        .client
        .request("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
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
    assert_eq!(modes, ["auto", "ask", "readonly"]);
    let options = result["configOptions"].as_array().unwrap();
    let effort = options.iter().find(|o| o["id"] == "effort").unwrap();
    assert_eq!(
        (effort["type"].as_str(), effort["currentValue"].as_str()),
        (Some("select"), Some("medium"))
    );
    let verbose = options.iter().find(|o| o["id"] == "verbose").unwrap();
    assert_eq!(
        (verbose["type"].as_str(), verbose["currentValue"].as_bool()),
        (Some("boolean"), Some(false))
    );
    s.client
        .wait_until("available_commands_update", |_| {
            s.client.updates(&id).iter().any(|u| {
                u["sessionUpdate"] == "available_commands_update"
                    && u["availableCommands"][0]["name"] == "help"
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
    s.client.set_handler(select_option(option));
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
        [
            ("allow_once", "allow_once"),
            ("allow_always", "allow_always"),
            ("reject_once", "reject_once"),
            ("reject_always", "reject_always")
        ]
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

#[tokio::test]
async fn permission_allow_always_asks_once_per_session() {
    let (s, bash, id, reply) = ask_mode_turn("allow_always", 2).await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(bash_calls(&bash), 2);
    assert_eq!(permission_requests(&s.client).len(), 1);
    // the decision is the session's: a second session still asks
    assert_eq!(
        s.host
            .session(&id)
            .unwrap()
            .always_decisions()
            .get("bash")
            .map(String::as_str),
        Some("allow")
    );
    let other = s.client.new_session(json!([])).await;
    assert!(s
        .host
        .session(&other)
        .unwrap()
        .always_decisions()
        .is_empty());
    s.client.finish().await;
}

#[tokio::test]
async fn permission_reject_always_never_asks_again() {
    let (s, bash, id, reply) = ask_mode_turn("reject_always", 2).await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(bash_calls(&bash), 0);
    assert_eq!(permission_requests(&s.client).len(), 1);
    assert_eq!(
        s.host
            .session(&id)
            .unwrap()
            .always_decisions()
            .get("bash")
            .map(String::as_str),
        Some("reject")
    );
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
async fn an_unknown_permission_option_is_logged_and_the_request_stays_pending() {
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
    // a client answer naming an option ish never offered: rejected, still pending
    answer_from_client(
        &session,
        &request_id,
        Ok(json!({"outcome": {"outcome": "selected", "optionId": "maybe"}})),
    );
    assert_eq!(session.pending_permissions(), vec![request_id.clone()]);
    assert_eq!(
        session
            .answer_permission(&request_id, "maybe")
            .unwrap_err()
            .code,
        UiErrorCode::UnknownPermissionOption
    );
    answer_from_client(
        &session,
        &request_id,
        Ok(json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})),
    );
    let end = turn.finish().await.unwrap();
    assert_eq!(end.payload["stop_reason"], "end_turn");
    assert_eq!(bash_calls(&bash), 1);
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
    assert_eq!(verbose["currentValue"], true);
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
    session.end_job("j1").unwrap();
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
                Outbound::Permission { .. } => panic!("a replay never asks"),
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
            json!({"sessionId": id, "cwd": "/tmp", "mcpServers": []}),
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
        session.emit(
            "turn_start",
            json!({"turn_id": "t1", "prompt": [{"type": "text", "text": "do it"}]}),
        );
        session.emit("token", json!({"text": "partial", "attempt": 1}));
        session.emit(
            "tool_start",
            json!({"id": "c1", "name": "bash", "kind": "execute", "title": "ls", "arguments": {}, "locations": []}),
        );
        session.emit(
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
            json!({"sessionId": id, "cwd": "/tmp", "mcpServers": []}),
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
    assert_eq!(
        failed["_meta"]["ish"]["event"]["extra"]["status"],
        "interrupted"
    );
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
    session.emit(
        "turn_end",
        json!({"turn_id": "t", "stop_reason": reason, "message": format!("ended: {reason}")}),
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
    // the next prompt runs (and fails the same way): the session and the server are alive
    let again = client.prompt(&id, "y").await.unwrap_err();
    assert_eq!(error_code(&again), (-32603, "model_failure".to_string()));
    client.finish().await;
}

#[tokio::test]
async fn a_context_overflow_is_a_context_overflow_error() {
    let (client, _host) = serve_model(Arc::new(FailingModel("the context window was exceeded")));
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
            json!({"sessionId": "nope", "cwd": "/tmp", "mcpServers": []}),
        ),
    ];
    for (method, params) in cases {
        let error = s.client.request(method, params).await.unwrap_err();
        assert_eq!(
            error_code(&error),
            (-32602, "session_not_found".to_string()),
            "{method}"
        );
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
async fn invalid_request_for_an_empty_prompt_an_unsupported_block_and_a_second_prompt() {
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
    assert_eq!(error_code(&empty), (-32600, "invalid_request".to_string()));
    let audio = s
        .client
        .request(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(error_code(&audio), (-32600, "invalid_request".to_string()));

    let entered = started.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let first = s.client.start_prompt(&id, "run");
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the tool started");
    let second = s.client.prompt(&id, "again").await.unwrap_err();
    assert_eq!(error_code(&second), (-32600, "invalid_request".to_string()));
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
    let (output, code) = backend
        .run_command(&id, "echo hi", Some("/work"), None)
        .await
        .unwrap();
    assert_eq!((output.as_str(), code), ("hi\n", Some(3)));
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
        json!({"sessionId": id, "command": "sh", "args": ["-c", "echo hi"], "cwd": "/work"})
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
    let (output, code) = backend
        .run_command(&id, "sleep 100", None, Some(100))
        .await
        .unwrap();
    assert_eq!(code, None);
    assert!(
        output.starts_with("partial") && output.contains("stopped"),
        "{output}"
    );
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
    let events = s.host.stored_events(&id, 0).unwrap();
    let end = events
        .iter()
        .rfind(|e| e.kind == "turn_end")
        .expect("the turn ended");
    assert_eq!(end.payload["stop_reason"], "cancelled");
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
            json!({"sessionId": id, "cwd": "/tmp", "mcpServers": []}),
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
