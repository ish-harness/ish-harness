//! `session.*` operations against a loopback stub model: no provider, no network beyond 127.0.0.1.

use super::ish_invoke_json;
use super::sse_fixtures::chat_reply;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A model server answering every request with `reply` until dropped.
struct Model {
    url: String,
    stop: Arc<AtomicBool>,
}

impl Model {
    fn new(reply: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reply = chat_reply(reply, 3, 2);
        std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let reply = reply.clone();
                        std::thread::spawn(move || {
                            stream.set_nonblocking(false).unwrap();
                            let mut request = Vec::new();
                            let mut buffer = [0u8; 8192];
                            // read the head and the body it announces
                            loop {
                                let read = stream.read(&mut buffer).unwrap_or(0);
                                if read == 0 {
                                    break;
                                }
                                request.extend_from_slice(&buffer[..read]);
                                let text = String::from_utf8_lossy(&request).to_string();
                                if let Some(at) = text.find("\r\n\r\n") {
                                    let length = text[..at]
                                        .lines()
                                        .find_map(|line| {
                                            line.to_ascii_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse::<usize>().ok())
                                        })
                                        .unwrap_or(0);
                                    if request.len() >= at + 4 + length {
                                        break;
                                    }
                                }
                            }
                            let _ = stream.write_all(reply.as_bytes());
                        });
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        Model { url, stop }
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let out = call(op, payload);
    assert_eq!(out["ok"], true, "{op}: {out}");
    out["data"].clone()
}

fn failure(op: &str, payload: Value) -> Value {
    let out = call(op, payload);
    assert_eq!(out["ok"], false, "{op} should fail: {out}");
    out
}

