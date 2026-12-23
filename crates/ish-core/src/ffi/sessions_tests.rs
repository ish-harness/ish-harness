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
    /// The request bodies the server received, in order.
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Model {
    fn new(reply: &str) -> Self {
        Self::scripted(vec![chat_reply(reply, 3, 2)])
    }

    /// Answers the n-th request with the n-th reply (the last one repeats).
    fn scripted(replies: Vec<String>) -> Self {
        let requests: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let replies = Arc::new(replies);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let log = requests.clone();
        std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let replies = replies.clone();
                        let log = log.clone();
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
                            let n = {
                                let mut log = log.lock().unwrap();
                                log.push(String::from_utf8_lossy(&request).into_owned());
                                log.len() - 1
                            };
                            let reply = &replies[n.min(replies.len() - 1)];
                            let _ = stream.write_all(reply.as_bytes());
                        });
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        Model {
            url,
            stop,
            requests,
        }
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
    // an empty token is a configuration error, never "a token is set" (which any bearer would meet)
    for token in ["", "  "] {
        let refused = failure(
            "session.serve_http",
            json!({"agent": agent, "options": {"port": 0, "auth_token": token}}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{token:?}: {refused}");
    }

    // A token no other test's server knows: an authenticated answer can only come from this server.
    let token = format!("t-{}", uuid::Uuid::new_v4().simple());
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "auth_token": token}}),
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
    // a session this server made answers its owner
    let created = authorized_request(port, &token, "POST", "/api/sessions", "{}")
        .expect("the server is listening");
    assert!(created.starts_with("HTTP/1.1 200"), "{created}");
    let body = &created[created.find("\r\n\r\n").unwrap() + 4..];
    let id = serde_json::from_str::<Value>(body).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let config = format!("/api/sessions/{id}/config");
    let answer = authorized_request(port, &token, "GET", &config, "").unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    data("handle.close", json!({"handle": handle}));
    // The server no longer listens: its address refuses the connection, or (when another test's
    // listener took the freed port meanwhile) answers as a server that knows neither token nor session.
    if let Some(answer) = authorized_request(port, &token, "GET", &config, "") {
        assert!(!answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
    assert_eq!(
        failure("session.http.address", json!({"handle": handle}))["code"],
        "invalid_argument"
    );
    data("handle.close", json!({"handle": persistence}));
}

/// One request to 127.0.0.1:`port` with the bearer `token`: the raw answer, or `None` when nothing
/// listens there.
fn authorized_request(
    port: u64,
    token: &str,
    method: &str,
    path: &str,
    body: &str,
) -> Option<String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    Some(answer)
}

/// A turn of the session: the prompt, drained to its end.
fn run_turn(handle: &str, text: &str) {
    let turn = data("session.prompt", json!({"handle": handle, "text": text}));
    drain(turn["stream"].as_str().unwrap());
}

#[test]
fn a_session_with_only_search_tools_pages_a_stored_output_in_its_second_turn() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let created = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    );
    let sandbox = created["handle"].as_str().unwrap().to_string();
    let catalog = data(
        "sandbox.tools",
        json!({"handle": sandbox, "tool_toggles": {"ls": true, "grep": true, "glob": true}}),
    );
    let tools: Vec<Value> = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| ["grep", "glob", "ls"].contains(&tool["name"].as_str().unwrap()))
        .cloned()
        .collect();
    assert_eq!(tools.len(), 3);
    // A stored 300 KB output (100 bytes a line, 512 lines a page), as a capped call leaves it.
    let rows: Vec<String> = (1..=3100)
        .map(|i| format!("row {i:05} {}", "x".repeat(89)))
        .collect();
    let path = super::global_registry()
        .sandboxes
        .get(&sandbox)
        .unwrap()
        .store_and_cap("grep", (rows.join("\n") + "\n").as_bytes())
        .unwrap()
        .1
        .unwrap()
        .raw_output_path
        .to_string_lossy()
        .into_owned();
    let mut replies = vec![chat_reply("noted", 3, 2)];
    for offset in [1, 513, 1025, 1537, 2049, 2561, 3073] {
        replies.push(chat_tool_call_reply(
            "read",
            &json!({"path": path, "offset": offset}),
        ));
    }
    replies.push(chat_reply("read it all", 3, 2));
    let model = Model::scripted(replies);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();

    run_turn(&handle, "first");
    run_turn(&handle, "page the stored output");
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 9, "one reply, seven reads, one answer");
    for request in &requests {
        assert!(
            request.contains("\"name\":\"read\""),
            "the output-folder read is offered every turn"
        );
    }
    let last = requests.last().unwrap();
    assert!(last.contains("row 03100"), "the last row was read");
    assert!(!last.contains("Access denied"), "no read was refused");
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn a_session_keeps_the_handles_of_its_agent_after_their_sdk_objects_are_released() {
    // `new Agent().withContext(new Context(o)).startSession()`: the Context object is collected and its
    // finalizer releases the handle; the session's next turn still resolves it.
    let model = Model::new("still here");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let context = data("context.create", json!({}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let mut agent = agent(&model, &persistence);
    agent["context_handle"] = json!(context);
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    for released in [&context, &persistence] {
        // Pinned by the session: the release is pending, the handle stays open.
        assert_eq!(
            data("handle.release", json!({"handle": released}))["closed"],
            false
        );
    }
    for _ in 0..2 {
        let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
        let stream = turn["stream"].as_str().unwrap().to_string();
        drain(&stream);
        let result = call("agent.stream.result", json!({"stream": stream}));
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["data"]["content"], "still here");
        data("handle.close", json!({"handle": stream}));
    }
    assert!(super::global_registry().contexts.contains_key(&context));
    // The session ends: its pins drop and the released handles close (each once).
    data("handle.close", json!({"handle": handle}));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while super::global_registry().contexts.contains_key(&context)
        || super::global_registry()
            .persistence
            .contains_key(&persistence)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "released handles stayed open after the session ended"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(super::handles::pin_count(&context), 0);
    assert_eq!(
        data("handle.close", json!({"handle": context}))["closed"],
        false
    );
}

#[test]
fn a_session_that_fails_to_start_leaves_no_pin() {
    let context = data("context.create", json!({}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    // A host function: refused after the definition was read.
    let refused = failure(
        "session.start",
        json!({"agent": {"name": "x", "context_handle": context,
                         "tools": [{"name": "host_tool", "description": "runs in the host"}]}}),
    );
    assert_eq!(refused["code"], "invalid_request", "{refused}");
    assert_eq!(super::handles::pin_count(&context), 0);
    // Nothing pins it: a release closes it at once.
    assert_eq!(
        data("handle.release", json!({"handle": context}))["closed"],
        true
    );
    assert!(!super::global_registry().contexts.contains_key(&context));
}

/// A job a session's `bash` call leaves running is the session's: listed with its command, tracking and log,
/// and ended through the session (the call runs through the sandbox's job supervisor).
#[test]
fn a_sessions_bash_job_is_listed_and_ended_through_the_session() {
    use super::sse_fixtures::chat_tool_call_reply;
    let shell = crate::caps::shell::resolve_shell();
    if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let created = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    );
    let sandbox = created["handle"].as_str().unwrap().to_string();
    let catalog = data("sandbox.tools", json!({"handle": sandbox}));
    let tools: Vec<Value> = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "bash")
        .cloned()
        .collect();
    assert_eq!(tools.len(), 1, "{catalog}");
    let model = Model::scripted(vec![
        chat_tool_call_reply(
            "bash",
            &json!({"command": "sleep 94 > /dev/null 2>&1 &\necho started"}),
        ),
        chat_reply("done", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    run_turn(&handle, "start a job");
    let mut jobs = Value::Null;
    for _ in 0..100 {
        jobs = data("session.jobs", json!({"handle": handle}))["jobs"].clone();
        if jobs.as_array().is_some_and(|j| !j.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let listed = jobs.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{jobs}");
    assert_eq!(listed[0]["state"], "running", "{jobs}");
    assert!(listed[0]["log_path"].is_string(), "{jobs}");
    let expected = if cfg!(target_os = "linux") {
        "subreaper"
    } else if cfg!(target_os = "macos") {
        "session"
    } else {
        "job_object"
    };
    assert_eq!(listed[0]["tracking"], expected, "{jobs}");
    let id = listed[0]["id"].as_str().unwrap().to_string();
    data("session.end_job", json!({"handle": handle, "job_id": id}));
    assert_eq!(
        data("session.jobs", json!({"handle": handle}))["jobs"],
        json!([])
    );
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
}

/// A model server that answers each request with `reply` only once the test opens its gate.
fn gated_model(reply: &str) -> (String, std::sync::mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (open_tx, open_rx) = std::sync::mpsc::channel::<()>();
    let reply = reply.to_string();
    std::thread::spawn(move || {
        let mut opened = false;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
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
            if !opened {
                opened = open_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .is_ok();
            }
            let _ = stream.write_all(chat_reply(&reply, 3, 2).as_bytes());
        }
    });
    (url, open_tx)
}

fn session_is_open(handle: &str) -> bool {
    call("session.config", json!({ "handle": handle }))["ok"] == true
}

fn wait_closed(handle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while session_is_open(handle) {
        assert!(
            std::time::Instant::now() < deadline,
            "the released session never closed"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_prompt_stream_read_after_its_session_is_released_delivers_the_whole_turn() {
    let (url, open) = gated_model("the whole reply");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "release-turn",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": url, "api_key": "fixture"},
        "persistence_handle": persistence,
    });
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let stream = data("session.prompt", json!({"handle": handle, "text": "hi"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    // The Session object is collected while its turn waits for the model: the turn keeps it open.
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    assert!(session_is_open(&handle));
    open.send(()).unwrap();
    drain(&stream);
    let result = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["content"], "the whole reply");
    assert_eq!(result["data"]["stop_reason"], "end_turn");
    // The turn is over: the released session closes.
    wait_closed(&handle);
    data("handle.close", json!({"handle": stream}));
    data("handle.close", json!({"handle": persistence}));
}

/// A released session whose turn already ended stays open until the turn's stream is read to the
/// end (or released): the order of the reader's calls, not the speed of the model, decides it.
fn released_session_with_an_ended_unread_turn() -> (tempfile::TempDir, String, String, String) {
    let (url, open) = gated_model("the whole reply");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "release-ended-turn",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": url, "api_key": "fixture"},
        "persistence_handle": persistence,
    });
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let stream = data("session.prompt", json!({"handle": handle, "text": "hi"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    open.send(()).unwrap();
    // The turn ends while nobody reads its stream: the session stays open all the while.
    for _ in 0..50 {
        assert!(
            session_is_open(&handle),
            "the released session closed before its stream was read to the end"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    (dir, handle, stream, persistence)
}

#[test]
fn a_released_session_stays_open_until_its_ended_turn_is_read_to_the_end() {
    let (_dir, handle, stream, persistence) = released_session_with_an_ended_unread_turn();
    let events = drain(&stream);
    assert_eq!(events.last().unwrap()["event_type"], "turn_end");
    let result = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["data"]["stop_reason"], "end_turn", "{result}");
    wait_closed(&handle);
    data("handle.close", json!({"handle": stream}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn a_released_session_closes_when_its_unread_ended_turn_is_released() {
    let (_dir, handle, stream, persistence) = released_session_with_an_ended_unread_turn();
    data("handle.release", json!({"handle": stream}));
    wait_closed(&handle);
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn an_event_stream_keeps_its_released_session_open_until_it_is_released() {
    let model = Model::new("logged");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let handle = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    drain(&turn);
    data("handle.close", json!({"handle": turn}));
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    assert!(session_is_open(&handle));
    let first = data("session.events.advance", json!({"stream": log}))["event"].clone();
    assert_eq!(first["kind"], "turn_start");
    // The reader goes away: the session it kept open closes.
    data("handle.release", json!({"handle": log}));
    wait_closed(&handle);
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn more_sessions_than_runtime_workers_blocked_in_sandbox_tools_at_once_all_finish() {
    use super::sse_fixtures::chat_tool_call_reply;
    let shell = crate::caps::shell::resolve_shell();
    if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let sandbox = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let catalog = data("sandbox.tools", json!({"handle": sandbox}));
    let tools: Vec<Value> = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "bash")
        .cloned()
        .collect();
    let sessions = super::shared_runtime_workers() + 4;
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut handles = Vec::new();
    let mut models = Vec::new();
    for index in 0..sessions {
        let model = Model::scripted(vec![
            chat_tool_call_reply("bash", &json!({"command": "sleep 2; echo slept"})),
            chat_reply(&format!("done {index}"), 3, 2),
        ]);
        let mut agent = agent(&model, &persistence);
        agent["name"] = json!(format!("blocking-{index}"));
        agent["tools"] = json!(tools);
        handles.push(
            data("session.start", json!({"agent": agent}))["handle"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        models.push(model);
    }
    // Every turn calls its sandbox tool at the same time; each tool waits on the shared runtime.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    for (index, handle) in handles.iter().enumerate() {
        let (handle, done_tx) = (handle.clone(), done_tx.clone());
        std::thread::spawn(move || {
            let stream = data("session.prompt", json!({"handle": handle, "text": "go"}))["stream"]
                .as_str()
                .unwrap()
                .to_string();
            drain(&stream);
            let result = call("agent.stream.result", json!({"stream": stream}));
            let _ = done_tx.send((index, result));
        });
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    for _ in 0..sessions {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let (index, result) = done_rx
            .recv_timeout(left)
            .expect("sessions blocked in sandbox tools starved the shared runtime");
        assert_eq!(
            result["data"]["content"],
            format!("done {index}"),
            "{result}"
        );
    }
    for handle in handles {
        data("handle.close", json!({"handle": handle}));
    }
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
    drop(models);
}

/// `session.events.advance` on a thread of its own, waited for at most `seconds`.
fn advance_within(log: &str, seconds: u64) -> Value {
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let log = log.to_string();
    std::thread::spawn(move || {
        let _ = taken_tx.send(call("session.events.advance", json!({ "stream": log })));
    });
    taken_rx
        .recv_timeout(std::time::Duration::from_secs(seconds))
        .expect("session.events.advance never returned")
}

/// An event stream whose session was released ends once no turn runs: `for event in
/// session.events()` ends after the logged events instead of waiting forever for events no one can
/// cause, and the session closes when the stream goes.
#[test]
fn an_event_stream_of_a_released_idle_session_ends_after_the_logged_events() {
    let model = Model::new("logged");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let handle = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    run_turn(&handle, "hi");
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    // While its session is held the stream waits for more (a turn may come).
    let first = advance_within(&log, 10);
    assert_eq!(first["data"]["event"]["kind"], "turn_start", "{first}");
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    let mut kinds = vec![first["data"]["event"]["kind"].clone()];
    loop {
        let taken = advance_within(&log, 10);
        assert_eq!(taken["ok"], true, "{taken}");
        if taken["data"]["event"].is_null() {
            break;
        }
        kinds.push(taken["data"]["event"]["kind"].clone());
    }
    assert_eq!(kinds.last().unwrap(), "turn_end", "{kinds:?}");
    assert!(session_is_open(&handle));
    // The consumer's loop ended and its stream goes: the session closes.
    data("handle.release", json!({"handle": log}));
    wait_closed(&handle);
    data("handle.close", json!({"handle": persistence}));
}

static CLOSING_SESSION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static CLOSE_TOOK: std::sync::Mutex<Option<std::sync::mpsc::Sender<std::time::Duration>>> =
    std::sync::Mutex::new(None);

/// A host policy engine that, asked about a tool argument, closes the session from its handler (on
/// a thread of the host's, as every SDK runs handlers) before it answers.
unsafe extern "C" fn closing_policy_engine(
    id: u64,
    name: *const std::os::raw::c_char,
    _args: *const std::os::raw::c_char,
    _: *mut std::os::raw::c_void,
) {
    if id == 0 || std::ffi::CStr::from_ptr(name).to_string_lossy() != "policy_engine" {
        return;
    }
    let Some(session) = CLOSING_SESSION.lock().unwrap().take() else {
        std::thread::spawn(move || {
            super::completion::finish(id, Ok("true".into()));
        });
        return;
    };
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        call("handle.close", json!({ "handle": session }));
        let took = started.elapsed();
        if let Some(sender) = CLOSE_TOOK.lock().unwrap().take() {
            let _ = sender.send(took);
        }
        super::completion::finish(id, Ok("true".into()));
    });
}

/// Closing a session from inside its own host callback (its data policy's engine, answering a request
/// of the session's running turn) does not wait for that callback: the close stops it.
#[test]
fn closing_a_session_from_its_own_policy_engine_does_not_wait_for_the_engine() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let sandbox = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let tools: Vec<Value> = data(
        "sandbox.tools",
        json!({"handle": sandbox, "tool_toggles": {"ls": true}}),
    )["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "ls")
        .cloned()
        .collect();
    let policy = data("data_policy.create", json!({}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let options =
        std::ffi::CString::new(json!({"owner": policy, "handler": "policy_engine"}).to_string())
            .unwrap();
    let opened = unsafe {
        super::c_api::ish_ffi_host_callback_open_completion(
            options.as_ptr(),
            Some(closing_policy_engine),
            std::ptr::null_mut(),
            0,
        )
    };
    let text = unsafe {
        std::ffi::CStr::from_ptr(opened)
            .to_string_lossy()
            .into_owned()
    };
    unsafe { super::ish_ffi_free(opened) };
    assert!(text.contains("\"ok\":true"), "{text}");
    let model = Model::scripted(vec![
        chat_tool_call_reply("ls", &json!({"path": "."})),
        chat_reply("listed", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    agent["data_policy_handle"] = json!(policy);
    agent["sanitize_literal_arguments"] = json!(true);
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let (took_tx, took_rx) = std::sync::mpsc::channel();
    *CLOSE_TOOK.lock().unwrap() = Some(took_tx);
    *CLOSING_SESSION.lock().unwrap() = Some(handle.clone());
    let turn = data("session.prompt", json!({"handle": handle, "text": "list"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let (drained_tx, drained_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = drained_tx.send(drain(&turn));
    });
    let took = took_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the policy engine was never asked, or its close never returned");
    assert!(
        took < std::time::Duration::from_secs(3),
        "closing the session from its policy engine took {took:?}"
    );
    assert!(!session_is_open(&handle));
    drained_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the closed session's turn stream never ended");
    data("handle.close", json!({"handle": policy}));
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
}

/// A reader waiting on the event stream of an idle session does not wake on a timer: it looks again
/// only when a pin on the session drops or its release arrives, and then ends at once.
#[test]
fn a_waiting_event_stream_of_an_idle_session_sleeps_until_its_session_is_released() {
    let model = Model::new("idle");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let handle = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = checks.clone();
    super::test_pause::set("events.orphan_check", &handle, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let log = data("session.events", json!({"handle": handle}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    // The reader takes whatever is logged, then waits.
    let (ended_tx, ended_rx) = std::sync::mpsc::channel();
    let read = log.clone();
    let reader = std::thread::spawn(move || loop {
        let taken = call("session.events.advance", json!({ "stream": read }));
        if taken["ok"] != true || taken["data"]["event"].is_null() {
            let _ = ended_tx.send(taken);
            return;
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while checks.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the reader never waited"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let waiting = checks.load(Ordering::SeqCst);
    // A held, idle session: the waiting reader has nothing to look at again.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let woken = checks.load(Ordering::SeqCst) - waiting;
    assert!(
        woken <= 1,
        "the waiting reader woke {woken} times in 300 ms"
    );
    // Its release wakes the reader, which ends.
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    let ended = ended_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the reader of a released idle session never ended");
    reader.join().unwrap();
    super::test_pause::clear(&handle);
    assert_eq!(ended["ok"], true, "{ended}");
    data("handle.release", json!({"handle": log}));
    wait_closed(&handle);
    data("handle.close", json!({"handle": persistence}));
}

/// A prompt whose pump thread cannot start fails with that error instead of panicking, and the
/// session records nothing of it.
#[test]
fn a_prompt_that_gets_no_pump_thread_fails_and_records_nothing() {
    // Connections wait in the listener's backlog: no request is ever answered.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "session-test",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture",
            "base_url": format!("http://{}/v1", silent.local_addr().unwrap()), "api_key": "fixture"},
        "persistence_handle": persistence,
    });
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let refused = super::test_pause::refuse_threads("ish-session-prompt");
    let failed = failure("session.prompt", json!({"handle": handle, "text": "hi"}));
    assert_eq!(
        failed["error"],
        "failed to start ish-session-prompt thread: refused"
    );
    drop(refused);
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    // Closing the session ends its log.
    data("handle.close", json!({"handle": handle}));
    loop {
        let event = advance_within(&log, 20)["data"]["event"].clone();
        if event == Value::Null {
            break;
        }
        assert_ne!(event["kind"], "turn_start", "{event}");
        assert!(!event.to_string().contains("\"hi\""), "{event}");
    }
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": persistence}));
}

/// The token that stops a session's host requests when it is closed belongs to that session: closing
/// another session with the same id (one of another host on the same store, or an earlier one that
/// was closed and loaded again) leaves it in place and not cancelled.
#[test]
fn closing_a_session_leaves_the_closing_token_of_another_with_the_same_id() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let load = |agent: &Value, id: &Value| {
        data("session.load", json!({"agent": agent, "session_id": id}))["handle"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // Two hosts (two agent definitions) on one store, each with the session live.
    let started = data("session.start", json!({"agent": agent}));
    let (first, id) = (started["handle"].as_str().unwrap(), &started["session_id"]);
    let mut other_agent = agent.clone();
    other_agent["name"] = json!("session-test-other");
    let other = load(&other_agent, id);
    let token =
        super::sessions::closing_token_of(&other).expect("an open session has a closing token");
    data("handle.close", json!({"handle": first}));
    assert!(!token.is_cancelled());
    assert!(super::sessions::closing_token_of(&other).is_some());
    data("handle.close", json!({"handle": other}));
    assert!(token.is_cancelled());

    // One host: a handle left over from a session closed through another handle, then loaded again.
    let stale = load(&agent, id);
    let closer = load(&agent, id);
    data("handle.close", json!({"handle": closer}));
    let again = load(&agent, id);
    let token =
        super::sessions::closing_token_of(&again).expect("an open session has a closing token");
    data("handle.close", json!({"handle": stale}));
    assert!(!token.is_cancelled());
    assert!(super::sessions::closing_token_of(&again).is_some());
    data("handle.close", json!({"handle": again}));
    assert!(token.is_cancelled());
    data("handle.close", json!({"handle": persistence}));
}