/// A scratch store: a persistence handle on a temp file, so a test never touches the user's session store.
fn store(dir: &tempfile::TempDir) -> String {
    let path = dir.path().join("sessions.db");
    data(
        "persistence.create",
        json!({"path": path.to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string()
}

fn agent(model: &Model, persistence: &str) -> Value {
    json!({
        "name": "session-test",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
        "persistence_handle": persistence,
    })
}

fn drain(stream: &str) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let taken = data("agent.stream.advance", json!({"stream": stream}));
        if taken["event"].is_null() {
            return events;
        }
        events.push(taken["event"].clone());
    }
}

#[test]
fn a_session_runs_turns_and_reports_its_log() {
    let model = Model::new("hello from the stub");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);

    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    assert!(handle.starts_with("agent_session_"));
    assert_eq!(opened["last_sequence"], 0);
    let session_id = opened["session_id"].as_str().unwrap().to_string();

    // a turn: its stream carries the session events and its result is the run response
    let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
    let stream = turn["stream"].as_str().unwrap().to_string();
    let events = drain(&stream);
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds.first(), Some(&"turn_start"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"turn_end"), "{kinds:?}");
    assert!(events
        .iter()
        .all(|e| e["session_id"] == session_id.as_str()));
    let result = data("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["content"], "hello from the stub");
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(result["background_jobs"], json!([]));

    // the full log, from a sequence, ends when the session closes
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    );
    let log = log["stream"].as_str().unwrap().to_string();
    assert!(log.starts_with("session_events_"));
    let first = data("session.events.advance", json!({"stream": log}))["event"].clone();
    assert_eq!(first["sequence"], 1);
    assert_eq!(first["session_id"], session_id.as_str());
    assert_eq!(first["kind"], "turn_start");

    // prompt parts are the same turn with typed parts; a reasoning part is not a prompt part
    let turn = data(
        "session.prompt_parts",
        json!({"handle": handle, "parts": [{"type": "text", "text": "again"}]}),
    );
    let stream = turn["stream"].as_str().unwrap().to_string();
    drain(&stream);
    assert_eq!(
        data("agent.stream.result", json!({"stream": stream}))["content"],
        "hello from the stub"
    );
    let refused = failure(
        "session.prompt_parts",
        json!({"handle": handle, "parts": [{"type": "reasoning", "text": "x"}]}),
    );
    assert_eq!(refused["code"], "invalid_request", "{refused}");

    // closing the session ends a reader of its log
    data("handle.close", json!({"handle": handle}));
    let mut ended = false;
    for _ in 0..200 {
        if data("session.events.advance", json!({"stream": log}))["event"].is_null() {
            ended = true;
            break;
        }
    }
    assert!(ended, "the log reader never ended");
    data("handle.close", json!({"handle": log}));
    assert_eq!(
        failure("session.cancel", json!({"handle": handle}))["code"],
        "invalid_argument"
    );

    // the stored session loads again, with its log
    let loaded = data(
        "session.load",
        json!({"agent": agent, "session_id": session_id}),
    );
    assert_eq!(loaded["session_id"], session_id.as_str());
    assert!(loaded["last_sequence"].as_u64().unwrap() > 1);
    let missing = failure(
        "session.load",
        json!({"agent": agent, "session_id": "nope"}),
    );
    assert_eq!(missing["code"], "session_not_found", "{missing}");
    data("handle.close", json!({"handle": loaded["handle"]}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn modes_config_permissions_and_jobs_answer_through_rust() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let opened = data(
        "session.start",
        json!({"agent": agent, "options": {"mode": "ask", "cwd": dir.path().to_str().unwrap()}}),
    );
    let handle = opened["handle"].clone();

    let set = data(
        "session.set_mode",
        json!({"handle": handle, "mode": "readonly"}),
    );
    assert_eq!(set["mode"], "readonly");
    let bad = failure(
        "session.set_mode",
        json!({"handle": handle, "mode": "yolo"}),
    );
    assert_eq!(bad["code"], "invalid_option_value", "{bad}");

    let options = data("session.config", json!({"handle": handle}))["options"].clone();
    let keys: Vec<&str> = options
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["key"].as_str().unwrap())
        .collect();
    assert!(
        keys.contains(&"model") && keys.contains(&"reasoning_effort"),
        "{keys:?}"
    );
    let changed = data(
        "session.set_config",
        json!({"handle": handle, "key": "reasoning_effort", "value": "high"}),
    );
    assert_eq!(changed["option"]["value"], "high");
    let invalid = failure(
        "session.set_config",
        json!({"handle": handle, "key": "reasoning_effort", "value": "sideways"}),
    );
    assert_eq!(invalid["code"], "invalid_option_value", "{invalid}");
    let unknown = failure(
        "session.set_config",
        json!({"handle": handle, "key": "nope", "value": 1}),
    );
    assert_eq!(unknown["code"], "unknown_option", "{unknown}");

    let unknown = failure(
        "session.answer_permission",
        json!({"handle": handle, "request_id": "perm_1", "option_id": "allow_once"}),
    );
    assert!(
        ["unknown_permission_option", "invalid_request"]
            .contains(&unknown["code"].as_str().unwrap()),
        "{unknown}"
    );

    assert_eq!(
        data("session.jobs", json!({"handle": handle}))["jobs"],
        json!([])
    );
    let missing = failure(
        "session.end_job",
        json!({"handle": handle, "job_id": "job_missing"}),
    );
    assert_eq!(missing["code"], "job_not_found", "{missing}");

    // cancelling with no turn running is a no-op
    data("session.cancel", json!({"handle": handle}));
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn an_agent_with_host_functions_is_refused_by_every_session_operation() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!([{"name": "host_tool", "description": "runs in the host"}]);
    for (op, payload) in [
        ("session.start", json!({"agent": agent})),
        ("session.load", json!({"agent": agent, "session_id": "x"})),
        ("session.serve_acp", json!({"agent": agent})),
        ("session.serve_http", json!({"agent": agent})),
    ] {
        let refused = failure(op, payload);
        assert_eq!(refused["code"], "invalid_request", "{op}: {refused}");
    }
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn the_http_server_listens_reports_its_address_and_closes() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);

    let refused = failure(
        "session.serve_http",
        json!({"agent": agent, "options": {"host": "0.0.0.0"}}),
    );
    assert_eq!(refused["code"], "invalid_request", "{refused}");

    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "auth_token": "t"}}),
    );
    let handle = served["handle"].as_str().unwrap().to_string();
    assert!(handle.starts_with("session_http_"));
    let port = served["port"].as_u64().unwrap();
    assert!(port > 0);
    assert_eq!(served["host"], "127.0.0.1");
    assert_eq!(served["url"], format!("http://127.0.0.1:{port}"));
    let address = data("session.http.address", json!({"handle": handle}));
    assert_eq!(address["port"], port);
    assert_eq!(address["url"], served["url"]);

    // an unauthenticated request is answered 401 by the listener
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    stream
        .write_all(b"POST /api/sessions HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");

    data("handle.close", json!({"handle": handle}));
    assert!(std::net::TcpStream::connect(("127.0.0.1", port as u16)).is_err());
    assert_eq!(
        failure("session.http.address", json!({"handle": handle}))["code"],
        "invalid_argument"
    );
    data("handle.close", json!({"handle": persistence}));
}
