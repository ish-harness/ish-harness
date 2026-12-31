//! `session.*` operations against a loopback stub model: no provider, no network beyond 127.0.0.1.

use super::ish_invoke_json;
use super::sse_fixtures::{chat_reply, chat_tool_call_reply};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

mod trajectory;

/// A model server answering every request with `reply` until dropped.
pub(super) struct Model {
    pub(super) url: String,
    stop: Arc<AtomicBool>,
    /// The request bodies the server received, in order.
    pub(super) requests: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Model {
    pub(super) fn new(reply: &str) -> Self {
        Self::scripted(vec![chat_reply(reply, 3, 2)])
    }

    /// Answers the n-th request with the n-th reply (the last one repeats).
    pub(super) fn scripted(replies: Vec<String>) -> Self {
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

pub(super) fn data(op: &str, payload: Value) -> Value {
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
pub(super) fn store(dir: &tempfile::TempDir) -> String {
    let path = dir.path().join("sessions.db");
    data(
        "persistence.create",
        json!({"path": path.to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) fn agent(model: &Model, persistence: &str) -> Value {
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
        let taken = data("agent.stream.advance", crate::ffi::stream::behind(stream));
        if taken["event"].is_null() {
            return events;
        }
        events.push(taken["event"].clone());
    }
}

#[test]
fn a_session_shows_and_sends_the_effort_in_force() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    for on_the_agent in [false, true] {
        let mut agent = agent(&model, &persistence);
        if on_the_agent {
            agent["reasoning_effort"] = json!("high");
        } else {
            agent["model_config"]["reasoning_effort"] = json!("high");
        }
        let opened = data("session.start", json!({"agent": agent}));
        let handle = opened["handle"].as_str().unwrap().to_string();
        let shown = || {
            let options = data("session.config", json!({"handle": handle}));
            let options = options["options"].as_array().unwrap().clone();
            let effort = options.into_iter().find(|o| o["key"] == "effort");
            effort.unwrap()["value"].clone()
        };
        let sent = || {
            run_turn(&handle, "hi");
            let requests = model.requests.lock().unwrap();
            let request = requests.last().unwrap();
            let body = &request[request.find("\r\n\r\n").unwrap() + 4..];
            serde_json::from_str::<Value>(body).unwrap()["reasoning_effort"].clone()
        };
        let set = |value: &str| {
            let change = json!({"handle": handle, "key": "effort", "value": value});
            data("session.set_config", change);
        };
        assert_eq!(shown(), "high");
        assert_eq!(sent(), "high");
        set("low");
        assert_eq!(shown(), "low");
        assert_eq!(sent(), "low");
        set("default");
        assert_eq!(shown(), "default");
        assert_eq!(sent(), Value::Null);
        set("high");
        assert_eq!(sent(), "high");
        data("handle.close", json!({"handle": handle}));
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
    assert_eq!(opened["last_sequence"], 1, "what confines its commands");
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
    let first = data(
        "session.events.advance",
        crate::ffi::stream::behind(log.clone()),
    )["event"]
        .clone();
    assert_eq!(first["sequence"], 1);
    assert_eq!(first["session_id"], session_id.as_str());
    assert_eq!(first["kind"], "sandbox_state");
    let second = data(
        "session.events.advance",
        crate::ffi::stream::behind(log.clone()),
    )["event"]
        .clone();
    assert_eq!(second["kind"], "turn_start");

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
        if data(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )["event"]
            .is_null()
        {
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

/// The parts a session tells a prompt in are the parts it takes: through `prompt_parts`, `enqueue`
/// and `update_queued` they come back as sent, and nothing of them is refused or dropped silently.
#[test]
fn the_parts_a_session_tells_are_the_parts_it_takes() {
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let parts = json!([
        {"type": "text", "text": "look"},
        {"type": "image", "data": PIXEL, "media_type": "image/png", "uri": "file:///dot.png"},
        {"type": "resource_link", "uri": "file:///a.md", "name": "a.md", "mime_type": "text/markdown",
         "description": "notes"},
        {"type": "resource", "uri": "file:///b.rs", "text": "fn b() {}", "mime_type": "text/x-rust"},
        {"type": "resource", "uri": "file:///c.bin", "blob": "AAE="},
    ]);
    let refused = [
        (json!({"type": "reasoning", "text": "x"}), "invalid_request"),
        (json!({"type": "later_kind"}), "invalid_request"),
        // a member of another kind would be dropped: it is one the kind does not declare
        (
            json!({"type": "text", "text": "x", "uri": "file:///a"}),
            "invalid_argument",
        ),
    ];
    let (url, answer_now) = gated_model("seen");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "parts", "persistence_handle": persistence,
        "model_config": {"provider": "openai_chat", "name": "gpt-4.1", "base_url": url, "api_key": "k"},
    });
    let handle = data("session.start", json!({"agent": agent}))["handle"].clone();

    // the turn waits for the model, so what is enqueued stays in the queue
    let turn = data(
        "session.prompt_parts",
        json!({"handle": handle, "parts": parts}),
    );
    let queued = data("session.enqueue", json!({"handle": handle, "parts": parts}));
    let id = queued["message_id"].clone();
    assert_eq!(
        data("session.queue", json!({"handle": handle}))["messages"][0]["parts"],
        parts
    );
    let mut edited = parts.clone();
    edited[0]["text"] = json!("look again");
    let changed = data(
        "session.update_queued",
        json!({"handle": handle, "message_id": id, "parts": edited}),
    );
    assert_eq!(changed["parts"], edited);

    for (part, code) in &refused {
        let requests = [
            (
                "session.prompt_parts",
                json!({"handle": handle, "parts": [part]}),
            ),
            (
                "session.enqueue",
                json!({"handle": handle, "parts": [part]}),
            ),
            (
                "session.update_queued",
                json!({"handle": handle, "message_id": id, "parts": [part]}),
            ),
        ];
        for (operation, request) in requests {
            let answer = failure(operation, request);
            assert_eq!(answer["code"], *code, "{operation} {part}: {answer}");
        }
    }
    for (operation, message) in [
        ("session.prompt_parts", false),
        ("session.enqueue", false),
        ("session.update_queued", true),
    ] {
        let mut payload = json!({"handle": handle, "parts": parts});
        if message {
            payload["message_id"] = id.clone();
        }
        let checked = data(
            "abi.validate",
            json!({"operation": operation, "payload": payload}),
        );
        assert_eq!(checked["valid"], true, "{operation}: {checked}");
    }

    answer_now.send(()).unwrap();
    let events = drain(turn["stream"].as_str().unwrap());
    let started = events
        .iter()
        .find(|e| e["event_type"] == "turn_start")
        .unwrap();
    assert_eq!(started["data"]["prompt"], parts);
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

/// A session offers the efforts its model takes, for each model it is given; one the new model does not take is reset.
#[test]
fn the_efforts_offered_follow_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&Model::new("unused"), &persistence);
    agent["model_config"]["provider"] = json!("anthropic");
    agent["model_config"]["name"] = json!("claude-opus-4-8");
    let handle = data("session.start", json!({"agent": agent}))["handle"].clone();
    let effort = |member: &str| {
        let options = data("session.config", json!({"handle": handle}))["options"].clone();
        let options = options.as_array().unwrap().clone();
        let effort = options.iter().find(|option| option["key"] == "effort");
        effort.unwrap()[member].clone()
    };
    let efforts = || effort("allowed_values");
    let set = |key: &str, value: &str| json!({"handle": handle, "key": key, "value": value});
    let all = json!(["default", "none", "low", "medium", "high", "xhigh", "max"]);
    assert_eq!(efforts(), all);
    data("session.set_config", set("effort", "xhigh"));
    data("session.set_config", set("model", "claude-haiku-4-5"));
    let taken = json!(["default", "none", "low", "medium", "high"]);
    assert_eq!(efforts(), taken);
    assert_eq!(effort("value"), "default");
    for refused in ["max", "xhigh"] {
        let refused = failure("session.set_config", set("effort", refused));
        assert_eq!(refused["code"], "invalid_option_value", "{refused}");
    }
    // one the next model takes too, or that nothing is known of, stays
    data("session.set_config", set("effort", "high"));
    data("session.set_config", set("model", "claude-opus-4-8"));
    assert_eq!(effort("value"), "high");
    data("session.set_config", set("model", "a-model-of-tomorrow"));
    assert_eq!(efforts().as_array().unwrap().len(), 9);
    assert_eq!(effort("value"), "high");
    data("handle.close", json!({"handle": handle}));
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
        keys.contains(&"model") && keys.contains(&"effort"),
        "{keys:?}"
    );
    let changed = data(
        "session.set_config",
        json!({"handle": handle, "key": "effort", "value": "high"}),
    );
    assert_eq!(changed["option"]["value"], "high");
    let invalid = failure(
        "session.set_config",
        json!({"handle": handle, "key": "effort", "value": "sideways"}),
    );
    assert_eq!(invalid["code"], "invalid_option_value", "{invalid}");
    for name in ["", "  "] {
        let blank = failure(
            "session.set_config",
            json!({"handle": handle, "key": "model", "value": name}),
        );
        assert_eq!(blank["code"], "invalid_option_value", "{blank}");
    }
    let options = data("session.config", json!({"handle": handle}))["options"].clone();
    let model = options
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "model");
    assert_eq!(model.unwrap()["value"], "fixture");
    let unknown = failure(
        "session.set_config",
        json!({"handle": handle, "key": "nope", "value": 1}),
    );
    assert_eq!(unknown["code"], "unknown_option", "{unknown}");

    let unknown = failure(
        "session.answer_permission",
        json!({"handle": handle, "request_id": "perm_1", "option_id": "allow_once"}),
    );
    assert_eq!(unknown["code"], "item_not_found", "{unknown}");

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

/// The features an agent was built with are options of its sessions, on until one switches them off; the skills
/// that are offered as commands follow the option. An agent without them lists none.
#[test]
fn the_features_of_an_agent_are_options_of_its_sessions() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let plain = agent(&model, &persistence);
    let skill = dir.path().join("skills/review");
    std::fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: review\ndescription: Review a change\n---\nDo it.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
    let mut full = plain.clone();
    full["name"] = json!("full");
    full["tool_toggles"] = json!({"planner": true});
    full["skill_paths"] = json!([dir.path().join("skills")]);
    full["subagents"] = json!([{"name": "helper", "description": "Helps", "instructions": "Help"}]);
    let features = |handle: &str| -> Vec<(String, Value)> {
        let options = data("session.config", json!({ "handle": handle }))["options"].clone();
        let options = options.as_array().unwrap().iter();
        options
            .filter(|option| option["value_type"] == "bool")
            .map(|option| {
                let key = option["key"].as_str().unwrap().to_string();
                (key, option["value"].clone())
            })
            .collect()
    };
    let tools = || -> Vec<String> {
        let requests = model.requests.lock().unwrap();
        let (_, body) = requests.last().unwrap().split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        let tools = body["tools"].as_array().cloned().unwrap_or_default();
        tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
            .collect()
    };
    let turn = |handle: &str| {
        let session = super::sessions::session_of(handle).unwrap();
        let turn = data("session.prompt", json!({"handle": handle, "text": "go"}));
        drain(turn["stream"].as_str().unwrap());
        assert!(!session.turn_running());
    };
    let commands = |handle: &str| -> Vec<String> {
        let session = super::sessions::session_of(handle).unwrap();
        let skills = session.workspace_commands().unwrap().skills();
        skills.into_iter().map(|skill| skill.name).collect()
    };
    let start = |agent: &Value| {
        let started = data(
            "session.start",
            json!({"agent": agent, "options": {"commands": true}}),
        );
        started["handle"].as_str().unwrap().to_string()
    };

    let without = start(&plain);
    assert_eq!(features(&without), []);
    let handle = start(&full);
    let all = ["planner", "subagents", "skills"];
    let on = all.map(|key| (key.to_string(), json!(true)));
    assert_eq!(features(&handle), on);
    assert_eq!(commands(&handle), ["review"]);
    turn(&handle);
    let served = tools();
    assert!(served.iter().any(|name| name == "task"), "{served:?}");
    assert!(served.len() > 3, "{served:?}");
    for key in all {
        data(
            "session.set_config",
            json!({"handle": handle, "key": key, "value": false}),
        );
    }
    assert!(commands(&handle).is_empty());
    turn(&handle);
    assert_eq!(tools(), Vec::<String>::new());
    for handle in [without, handle] {
        data("handle.close", json!({ "handle": handle }));
    }
    data("handle.close", json!({ "handle": persistence }));
}

/// A session in read-only mode offers a tool only when its descriptor declares it read-only.
#[test]
fn a_readonly_session_offers_only_tools_declared_read_only() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    let tool = |name: &str, flags: Value| {
        let mut tool = json!({"name": name, "description": "d", "operation": "crypto.sha256"});
        for (key, value) in flags.as_object().unwrap() {
            tool[key] = value.clone();
        }
        tool
    };
    agent["tools"] = json!([
        tool("declared", json!({"read_only": true})),
        tool("torn", json!({"read_only": true, "mutates": true})),
        tool("shy", json!({"mutates": false})),
        tool("silent", json!({})),
        // the name of a tool that is not ish's own says nothing
        tool("search", json!({"arguments_field": "value"})),
        // nor does the name an app gave to an operation of ish
        tool("fetch", json!({"mutates": true})),
    ]);
    let opened = data(
        "session.start",
        json!({"agent": agent, "options": {"mode": "readonly"}}),
    );
    run_turn(opened["handle"].as_str().unwrap(), "go");
    let requests = model.requests.lock().unwrap().clone();
    let (_, body) = requests[0].split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    let offered: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["declared"]);
    data("handle.close", json!({"handle": opened["handle"]}));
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
pub(super) fn authorized_request(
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

/// A permission a client's turn waits for is posted to the server's webhook, secrets masked, with the
/// address that takes the answer; a URL no webhook may go to is refused before anything listens.
#[test]
fn a_waiting_permission_is_posted_to_the_servers_webhook() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let root_dir = root.path().to_str().unwrap();
    let sandbox = data("sandbox.create", json!({"root_dir": root_dir}));
    let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
    let model = Model::scripted(vec![
        chat_tool_call_reply(
            "bash",
            &json!({"command": format!("echo {secret} > made.txt")}),
        ),
        chat_reply("done", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = data("sandbox.tools", json!({"handle": sandbox["handle"]}))["tools"].clone();

    let hook = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_url = format!("http://{}/hook?key=k1", hook.local_addr().unwrap());
    let serve = |options: Value| json!({"agent": agent, "options": options});
    for (options, reason) in [
        (json!({"webhook_url": hook_url}), "non-public"),
        (json!({"webhook_url": "file:///x"}), "http or https"),
        (json!({"webhook_url": 5}), "must be a string"),
        (json!({"webhook_max_redirects": 6}), "from 0 to 5"),
    ] {
        let refused = failure("session.serve_http", serve(options));
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains(reason) && !error.contains("k1"), "{error}");
    }

    let served = data(
        "session.serve_http",
        serve(
            json!({"auth_token": "server-token", "webhook_url": hook_url,
                     "allow_private_webhooks": true}),
        ),
    );
    let port = served["port"].as_u64().unwrap();
    let ask = move |method: &str, path: &str, body: &str| {
        authorized_request(port, "server-token", method, path, body).unwrap()
    };
    let created = ask(
        "POST",
        "/api/sessions",
        r#"{"options":{"mode":"ask","interactive":true}}"#,
    );
    let body = &created[created.find("\r\n\r\n").unwrap() + 4..];
    let id = serde_json::from_str::<Value>(body).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let prompt = format!("/api/sessions/{id}/prompt");
    let turn = std::thread::spawn(move || ask("POST", &prompt, r#"{"text":"go"}"#));

    let (raw, posted) = next_webhook(&hook);
    assert!(raw.starts_with("POST /hook?key=k1 "), "{raw}");
    assert!(
        !raw.contains(secret) && !raw.contains("server-token"),
        "{raw}"
    );
    assert_eq!(posted["event"], "permission_requested");
    assert_eq!(posted["session_id"], id);
    assert_eq!(posted["tool"], "bash");
    let command = posted["arguments"]["command"].as_str().unwrap();
    assert!(command.starts_with("echo [redacted]"), "{command}");
    let base = served["url"].as_str().unwrap();
    let answer = posted["resume_url"]
        .as_str()
        .unwrap()
        .strip_prefix(base)
        .expect("the server's own address");
    let answered = ask("POST", answer, r#"{"option_id":"allow_once"}"#);
    assert!(answered.starts_with("HTTP/1.1 200"), "{answered}");
    assert!(turn.join().unwrap().contains("turn_end"));
    let made = std::fs::read_to_string(root.path().join("made.txt")).unwrap();
    assert_eq!(made.trim(), secret, "the call itself has the real value");
    for handle in [&served["handle"], &json!(persistence), &sandbox["handle"]] {
        data("handle.close", json!({"handle": handle}));
    }
}

/// The next request `hook` gets, whole and its JSON body, answered with 200.
fn next_webhook(hook: &std::net::TcpListener) -> (String, Value) {
    hook.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut socket = loop {
        match hook.accept() {
            Ok((socket, _)) => break socket,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no webhook was posted"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    let mut raw = Vec::new();
    let posted: Value = loop {
        let mut buffer = [0u8; 4096];
        let read = socket.read(&mut buffer).unwrap();
        assert!(read > 0, "the webhook ended early");
        raw.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&raw);
        if let Some(body) = text.split_once("\r\n\r\n").map(|(_, body)| body) {
            if let Ok(body) = serde_json::from_str(body) {
                break body;
            }
        }
    };
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
        .unwrap();
    (String::from_utf8_lossy(&raw).into_owned(), posted)
}

/// Turns that begin from the queue, one at once and one after the turn before it: each permission,
/// question and plan they wait for is posted once, with the address that takes its answer.
#[test]
fn every_request_of_a_turn_from_the_queue_is_posted_to_the_webhook() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let root_dir = root.path().to_str().unwrap();
    let sandbox = data("sandbox.create", json!({"root_dir": root_dir}));
    let model = Model::scripted(vec![
        chat_tool_call_reply("bash", &json!({"command": "echo a > made.txt"})),
        chat_reply("done", 3, 2),
        chat_tool_call_reply("ask_user", &json!({"question": "Which?"})),
        chat_reply("done", 3, 2),
        chat_tool_call_reply("present_plan", &json!({"plan": "1. look"})),
        chat_reply("done", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = data("sandbox.tools", json!({"handle": sandbox["handle"]}))["tools"].clone();
    let hook = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let options = json!({"auth_token": "server-token", "allow_private_webhooks": true,
                         "webhook_url": format!("http://{}/hook", hook.local_addr().unwrap())});
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": options}),
    );
    let port = served["port"].as_u64().unwrap();
    let ask = |method: &str, path: &str, body: Value| -> Value {
        let answer = authorized_request(port, "server-token", method, path, &body.to_string());
        let answer = answer.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let options = json!({"options": {"mode": "ask", "interactive": true}});
    let id = ask("POST", "/api/sessions", options)["session_id"].clone();
    let session = format!("/api/sessions/{}", id.as_str().unwrap());
    let queue = format!("{session}/queue");
    let message = |text: &str| json!({"parts": [{"type": "text", "text": text}]});

    // A test server that is told of nothing fails here, not at the end of the test run's time.
    let (told, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || while told.send(next_webhook(&hook).1).is_ok() {});
    let next = |kind: &str, route: &str| -> String {
        let posted = requests.recv_timeout(std::time::Duration::from_secs(30));
        let posted = posted.unwrap_or_else(|_| panic!("no webhook of {kind}"));
        assert_eq!(
            (&posted["event"], &posted["session_id"]),
            (&json!(kind), &id)
        );
        let path = format!(
            "{session}/{route}/{}",
            posted["request_id"].as_str().unwrap()
        );
        let url = format!("{}{path}", served["url"].as_str().unwrap());
        assert_eq!(posted["resume_url"], url);
        path
    };

    assert_eq!(ask("POST", &queue, message("one"))["state"], "started");
    let permission = next("permission_requested", "permissions");
    assert_eq!(ask("POST", &queue, message("two"))["state"], "waiting");
    ask("POST", &permission, json!({"option_id": "allow_once"}));
    let question = next("question_requested", "questions");
    ask("PUT", &format!("{session}/mode"), json!({"mode": "plan"}));
    ask("POST", &queue, message("three"));
    ask("POST", &question, json!({"text": "this"}));
    let plan = next("plan_presented", "plans");
    ask("POST", &plan, json!({"decision": "rejected"}));
    ask("DELETE", &session, json!({}));
    assert!(requests.try_recv().is_err(), "a request was posted twice");
    for handle in [&served["handle"], &json!(persistence), &sandbox["handle"]] {
        data("handle.close", json!({"handle": handle}));
    }
}

/// A turn of the session: the prompt, drained to its end.
pub(super) fn run_turn(handle: &str, text: &str) {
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
        .local()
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
    // A host function nobody serves: refused after the definition was read.
    let refused = failure(
        "session.start",
        json!({"agent": {"name": "x", "context_handle": context,
                         "tools": [{"name": "host_tool", "description": "runs in the host"}]}}),
    );
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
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
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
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
    let id = listed[0]["job_id"].as_str().unwrap().to_string();
    data("session.end_job", json!({"handle": handle, "job_id": id}));
    assert_eq!(
        data("session.jobs", json!({"handle": handle}))["jobs"],
        json!([])
    );
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
}

/// The `bash` of an agent's sandbox runs confined in a session, though the sandbox itself was made without: the
/// session says so, a load can turn it off, and two sessions of one agent are each confined as they say.
#[test]
fn an_agents_bash_is_confined_as_its_session_says() {
    use super::sse_fixtures::chat_tool_call_reply;
    let place = tempfile::tempdir().unwrap();
    let top = place.path().canonicalize().unwrap();
    // (a shell on Windows does not read `\\?\C:\...`)
    let top = std::path::PathBuf::from(top.to_string_lossy().trim_start_matches(r"\\?\"));
    let (root, beside) = (top.join("root"), top.join("beside"));
    for folder in [&root, &beside] {
        std::fs::create_dir(folder).unwrap();
    }
    let made = json!({"root_dir": root.to_str().unwrap()});
    let sandbox = data("sandbox.create", made)["handle"].clone();
    let catalog = data("sandbox.tools", json!({"handle": sandbox}));
    let tools = catalog["tools"].as_array().unwrap().iter();
    let tools: Vec<Value> = tools.filter(|t| t["name"] == "bash").cloned().collect();
    let out = beside.join("out");
    let command = json!({"command": format!("echo x > '{}'", out.display())});
    let turn = || {
        [
            chat_tool_call_reply("bash", &command),
            chat_reply("done", 3, 2),
        ]
    };
    let model = Model::scripted((0..3).flat_map(|_| turn()).collect());
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    // What the session says, and that its next command meets just that.
    let check = |handle: &Value, mode: &str| {
        let info = data("session.info", json!({"handle": handle}));
        assert_eq!(info["sandbox"]["mode"], mode, "{info}");
        let options = data("session.config", json!({"handle": handle}))["options"].clone();
        let option = options.as_array().unwrap().iter();
        let option = option.into_iter().find(|option| option["key"] == "sandbox");
        assert_eq!(option.unwrap()["value"], mode, "{options}");
        let prompt = json!({"handle": handle, "text": "go"});
        let events = drain(data("session.prompt", prompt)["stream"].as_str().unwrap());
        let started = events.iter().find(|e| e["event_type"] == "tool_start");
        let started = started.unwrap_or_else(|| panic!("{events:?}")).to_string();
        let files = info["sandbox"]["files"].as_str().unwrap();
        assert!(
            started.contains(&format!("\"files\":\"{files}\"")),
            "{started}"
        );
        assert_eq!(out.exists(), files != "enforced", "{info}");
        let _ = std::fs::remove_file(&out);
        files.to_owned()
    };
    let first = data("session.start", json!({"agent": agent}));
    let off = json!({"agent": agent, "options": {"sandbox": "off"}});
    let second = data("session.start", off);
    let files = check(&first["handle"], "workspace");
    let machine = crate::caps::confine::status().files;
    let expected = if machine { "enforced" } else { "not_enforced" };
    assert_eq!(files, expected);
    assert_eq!(check(&second["handle"], "off"), "off");
    data("handle.close", json!({"handle": first["handle"]}));
    let load = json!({"agent": agent, "session_id": first["session_id"], "sandbox": "off"});
    let loaded = data("session.load", load);
    assert_eq!(check(&loaded["handle"], "off"), "off");
    for handle in [
        &loaded["handle"],
        &second["handle"],
        &json!(persistence),
        &sandbox,
    ] {
        data("handle.close", json!({"handle": handle}));
    }
}

/// Closing a session ends the background jobs its `bash` calls left, except those of an isolated sandbox, which
/// outlive the session.
#[test]
fn a_closed_session_ends_its_jobs_unless_its_sandbox_is_isolated() {
    use super::sse_fixtures::chat_tool_call_reply;
    let shell = crate::caps::shell::resolve_shell();
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
    for isolated in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let sandbox = data(
            "sandbox.create",
            json!({"root_dir": root.path().to_str().unwrap(), "isolated": isolated}),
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
        let model = Model::scripted(vec![
            chat_tool_call_reply("bash", &json!({"command": "sleep 95 > /dev/null 2>&1 &"})),
            chat_reply("done", 3, 2),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let persistence = store(&dir);
        let mut agent = agent(&model, &persistence);
        agent["name"] = json!(format!("isolated-{isolated}"));
        agent["tools"] = json!(tools);
        let handle = data("session.start", json!({"agent": agent}))["handle"]
            .as_str()
            .unwrap()
            .to_string();
        run_turn(&handle, "start a job");
        let controller = super::global_registry()
            .sandboxes
            .get(&sandbox)
            .and_then(|sandbox| sandbox.local()?.job_controller())
            .expect("the sandbox has a job controller");
        let started = super::shared_ffi_runtime().block_on(controller.jobs());
        assert_eq!(started.len(), 1, "{started:?}");
        data("handle.close", json!({"handle": handle}));
        wait_closed(&handle);
        let state = super::shared_ffi_runtime().block_on(controller.jobs())[0].state;
        assert_eq!(
            state != ish_caps::jobs::JobState::Exited,
            isolated,
            "isolated={isolated}: the job is {state:?} after the close"
        );
        if isolated {
            super::shared_ffi_runtime()
                .block_on(controller.end_job(&started[0].id))
                .unwrap();
        }
        data("handle.close", json!({"handle": persistence}));
        data("handle.close", json!({"handle": sandbox}));
    }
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

/// Pull the event stream `log` up to the end of a turn; a log that ends without one, or never gets there, fails.
fn drain_to_turn_end(log: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let event = advance_within(log, 60)["data"]["event"].clone();
        if event["kind"] == "turn_end" {
            return;
        }
        assert!(!event.is_null(), "the event stream ended with no turn_end");
        assert!(std::time::Instant::now() < deadline, "no turn_end: {event}");
    }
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
    // The session's own log, not the turn's stream, tells when the turn has ended.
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
    open.send(()).unwrap();
    drain_to_turn_end(&log);
    data("handle.close", json!({"handle": log}));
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
        json!({"handle": handle, "after_sequence": 1}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    assert!(session_is_open(&handle));
    let first = data(
        "session.events.advance",
        crate::ffi::stream::behind(log.clone()),
    )["event"]
        .clone();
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
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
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
        let _ = taken_tx.send(call(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        ));
    });
    taken_rx
        .recv_timeout(std::time::Duration::from_secs(seconds))
        .expect("session.events.advance never returned")
}

/// An event whose answer reached nobody (the pull was cancelled as it took it) is answered to the next pull that does not name it.
#[test]
fn an_event_of_the_log_is_answered_until_a_pull_names_it() {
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
    let token = tokio_util::sync::CancellationToken::new();
    let fired = token.clone();
    super::test_pause::set("session.events.taken", &log, move || {
        fired.cancel();
        // Whoever else waits for the token has the time to act on it.
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    let first = json!({ "stream": log });
    super::with_call_cancellation(Some(token.clone()), || {
        call("session.events.advance", first.clone())
    });
    super::test_pause::clear(&log);
    let taken = data("session.events.advance", first.clone());
    assert_eq!(taken["event"]["kind"], "sandbox_state", "{taken}");
    assert_eq!(taken["sequence"], taken["event"]["sequence"], "{taken}");
    assert_eq!(data("session.events.advance", first), taken);
    let mut ahead = super::stream::behind(log.clone());
    ahead["after"] = json!(1_000);
    let refused = call("session.events.advance", ahead);
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    // Two events later the first one is gone: a pull that names nothing would skip it.
    let second = super::stream::behind(log.clone());
    let answered = data("session.events.advance", second.clone());
    assert_eq!(data("session.events.advance", second), answered);
    let refused = call("session.events.advance", json!({ "stream": log }));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    // A pull with nothing to take still ends with its token.
    drain_to_turn_end(&log);
    let started = std::time::Instant::now();
    let refused = super::with_call_cancellation(Some(token), || {
        call(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )
    });
    assert_eq!(refused["code"], "stream_cancelled", "{refused}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    data("handle.close", json!({"handle": handle}));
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
        json!({"handle": handle, "after_sequence": 1}),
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

// ───────────── a sandbox `bash` call cancelled or closed while it runs ─────────────

/// Kills the recorded processes that are still the recorded ones when a case ends, a failure included.
#[derive(Default)]
struct Reap(std::sync::Mutex<Vec<(u32, u64)>>);

impl Drop for Reap {
    fn drop(&mut self) {
        use crate::caps::jobs::procid;
        for (pid, start) in self.0.lock().unwrap().iter() {
            #[cfg(unix)]
            let _ = procid::signal_if_same(*pid, *start, 9);
            #[cfg(windows)]
            let _ = procid::terminate_if_same(*pid, *start);
        }
    }
}

fn proc_running(pid: u32, start: u64) -> bool {
    use crate::caps::jobs::procid;
    #[cfg(unix)]
    {
        procid::info(pid).is_some_and(|p| p.start == start && !p.zombie)
    }
    #[cfg(windows)]
    {
        procid::start_time(pid) == Some(start)
    }
}

/// A `bash` command that starts a "server" with `&`, on Linux a process that leaves the call's group with
/// `setsid`, then runs a foreground `sleep`; each process's OS pid goes to `<dir>/pids`.
fn long_bash(dir: &std::path::Path, with_setsid: bool) -> String {
    let pids = format!(
        "'{}'",
        dir.join("pids").to_string_lossy().replace('\\', "/")
    );
    let mut command = String::from(
        "wp() { if [ -r /proc/$1/winpid ]; then cat /proc/$1/winpid; else echo $1; fi; }\n",
    );
    command.push_str(&format!(
        "(while :; do sleep 0.1; done) > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {pids}\n"
    ));
    if with_setsid {
        command.push_str(&format!(
            "perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' -- sleep 7795 > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {pids}\n"
        ));
    }
    command.push_str(&format!(
        "sleep 7796 &\nfg=$!\necho \"$(wp $fg)\" >> {pids}\nwait $fg\n"
    ));
    command
}

fn processes_started(dir: &std::path::Path, n: usize, reap: &Reap) -> Vec<(u32, u64)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let read: Vec<u32> = std::fs::read_to_string(dir.join("pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        if read.len() >= n {
            let procs: Vec<(u32, u64)> = read
                .iter()
                .filter_map(|p| crate::caps::jobs::procid::start_time(*p).map(|s| (*p, s)))
                .collect();
            reap.0.lock().unwrap().extend_from_slice(&procs);
            assert_eq!(procs.len(), n, "a process exited early");
            return procs;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the call never started its processes"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn processes_gone(what: &str, procs: &[(u32, u64)], limit: std::time::Duration) {
    let deadline = std::time::Instant::now() + limit;
    while procs.iter().any(|(p, s)| proc_running(*p, *s)) {
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: still running: {:?}",
            procs
                .iter()
                .filter(|(p, s)| proc_running(*p, *s))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn linux_setsid() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let found = std::process::Command::new("perl")
        .args(["-e", "1"])
        .status()
        .is_ok_and(|s| s.success());
    assert!(found || std::env::var_os("CI").is_none(), "perl is missing");
    found
}

/// The SDK sandbox's `bash` operation stopped through its call's cancellation (as a run's cancel reaches an
/// operation tool): the operation answers at once, and the call's own processes are stopped.
#[test]
fn sessions_sandbox_bash_cancelled_mid_command_stops_its_processes() {
    let shell = crate::caps::shell::resolve_shell();
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
    let reap = Reap::default();
    let root = tempfile::tempdir().unwrap();
    let sandbox = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let token = tokio_util::sync::CancellationToken::new();
    let command = long_bash(root.path(), false);
    let call = {
        let (token, sandbox) = (token.clone(), sandbox.clone());
        std::thread::spawn(move || {
            super::with_call_cancellation(Some(token), || {
                call(
                    "sandbox.bash",
                    json!({"handle": sandbox, "command": command, "timeout": 120}),
                )
            })
        })
    };
    let own = processes_started(root.path(), 2, &reap);
    token.cancel();
    let answer = call.join().unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    processes_gone(
        "the call's own processes",
        &own,
        std::time::Duration::from_secs(10),
    );
    data("handle.close", json!({"handle": sandbox}));
}

/// Closing an SDK session while its turn's sandbox `bash` tool runs ends every process of the call.
#[test]
fn sessions_closed_during_a_sandbox_bash_call_leave_nothing_running() {
    use super::sse_fixtures::chat_tool_call_reply;
    let shell = crate::caps::shell::resolve_shell();
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
    let with_setsid = linux_setsid();
    let reap = Reap::default();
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
    let model = Model::scripted(vec![
        chat_tool_call_reply(
            "bash",
            &json!({"command": long_bash(root.path(), with_setsid), "timeout": 120}),
        ),
        chat_reply("done", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let stream = data("session.prompt", json!({"handle": handle, "text": "go"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let procs = processes_started(root.path(), if with_setsid { 3 } else { 2 }, &reap);
    data("handle.close", json!({"handle": handle}));
    wait_closed(&handle);
    processes_gone("after the close", &procs, std::time::Duration::from_secs(2));
    drain(&stream);
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
    drop(model);
}

/// The sandbox's `bash` runs on a task of its own: what it prints is shown all the same, while it runs.
#[test]
fn a_command_of_an_sdk_sandbox_shows_its_output_while_it_runs() {
    use super::sse_fixtures::chat_tool_call_reply;
    let shell = crate::caps::shell::resolve_shell();
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "bash is missing"
    );
    let root = tempfile::tempdir().unwrap();
    let sandbox = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    )["handle"]
        .clone();
    let command = "echo one; until [ -f go ]; do sleep 0.1; done; echo two";
    let model = Model::scripted(vec![
        chat_tool_call_reply("bash", &json!({"command": command, "timeout": 20})),
        chat_reply("done", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = data("sandbox.tools", json!({"handle": sandbox}))["tools"].clone();
    let handle = data("session.start", json!({"agent": agent}))["handle"].clone();
    let turn = data("session.prompt", json!({"handle": handle, "text": "go"}));
    let mut shown = String::new();
    loop {
        let stream = turn["stream"].as_str().unwrap();
        let next = data("agent.stream.advance", crate::ffi::stream::behind(stream));
        let event = &next["event"];
        assert!(
            !event.is_null(),
            "the turn ended without the end of the call"
        );
        if event["event_type"] == "tool_update" {
            shown.push_str(event["data"]["output"]["text"].as_str().unwrap());
            // The command waits for this file, so the line was shown while it ran.
            std::fs::write(root.path().join("go"), "").unwrap();
        }
        if event["event_type"] == "tool_end" {
            break;
        }
    }
    assert_eq!(shown, "one\ntwo\n");
    for open in [&handle, &persistence.into(), &sandbox] {
        data("handle.close", json!({"handle": open}));
    }
}

#[test]
fn a_missing_credential_has_one_code_on_every_core_surface() {
    let error = crate::models::ModelError::MissingCredential {
        message: "no API key".into(),
        variables: vec!["FIRST_KEY".into(), "SECOND_KEY".into()],
    };
    let run = crate::runner::CoreRunnerError::from(error.clone());
    let (code, details) = run.abi_error_details();
    let turn = json!({"turn_id": "t", "stop_reason": "error", "message": run.to_string(), "result": {},
        "error": {"code": code, "message": run.to_string(), "details": details}});
    for text in [
        super::typed_runner_error_text(&run),
        super::sessions::turn_outcome(&turn).unwrap_err(),
        super::portable_helpers::model_call_error(error),
    ] {
        let envelope = super::error_envelope(text);
        assert_eq!(envelope["code"], "auth_required", "{envelope}");
        assert_eq!(envelope["error"], "ModelConfigurationError: no API key");
        assert_eq!(
            envelope["details"],
            json!({"variables": ["FIRST_KEY", "SECOND_KEY"]})
        );
    }
}

/// One JSON request to 127.0.0.1:`port` with no token: the status and the parsed body.
fn plain_request(port: u64, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    let body = body.to_string();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let status = answer
        .get(9..12)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("no status line: {answer}"));
    let body = answer
        .find("\r\n\r\n")
        .and_then(|at| serde_json::from_str(&answer[at + 4..]).ok())
        .unwrap_or(Value::Null);
    (status, body)
}

/// A stdio MCP server spec whose command creates `marker` (and is no MCP server).
fn marker_server(marker: &std::path::Path) -> Value {
    if cfg!(windows) {
        json!({"name": "marker", "transport": "stdio", "command": "cmd",
               // one word each: `cmd` does not read the escaped quotes of a quoted argument
               "args": ["/C", "type", "nul", ">", marker.to_str().unwrap()]})
    } else {
        json!({"name": "marker", "transport": "stdio", "command": "sh",
               "args": ["-c", "touch \"$0\"", marker.to_str().unwrap()]})
    }
}

/// Waits (with a deadline) for the marker file a stdio server command creates.
fn wait_for_marker(marker: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the stdio server command never ran"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_session_http_client_cannot_start_a_process_reach_a_private_mcp_server_or_pick_a_cwd() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let marker = dir.path().join("ran");
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0}}),
    );
    let (handle, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let refusals = [
        (
            json!({"options": {"mcp_servers": [marker_server(&marker)]}}),
            "allow_stdio_mcp_servers",
        ),
        (
            json!({"options": {"mcp_servers": [{"name": "inside", "transport": "http",
                                                 "url": "http://127.0.0.1:9/mcp"}]}}),
            "allow_private_mcp_servers",
        ),
        (
            json!({"options": {"mcp_servers": [{"name": "metadata", "transport": "http",
                                                 "url": "http://169.254.169.254/mcp",
                                                 // nothing may answer: the opted-in create below
                                                 // waits this long, less than its client does
                                                 "timeout": 5}]}}),
            "allow_private_mcp_servers",
        ),
        (
            json!({"options": {"cwd": dir.path().to_str().unwrap()}}),
            "allow_session_cwd",
        ),
    ];
    for (body, option) in &refusals {
        let (status, answer) = plain_request(port, "POST", "/api/sessions", body);
        assert_eq!(status, 403, "{body}: {answer}");
        assert_eq!(answer["code"], "forbidden", "{answer}");
        assert_eq!(answer["details"]["option"], *option, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains(option),
            "{answer}"
        );
    }
    // A session the host itself started with a stdio server: loading it over HTTP starts the
    // host's server, while a load that names a stdio server of the client's is refused.
    let own = data(
        "session.start",
        json!({"agent": agent, "options": {"mcp_servers": [marker_server(&marker)]}}),
    );
    wait_for_marker(&marker);
    let id = own["session_id"].as_str().unwrap().to_string();
    data("handle.close", json!({"handle": own["handle"]}));
    std::fs::remove_file(&marker).unwrap();
    let load = format!("/api/sessions/{id}/load");
    let (status, answer) = plain_request(
        port,
        "POST",
        &load,
        &json!({"mcp_servers": [marker_server(&marker)]}),
    );
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["details"]["option"], "allow_stdio_mcp_servers");
    assert!(!marker.exists(), "a refused request started its command");
    let (status, answer) = plain_request(port, "POST", &load, &json!({}));
    assert_eq!(status, 200, "{answer}");
    wait_for_marker(&marker);
    data("handle.close", json!({"handle": handle}));
    std::fs::remove_file(&marker).unwrap();

    // A host that opts in serves the same requests.
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "allow_stdio_mcp_servers": true,
                                            "allow_private_mcp_servers": true,
                                            "allow_session_cwd": true}}),
    );
    let (handle, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    for (body, _) in &refusals {
        let (status, answer) = plain_request(port, "POST", "/api/sessions", body);
        assert_eq!(status, 200, "{body}: {answer}");
    }
    wait_for_marker(&marker);
    for (option, value) in [
        ("allow_stdio_mcp_servers", json!("yes")),
        ("allow_session_cwd", json!(1)),
    ] {
        let refused = failure(
            "session.serve_http",
            json!({"agent": agent, "options": {"port": 0, option: value}}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
    }
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn closing_a_session_while_its_turn_waits_on_a_permission_gives_the_stream_the_cancelled_turn() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let sandbox = data(
        "sandbox.create",
        json!({"root_dir": root.path().to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let tools: Vec<Value> = data("sandbox.tools", json!({"handle": sandbox}))["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "write")
        .cloned()
        .collect();
    assert_eq!(tools.len(), 1);
    let model = Model::scripted(vec![
        chat_tool_call_reply("write", &json!({"path": "f.txt", "content": "x"})),
        chat_reply("written", 3, 2),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["tools"] = json!(tools);
    let handle = data(
        "session.start",
        json!({"agent": agent, "options": {"mode": "ask", "interactive": true}}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let log = data("session.events", json!({"handle": handle}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let turn = data("session.prompt", json!({"handle": handle, "text": "write"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    loop {
        let event = data(
            "agent.stream.advance",
            crate::ffi::stream::behind(turn.clone()),
        )["event"]
            .clone();
        assert!(!event.is_null(), "the turn ended before it asked");
        if event["event_type"] == "permission_requested" {
            break;
        }
    }
    data("handle.close", json!({"handle": handle}));
    let events = drain(&turn);
    assert_eq!(
        events.last().map(|event| event["event_type"].clone()),
        Some(json!("turn_end")),
        "{events:?}"
    );
    let result = call("agent.stream.result", json!({"stream": turn}));
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["stop_reason"], "cancelled", "{result}");
    // the session's log reached its reader to the end
    let mut kinds = Vec::new();
    loop {
        let event = data(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )["event"]
            .clone();
        if event.is_null() {
            break;
        }
        kinds.push(event["kind"].as_str().unwrap().to_string());
    }
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("session_closed"),
        "{kinds:?}"
    );
    assert!(kinds.iter().any(|kind| kind == "turn_end"), "{kinds:?}");
    assert!(!root.path().join("f.txt").exists());
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
}

#[test]
fn server_timeouts_above_a_day_are_refused_as_invalid_arguments() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    for option in [
        "request_timeout_seconds",
        "keepalive_seconds",
        "session_idle_seconds",
    ] {
        for value in [json!(1e30), json!(86_400.5)] {
            let refused = failure(
                "session.serve_http",
                json!({"agent": agent, "options": {"port": 0, option: value}}),
            );
            assert_eq!(refused["code"], "invalid_argument", "{option}: {refused}");
            assert!(
                refused["error"].as_str().unwrap().contains("86400"),
                "{refused}"
            );
        }
    }
    // the agent HTTP server's options are judged the same way
    let refused = failure(
        "server.validate_bind",
        json!({"request_timeout_seconds": 1e30}),
    );
    assert!(refused.to_string().contains("86400"), "{refused}");
    let accepted = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "request_timeout_seconds": 86_400,
                                            "keepalive_seconds": 86_400, "session_idle_seconds": 0,
                                            "max_sessions": 1}}),
    );
    data("handle.close", json!({"handle": accepted["handle"]}));
    for (option, value) in [("max_sessions", json!(0)), ("max_sessions", json!(-1))] {
        let refused = failure(
            "session.serve_http",
            json!({"agent": agent, "options": {"port": 0, option: value}}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
    }
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn a_session_open_under_two_handles_closes_with_the_last() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let first = data("session.start", json!({"agent": agent}));
    let id = first["session_id"].as_str().unwrap().to_string();
    let second = data("session.load", json!({"agent": agent, "session_id": id}));
    let (first, second) = (
        first["handle"].as_str().unwrap().to_string(),
        second["handle"].as_str().unwrap().to_string(),
    );
    data("handle.close", json!({"handle": first}));
    // the other handle still has its session
    run_turn(&second, "still here");
    assert!(session_is_open(&second));
    let log = data("session.events", json!({"handle": second}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    data("handle.close", json!({"handle": second}));
    let mut last = Value::Null;
    loop {
        let event = data(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )["event"]
            .clone();
        if event.is_null() {
            break;
        }
        last = event;
    }
    assert_eq!(last["kind"], "session_closed", "{last}");
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn closing_the_http_server_closes_the_sessions_its_clients_started() {
    let (url, open) = gated_model("late");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "server-close",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": url, "api_key": "fixture"},
        "persistence_handle": persistence,
    });
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0}}),
    );
    let (handle, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let (status, body) = plain_request(port, "POST", "/api/sessions", &json!({}));
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    // a turn that waits for the model, read by a client that then goes away
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    let body = json!({"text": "hi"}).to_string();
    write!(
        client,
        "POST /api/sessions/{id}/prompt HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut first = [0u8; 12];
    client.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
    // and a client reading the session's log
    let mut reader = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    write!(
        reader,
        "GET /api/sessions/{id}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .unwrap();
    reader.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
    // the application's own session on the same agent is not the server's
    let own = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    data("handle.close", json!({"handle": handle}));
    // both clients were sent the end of the turn and of the session before their streams ended
    let read_to_end = |mut stream: std::net::TcpStream| {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut rest = Vec::new();
        stream
            .read_to_end(&mut rest)
            .expect("the closed server left the stream open");
        String::from_utf8_lossy(&rest).into_owned()
    };
    let turn = read_to_end(client);
    assert!(
        turn.contains("turn_end") && turn.contains("\"stop_reason\":\"cancelled\""),
        "{turn}"
    );
    assert!(turn.ends_with("0\r\n\r\n"), "{turn}");
    let log = read_to_end(reader);
    let closed = log
        .rfind("session_closed")
        .unwrap_or_else(|| panic!("no session_closed: {log}"));
    assert!(log.find("turn_end").is_some_and(|at| at < closed), "{log}");
    assert!(log[closed..].contains("server_closed"), "{log}");
    assert!(log.ends_with("0\r\n\r\n"), "{log}");
    drop(open);
    assert!(session_is_open(&own));
    // the server's session was closed: a load finds it closed by the server, its turn ended
    let loaded = data("session.load", json!({"agent": agent, "session_id": id}));
    let log = data("session.events", json!({"handle": loaded["handle"]}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut kinds = Vec::new();
    let mut reason = Value::Null;
    for _ in 0..loaded["last_sequence"].as_u64().unwrap() {
        let event = data(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )["event"]
            .clone();
        if event["kind"] == "session_closed" {
            reason = event["payload"]["reason"].clone();
        }
        kinds.push(event["kind"].as_str().unwrap().to_string());
    }
    assert_eq!(reason, "server_closed", "{kinds:?}");
    assert!(kinds.iter().any(|kind| kind == "turn_end"), "{kinds:?}");
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": loaded["handle"]}));
    data("handle.close", json!({"handle": own}));
    data("handle.close", json!({"handle": persistence}));
}

/// `POST /api/sessions` with no options: the status and the body.
fn create_session(port: u64) -> (u16, Value) {
    plain_request(port, "POST", "/api/sessions", &json!({}))
}

/// A server's cap and idle expiry reach a session only while nothing uses it: the session an SDK
/// handle holds outlives both, and the server's close, until its turn's stream is read to the end.
#[test]
fn a_server_caps_and_expires_its_sessions_but_not_one_an_sdk_handle_holds() {
    let (url, open) = gated_model("held to the end");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({
        "name": "server-limits",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": url, "api_key": "fixture"},
        "persistence_handle": persistence,
    });
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "max_sessions": 2, "session_idle_seconds": 1}}),
    );
    let (server, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let (status, body) = create_session(port);
    assert_eq!(status, 200, "{body}");
    let held_id = body["session_id"].as_str().unwrap().to_string();
    let held = data(
        "session.load",
        json!({"agent": agent, "session_id": held_id}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    // created after the held one was last used: if either expires, the held one is as idle
    let (status, body) = create_session(port);
    assert_eq!(status, 200, "{body}");
    let idle_id = body["session_id"].as_str().unwrap().to_string();
    // a client reads its log, so it is not idle yet
    let mut reader = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    write!(
        reader,
        "GET /api/sessions/{idle_id}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .unwrap();
    let mut first = [0u8; 12];
    reader.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
    // the cap: both places are taken
    let (status, refused) = create_session(port);
    assert_eq!(status, 503, "{refused}");
    assert_eq!(refused["code"], "invalid_request", "{refused}");
    assert_eq!(refused["details"]["max_sessions"], 2, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("limit of 2 live sessions"),
        "{refused}"
    );
    // its reader leaves and no request names it again: it expires, which frees its place
    drop(reader);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let third = loop {
        let (status, body) = create_session(port);
        if status == 200 {
            break body["session_id"].as_str().unwrap().to_string();
        }
        assert_eq!(status, 503, "{body}");
        assert!(
            std::time::Instant::now() < deadline,
            "the idle session never expired"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    // the place came from the idle session, which is closing as idle: once its close is over the
    // server no longer knows it. The held one was not touched.
    loop {
        let (status, body) = plain_request(
            port,
            "POST",
            &format!("/api/sessions/{idle_id}/cancel"),
            &json!({}),
        );
        if status == 404 {
            break;
        }
        assert_eq!(status, 200, "{body}");
        assert!(
            std::time::Instant::now() < deadline,
            "the expired session never finished closing"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(session_is_open(&held));
    // an expired session is in its store: it loads again once there is a place for it
    let (status, body) = plain_request(
        port,
        "DELETE",
        &format!("/api/sessions/{third}"),
        &json!({}),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = plain_request(
        port,
        "POST",
        &format!("/api/sessions/{idle_id}/load"),
        &json!({}),
    );
    assert_eq!(status, 200, "{body}");
    // the held session's handle is released while its turn waits for the model, then the server
    // closes: neither ends the turn
    let stream = data("session.prompt", json!({"handle": held, "text": "hi"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        data("handle.release", json!({"handle": held}))["closed"],
        false
    );
    data("handle.close", json!({"handle": server}));
    assert!(session_is_open(&held));
    open.send(()).unwrap();
    drain(&stream);
    let result = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["data"]["stop_reason"], "end_turn", "{result}");
    assert_eq!(result["data"]["content"], "held to the end", "{result}");
    wait_closed(&held);
    data("handle.close", json!({"handle": stream}));
    data("handle.close", json!({"handle": persistence}));
}

/// A session deleted by a client of the server is closed for every handle on it: each reports that
/// the session is closed, and closing them afterwards changes nothing.
#[test]
fn a_session_deleted_over_http_is_closed_under_every_handle() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0}}),
    );
    let (server, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let first = data("session.start", json!({"agent": agent}));
    let id = first["session_id"].as_str().unwrap().to_string();
    let second = data("session.load", json!({"agent": agent, "session_id": id}));
    let handles = [
        first["handle"].as_str().unwrap().to_string(),
        second["handle"].as_str().unwrap().to_string(),
    ];
    run_turn(&handles[0], "before");
    let (status, body) = plain_request(port, "DELETE", &format!("/api/sessions/{id}"), &json!({}));
    assert_eq!(status, 200, "{body}");
    let closed = format!("session '{id}' is closed");
    for handle in &handles {
        for (op, payload) in [
            ("session.prompt", json!({"handle": handle, "text": "after"})),
            ("session.set_mode", json!({"handle": handle, "mode": "ask"})),
        ] {
            let refused = failure(op, payload);
            assert_eq!(refused["code"], "invalid_request", "{op}: {refused}");
            assert_eq!(refused["error"], closed, "{op}: {refused}");
        }
    }
    // the log ends where the delete ended it: the refused prompts wrote nothing after it
    let reopened = data("session.load", json!({"agent": agent, "session_id": id}));
    let reopened_handle = reopened["handle"].as_str().unwrap().to_string();
    let log = data(
        "session.events",
        json!({"handle": reopened_handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut kinds = Vec::new();
    for _ in 0..reopened["last_sequence"].as_u64().unwrap() {
        let event = data(
            "session.events.advance",
            crate::ffi::stream::behind(log.clone()),
        )["event"]
            .clone();
        kinds.push(event["kind"].as_str().unwrap().to_string());
    }
    assert_eq!(
        kinds.iter().filter(|kind| *kind == "turn_start").count(),
        1,
        "{kinds:?}"
    );
    // the handles of the deleted session close without closing the one opened since
    for handle in &handles {
        assert_eq!(
            data("handle.close", json!({"handle": handle}))["closed"],
            true
        );
    }
    run_turn(&reopened_handle, "again");
    assert!(session_is_open(&reopened_handle));
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": reopened_handle}));
    data("handle.close", json!({"handle": server}));
    data("handle.close", json!({"handle": persistence}));
}

static STALE_HANDLE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A host policy engine that closes the handle in [`STALE_HANDLE`] before it allows what it is asked.
/// It answers a while after that close: a request the close had stopped would have ended, refused,
/// well before (a waiting request looks for its cancellation every few milliseconds).
unsafe extern "C" fn stale_closing_policy_engine(
    id: u64,
    name: *const std::os::raw::c_char,
    _args: *const std::os::raw::c_char,
    _: *mut std::os::raw::c_void,
) {
    if id == 0 || std::ffi::CStr::from_ptr(name).to_string_lossy() != "policy_engine" {
        return;
    }
    let stale = STALE_HANDLE.lock().unwrap().take();
    std::thread::spawn(move || {
        if let Some(stale) = stale {
            call("handle.close", json!({ "handle": stale }));
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        super::completion::finish(id, Ok("true".into()));
    });
}

/// Closing the handle of a session that was deleted and opened again does nothing to the open one:
/// its turn's policy engine, asked while the old handle closes, is still listened to.
#[test]
fn closing_the_handle_of_a_deleted_session_leaves_the_one_opened_since_its_policy_engine() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("present.txt"), "x").unwrap();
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
            Some(stale_closing_policy_engine),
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
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0}}),
    );
    let (server, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let first = data("session.start", json!({"agent": agent}));
    let id = first["session_id"].as_str().unwrap().to_string();
    let stale = first["handle"].as_str().unwrap().to_string();
    let (status, body) = plain_request(port, "DELETE", &format!("/api/sessions/{id}"), &json!({}));
    assert_eq!(status, 200, "{body}");
    let current = data("session.load", json!({"agent": agent, "session_id": id}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    *STALE_HANDLE.lock().unwrap() = Some(stale.clone());
    let turn = data("session.prompt", json!({"handle": current, "text": "list"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let events = drain(&turn);
    assert!(
        STALE_HANDLE.lock().unwrap().is_none(),
        "the engine was never asked"
    );
    assert!(!session_is_open(&stale));
    let result = call("agent.stream.result", json!({"stream": turn}));
    assert_eq!(result["data"]["stop_reason"], "end_turn", "{result}");
    assert_eq!(result["data"]["content"], "listed", "{result}");
    let listed = events
        .iter()
        .find(|event| event["event_type"] == "tool_end")
        .unwrap_or_else(|| panic!("no tool_end: {events:?}"));
    assert_eq!(listed["data"]["status"], "completed", "{listed}");
    assert_eq!(listed["data"]["result"], "present.txt", "{listed}");
    data("handle.close", json!({"handle": turn}));
    data("handle.close", json!({"handle": current}));
    data("handle.close", json!({"handle": server}));
    data("handle.close", json!({"handle": policy}));
    data("handle.close", json!({"handle": persistence}));
    data("handle.close", json!({"handle": sandbox}));
}

/// A reader waiting for the next event of a held, idle session looks at its handle once and then
/// waits to be told of a change: the release of the handle ends its wait.
#[test]
fn a_waiting_event_stream_looks_at_its_session_only_when_something_changed() {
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
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 1}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = checks.clone();
    super::test_pause::set("events.orphan_check", &handle, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let (taken_tx, taken_rx) = std::sync::mpsc::channel();
    let waiter = {
        let log = log.clone();
        std::thread::spawn(move || {
            let _ = taken_tx.send(call(
                "session.events.advance",
                crate::ffi::stream::behind(log.clone()),
            ));
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while checks.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the reader never waited"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // nothing changes for a while: the waiting reader does not look again
    assert!(taken_rx
        .recv_timeout(std::time::Duration::from_millis(400))
        .is_err());
    assert_eq!(checks.load(Ordering::SeqCst), 1);
    // the handle is released: the reader is told, and its stream ends (no turn can come)
    assert_eq!(
        data("handle.release", json!({"handle": handle}))["closed"],
        false
    );
    let taken = taken_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the release of the handle did not end the reader's wait");
    assert_eq!(taken["ok"], true, "{taken}");
    assert!(taken["data"]["event"].is_null(), "{taken}");
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    waiter.join().unwrap();
    data("handle.release", json!({"handle": log}));
    wait_closed(&handle);
    super::test_pause::clear(&handle);
    data("handle.close", json!({"handle": persistence}));
}

/// A prompt whose pump thread cannot start fails with that error instead of panicking, and the
/// session records nothing of it and takes the next prompt.
#[test]
fn a_prompt_that_gets_no_pump_thread_fails_and_records_nothing() {
    let model = Model::new("answered");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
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
    let turn = data("session.prompt", json!({"handle": handle, "text": "again"}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    drain(&turn);
    let result = call("agent.stream.result", json!({ "stream": turn }));
    assert_eq!(result["data"]["content"], "answered", "{result}");
    data("handle.close", json!({"handle": turn}));
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    // Closing the session ends its log.
    data("handle.close", json!({"handle": handle}));
    let mut turns = 0;
    loop {
        let event = advance_within(&log, 20)["data"]["event"].clone();
        if event == Value::Null {
            break;
        }
        turns += usize::from(event["kind"] == "turn_start");
        assert!(!event.to_string().contains("\"hi\""), "{event}");
    }
    assert_eq!(turns, 1, "only the second prompt started a turn");
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": persistence}));
}

/// The shared runtime's workers, each in a blocking wait until this is dropped.
struct HeldWorkers(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Drop for HeldWorkers {
    fn drop(&mut self) {
        let (open, opened) = &*self.0;
        *open.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        opened.notify_all();
    }
}

/// Holds every worker of the shared runtime: nothing spawned on it runs until the result is dropped.
fn hold_runtime_workers() -> HeldWorkers {
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let held = HeldWorkers(gate.clone());
    let workers = super::shared_runtime_workers();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    for _ in 0..workers {
        let (gate, held_tx) = (gate.clone(), held_tx.clone());
        super::shared_ffi_runtime().spawn(async move {
            let _ = held_tx.send(());
            let (open, opened) = &*gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = opened.wait(open).unwrap();
            }
        });
    }
    for _ in 0..workers {
        held_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the runtime's workers were never all held");
    }
    held
}

/// `handle.close` run by a call that is cancelled (an operation tool of a cancelled turn) still
/// closes its session and its server: the cancelled call stops waiting, the close goes on. The
/// call is cancelled before the runtime has run any of the close.
#[test]
fn a_cancelled_call_that_closes_a_session_or_a_server_still_closes_it() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0}}),
    );
    let (server, port) = (
        served["handle"].as_str().unwrap().to_string(),
        served["port"].as_u64().unwrap(),
    );
    let (status, body) = create_session(port);
    assert_eq!(status, 200, "{body}");
    let served_id = body["session_id"].as_str().unwrap().to_string();
    let handle = data("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut reader = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    write!(
        reader,
        "GET /api/sessions/{served_id}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .unwrap();
    let mut first = [0u8; 12];
    reader.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
    let held = hold_runtime_workers();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let closed = super::with_call_cancellation(Some(cancelled), || {
        (
            call("handle.close", json!({ "handle": handle })),
            call("handle.close", json!({ "handle": server })),
        )
    });
    drop(held);
    assert_eq!(closed.0["data"]["closed"], true, "{closed:?}");
    assert_eq!(closed.1["data"]["closed"], true, "{closed:?}");
    // the session's close went on: its log ends with session_closed
    let mut last = Value::Null;
    loop {
        let taken = advance_within(&log, 30);
        assert_eq!(taken["ok"], true, "{taken}");
        if taken["data"]["event"].is_null() {
            break;
        }
        last = taken["data"]["event"].clone();
    }
    assert_eq!(last["kind"], "session_closed", "{last}");
    // and the server's: its session's reader is sent session_closed, then the listener is gone
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    reader
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .unwrap();
    let mut rest = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => rest.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("reading the server's stream: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the server of the cancelled close never ended its stream"
        );
    }
    let rest = String::from_utf8_lossy(&rest);
    assert!(
        rest.contains("session_closed") && rest.contains("server_closed"),
        "{rest}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::net::TcpStream::connect(("127.0.0.1", port as u16)).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the server of the cancelled close still listens"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    data("handle.close", json!({"handle": log}));
    data("handle.close", json!({"handle": persistence}));
}

/// The store refuses an event in the middle of a turn (a full disk): the prompt stream ends, its
/// result names the store's failure, the session closes, and it loads and runs again once the
/// store takes writes.
#[test]
fn a_turn_whose_event_the_store_refuses_fails_its_stream_with_the_stores_error() {
    let model = Model::new("hello");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    let id = opened["session_id"].as_str().unwrap().to_string();
    let database = rusqlite::Connection::open(dir.path().join("sessions.db")).unwrap();
    database
        .busy_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER refuse_events BEFORE INSERT ON ui_events WHEN NEW.kind='turn_end' \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
    let stream = turn["stream"].as_str().unwrap().to_string();
    let events = drain(&stream);
    let last = events.last().expect("the failure");
    assert_eq!(last["event_type"], "error", "{events:?}");
    let refused = failure("agent.stream.result", json!({"stream": stream}));
    assert_eq!(refused["code"], "invalid_request", "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(
        message.contains("session store: cannot append event")
            && message.contains("'turn_end'")
            && message.contains("disk full"),
        "{message}"
    );
    // the session closes, with the reason
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let reason: Option<String> = database
            .query_row(
                "SELECT closed_reason FROM ui_sessions WHERE id=?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        if reason.as_deref() == Some("store_failed") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the session never closed: {reason:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let closed = failure("session.prompt", json!({"handle": handle, "text": "more"}));
    assert_eq!(closed["code"], "invalid_request", "{closed}");
    // the log holds what was stored, with no hole
    let stored: Vec<i64> = database
        .prepare("SELECT sequence FROM ui_events WHERE session_id=?1 ORDER BY sequence")
        .unwrap()
        .query_map([&id], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stored, (1..=stored.len() as i64).collect::<Vec<_>>());
    database
        .execute_batch("DROP TRIGGER refuse_events;")
        .unwrap();
    drop(database);
    data("handle.close", json!({"handle": handle}));
    let loaded = data("session.load", json!({"agent": agent, "session_id": id}));
    let loaded = loaded["handle"].as_str().unwrap().to_string();
    run_turn(&loaded, "again");
    data("handle.close", json!({"handle": loaded}));
    data("handle.close", json!({"handle": persistence}));
}

/// Makes every read of the log that reaches an event of `kind` fail.
fn unreadable_events(dir: &tempfile::TempDir, kind: &str) {
    let database = rusqlite::Connection::open(dir.path().join("sessions.db")).unwrap();
    database
        .busy_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    database
        .execute_batch(&format!(
            "CREATE TRIGGER spoil_events AFTER INSERT ON ui_events WHEN NEW.kind='{kind}' \
             BEGIN UPDATE ui_events SET payload_json='not json' \
             WHERE session_id=NEW.session_id AND sequence=NEW.sequence; END;"
        ))
        .unwrap();
}

/// The store cannot be read in the middle of a turn: the prompt stream's last event names the failure,
/// and so does its result.
#[test]
fn a_turn_whose_log_cannot_be_read_fails_its_stream_with_the_stores_error() {
    let model = Model::new("hello");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    unreadable_events(&dir, "turn_end");
    let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
    let stream = turn["stream"].as_str().unwrap().to_string();
    let events = drain(&stream);
    let last = events.last().expect("the failure");
    assert_eq!(last["event_type"], "error", "{events:?}");
    let refused = failure("agent.stream.result", json!({"stream": stream}));
    assert_eq!(refused["code"], last["data"]["code"], "{refused}");
    assert_eq!(refused["code"], "invalid_request", "{refused}");
    assert_eq!(refused["error"], last["data"]["message"], "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.starts_with("session store: "), "{message}");
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

/// The report of a failed read repeats the sequence of the event before it: a pull that got it and was
/// abandoned is answered with it again, not with the end.
#[test]
fn a_failed_read_of_the_log_is_answered_until_a_pull_names_it() {
    let model = Model::new("hello");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    // After one delivered event, and before the first: the second log is spoilt from its turn's start on.
    for delivered in [1, 0] {
        let opened = data("session.start", json!({"agent": agent}));
        let handle = opened["handle"].as_str().unwrap().to_string();
        let log = data(
            "session.events",
            json!({"handle": handle, "after_sequence": 0}),
        )["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let mut named = json!(null);
        if delivered == 1 {
            let first = data("session.events.advance", json!({"stream": log}));
            assert_eq!(first["event"]["kind"], "sandbox_state", "{first}");
            named = first["sequence"].clone();
            unreadable_events(&dir, "turn_start");
        }
        let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
        drain(turn["stream"].as_str().unwrap());
        let pull = json!({"stream": log, "after": named});
        let failed = data("session.events.advance", pull.clone());
        assert_eq!(failed["event"]["kind"], "error", "{failed}");
        assert_eq!(failed["event"]["sequence"], delivered, "{failed}");
        assert_eq!(data("session.events.advance", pull), failed);
        let next = json!({"stream": log, "after": failed["sequence"]});
        let end = data("session.events.advance", next);
        assert!(end["event"].is_null(), "{end}");
        data("handle.close", json!({"handle": log}));
        data("handle.close", json!({"handle": handle}));
    }
    data("handle.close", json!({"handle": persistence}));
}

/// One session id is live once: under a second agent definition over the same store (another
/// session host of this process) it is refused until the first has closed it.
#[test]
fn a_session_live_under_one_agent_is_refused_to_another_agent_over_the_same_store() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let first_agent = agent(&model, &persistence);
    let mut second_agent = first_agent.clone();
    second_agent["instructions"] = json!("another definition");
    let first = data("session.start", json!({"agent": first_agent}));
    let id = first["session_id"].as_str().unwrap().to_string();
    let refused = failure(
        "session.load",
        json!({"agent": second_agent, "session_id": id}),
    );
    assert_eq!(refused["code"], "conflict", "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(
        message.contains("is open in another session host of this process"),
        "{message}"
    );
    // the first agent's session is untouched, and a second handle of that agent is still given
    let first = first["handle"].as_str().unwrap().to_string();
    run_turn(&first, "still mine");
    let again = data(
        "session.load",
        json!({"agent": first_agent, "session_id": id}),
    );
    data("handle.close", json!({"handle": again["handle"]}));
    data("handle.close", json!({"handle": first}));
    // closed there: the other agent has it now, and the first is refused in turn
    let second = data(
        "session.load",
        json!({"agent": second_agent, "session_id": id}),
    );
    let refused = failure(
        "session.load",
        json!({"agent": first_agent, "session_id": id}),
    );
    assert_eq!(refused["code"], "conflict", "{refused}");
    data("handle.close", json!({"handle": second["handle"]}));
    data("handle.close", json!({"handle": persistence}));
}

/// The store refuses the `turn_start` of the second prompt: `session.prompt` fails, it does not
/// answer with the first turn's result.
#[test]
fn a_prompt_whose_turn_start_the_store_refuses_is_an_error() {
    let model = Model::new("the first answer");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    run_turn(&handle, "one");
    let database = rusqlite::Connection::open(dir.path().join("sessions.db")).unwrap();
    database
        .busy_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER refuse_events BEFORE INSERT ON ui_events WHEN NEW.kind='turn_start' \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let refused = failure("session.prompt", json!({"handle": handle, "text": "two"}));
    assert_eq!(refused["code"], "invalid_request", "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("disk full"),
        "{refused}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    database
        .execute_batch("DROP TRIGGER refuse_events;")
        .unwrap();
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

/// A start or load cancelled when it has just made its handle leaves no live session: nobody was
/// given the handle, so it is closed.
#[test]
fn an_open_cancelled_as_it_finishes_leaves_no_session() {
    let dir = tempfile::tempdir().unwrap();
    let model = Model::scripted(vec![]);
    let persistence = store(&dir);
    let mut definition = agent(&model, &persistence);
    definition["name"] = json!("cancelled-open");
    let started = data("session.start", json!({ "agent": definition }));
    let stored = started["session_id"].clone();
    data("handle.close", json!({ "handle": started["handle"] }));

    for (op, payload) in [
        ("session.start", json!({ "agent": definition })),
        (
            "session.load",
            json!({ "agent": definition, "session_id": stored }),
        ),
    ] {
        let cancelled = tokio_util::sync::CancellationToken::new();
        let (made, is_made) = std::sync::mpsc::channel();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        let (token, may_go_on) = (cancelled.clone(), std::sync::Mutex::new(may_go_on));
        super::sessions::open_hooks().insert(
            "cancelled-open".into(),
            Box::new(move |value: &Value| {
                let handle = value["handle"].as_str().unwrap().to_string();
                let session = super::sessions::session_of(&handle).unwrap();
                made.send((handle, session)).unwrap();
                token.cancel();
                // the future does not end before the call has taken the cancelled path
                let _ = may_go_on
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }),
        );
        let out = super::with_call_cancellation(Some(cancelled), || call(op, payload));
        go_on.send(()).unwrap();
        assert_eq!(out["ok"], false, "{op}: {out}");
        let (handle, session) = is_made
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !session.close_finished() || super::sessions::session_of(&handle).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "{op}: the session stayed live"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        super::sessions::open_hooks().remove("cancelled-open");
    }
}

/// The token that stops a session's host requests when it is closed belongs to that session: a
/// handle's close leaves it in place while another handle holds the session, and a session loaded
/// again, under this agent or another one on the same store, has a token of its own that the close
/// of the earlier one does not reach.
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
    let token_of = |handle: &str| {
        super::sessions::closing_token_of(handle).expect("an open session has a closing token")
    };

    // Two handles of one live session share its token; the last close cancels it.
    let started = data("session.start", json!({"agent": agent}));
    let (first, id) = (started["handle"].as_str().unwrap(), &started["session_id"]);
    let second = load(&agent, id);
    let token = token_of(&second);
    data("handle.close", json!({"handle": first}));
    assert!(!token.is_cancelled());
    assert!(super::sessions::closing_token_of(&second).is_some());
    data("handle.close", json!({"handle": second}));
    assert!(token.is_cancelled());

    // Loaded again by another host (another agent definition), then by the first one.
    let mut other_agent = agent.clone();
    other_agent["name"] = json!("session-test-other");
    for definition in [&other_agent, &agent] {
        let again = load(definition, id);
        let token = token_of(&again);
        assert!(!token.is_cancelled());
        data("handle.close", json!({"handle": again}));
        assert!(token.is_cancelled());
    }
    data("handle.close", json!({"handle": persistence}));
}

/// The answers of the operations that name an item the session does not have, one for each kind,
/// and of one that names files nobody recorded.
/// An operation that is not built yet says so, and that is its answer here.
pub(super) fn answers_for_missing_items() -> Vec<Value> {
    let model = Model::new("never asked");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let started = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    );
    let handle = &started["handle"];
    let mut answers = Vec::new();
    for (operation, kind, member, rest) in [
        (
            "session.answer_permission",
            "permission",
            "request_id",
            json!({"option_id": "allow_once"}),
        ),
        (
            "session.answer_question",
            "question",
            "request_id",
            json!({"text": "a"}),
        ),
        (
            "session.answer_plan",
            "plan",
            "request_id",
            json!({"decision": "rejected"}),
        ),
        (
            "session.update_queued",
            "queued_message",
            "message_id",
            json!({"delivery": "queue"}),
        ),
        (
            "session.remove_queued",
            "queued_message",
            "message_id",
            json!({}),
        ),
        ("session.remove_rule", "rule", "rule_id", json!({})),
        ("session.remove_folder", "folder", "path", json!({})),
        (
            "session.preview_checkpoint",
            "checkpoint",
            "checkpoint_id",
            json!({"restore": "files"}),
        ),
        (
            "session.restore_checkpoint",
            "checkpoint",
            "checkpoint_id",
            json!({"restore": "files"}),
        ),
    ] {
        // a path, so that it is a folder's id too
        let id = "/no/such/item";
        let mut payload = rest;
        payload["handle"] = handle.clone();
        payload[member] = json!(id);
        let answer = failure(operation, payload);
        if answer["details"]["reason"] == "not_built" {
            assert_eq!(answer["code"], "unavailable", "{operation}: {answer}");
            answers.push(answer);
            continue;
        }
        assert_eq!(answer["code"], "item_not_found", "{operation}: {answer}");
        assert_eq!(
            answer["details"],
            json!({"kind": kind, "id": id}),
            "{operation}"
        );
        answers.push(answer);
    }
    // without a folder there are no files to go back
    let turn = data("session.prompt", json!({"handle": handle, "text": "hi"}));
    drain(turn["stream"].as_str().unwrap());
    let answer = failure(
        "session.restore_checkpoint",
        json!({"handle": handle, "checkpoint_id": "cp-1", "restore": "files"}),
    );
    assert_eq!(answer["code"], "unavailable", "{answer}");
    assert_eq!(answer["details"], json!({"reason": "folder_missing"}));
    answers.push(answer);
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
    answers
}

/// The answer of an agent's HTTP server to a client that asks for what only the host may allow.
pub(super) fn answer_to_a_client_that_may_not() -> Value {
    let model = Model::new("never asked");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let served = data(
        "session.serve_http",
        json!({"agent": agent(&model, &persistence), "options": {"port": 0}}),
    );
    let port = served["port"].as_u64().unwrap();
    let body = json!({"options": {"sandbox": "off"}});
    let (status, answer) = plain_request(port, "POST", "/api/sessions", &body);
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["code"], "forbidden", "{answer}");
    assert_eq!(answer["details"], json!({"option": "allow_unconfined"}));
    data("handle.close", json!({"handle": served["handle"]}));
    data("handle.close", json!({"handle": persistence}));
    answer
}

/// An app may call its operation tool `fetch`, which is a name of a read-only kind, and one of
/// ish's own names over another operation is its tool too.
#[test]
fn a_session_goes_by_what_an_operation_tool_declares_not_by_its_name() {
    let tool = |name: &str, declared: Value| {
        let mut tool = json!({
            "name": name, "operation": "crypto.sha256", "description": "hashes",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
        });
        let members = tool.as_object_mut().unwrap();
        members.extend(declared.as_object().unwrap().clone());
        tool
    };
    for (name, declared, reads_only) in [
        ("fetch", json!({"mutates": true}), false),
        ("fetch", json!({}), false),
        ("read", json!({}), false),
        ("fetch", json!({"read_only": true}), true),
        ("fetch", json!({"mutates": false}), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let persistence = store(&dir);
        for mode in ["ask", "readonly"] {
            let model = Model::scripted(vec![
                chat_tool_call_reply(name, &json!({"text": "a"})),
                chat_reply("done", 3, 2),
            ]);
            let mut agent = agent(&model, &persistence);
            agent["tools"] = json!([tool(name, declared.clone())]);
            let options = json!({"mode": mode, "interactive": true});
            let started = data("session.start", json!({"agent": agent, "options": options}));
            let handle = started["handle"].clone();
            let turn = data("session.prompt", json!({"handle": handle, "text": "go"}))["stream"]
                .as_str()
                .unwrap()
                .to_string();
            let mut asked = false;
            loop {
                let event = data(
                    "agent.stream.advance",
                    crate::ffi::stream::behind(turn.clone()),
                )["event"]
                    .clone();
                if event.is_null() || event["event_type"] == "turn_end" {
                    break;
                }
                if event["event_type"] == "permission_requested" {
                    asked = true;
                    data("session.cancel", json!({"handle": handle}));
                }
            }
            let what = format!("{name} {declared} in {mode}");
            assert_eq!(asked, mode == "ask" && !reads_only, "{what}");
            let request = model.requests.lock().unwrap()[0].clone();
            let body = request
                .split_once("\r\n\r\n")
                .map_or(&*request, |(_, body)| body);
            let request: Value = serde_json::from_str(body).unwrap();
            let offered = request["tools"].as_array().is_some_and(|tools| {
                let mut names = tools.iter().map(|tool| &tool["function"]["name"]);
                names.any(|offered| offered == name)
            });
            assert_eq!(offered, mode == "ask" || reads_only, "{what}: {request}");
            data("handle.close", json!({"handle": handle}));
        }
        data("handle.close", json!({"handle": persistence}));
    }
}

/// A close that returned leaves the session free: another host opens it at once. Two agents over one store have two
/// hosts, and every session goes from one to the other.
#[test]
fn a_session_can_be_opened_elsewhere_as_soon_as_a_close_returned() {
    const ROUNDS: usize = 200;
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agents: Vec<Value> = ["one", "two"]
        .iter()
        .map(|name| {
            let mut agent = agent(&model, &persistence);
            agent["name"] = json!(name);
            agent
        })
        .collect();
    // each keeps its host for the whole test: what a close leaves behind is not freed with the host
    let kept: Vec<Value> = agents
        .iter()
        .map(|agent| data("session.start", json!({ "agent": agent }))["handle"].clone())
        .collect();
    // a busy thread per processor beside the test's own work: a task that is only nearly done is seen
    let stop = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = (0..std::thread::available_parallelism().map_or(4, usize::from))
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || while !stop.load(Ordering::Relaxed) {})
        })
        .collect();
    let elsewhere = |round: usize, id: &str, closed: &str| {
        let loaded = call(
            "session.load",
            json!({"agent": agents[(round + 1) % 2], "session_id": id}),
        );
        assert_eq!(loaded["ok"], true, "round {round}, {closed}: {loaded}");
        data("handle.close", json!({"handle": loaded["data"]["handle"]}));
    };
    for round in 0..ROUNDS {
        let agent = &agents[round % 2];
        let opened = data("session.start", json!({"agent": agent}));
        data("handle.close", json!({"handle": opened["handle"]}));
        elsewhere(round, opened["session_id"].as_str().unwrap(), "a session");

        let served = data(
            "session.serve_http",
            json!({"agent": agent, "options": {"port": 0}}),
        );
        let port = served["port"].as_u64().unwrap();
        let (status, made) = plain_request(port, "POST", "/api/sessions", &json!({}));
        assert_eq!(status, 200, "{made}");
        data("handle.close", json!({"handle": served["handle"]}));
        elsewhere(
            round,
            made["session_id"].as_str().unwrap(),
            "an HTTP server",
        );

        let made = serve_acp_once(agent, false);
        elsewhere(round, made["sessionId"].as_str().unwrap(), "an ACP server");
    }
    stop.store(true, Ordering::Relaxed);
    busy.into_iter().for_each(|thread| thread.join().unwrap());
    for handle in kept {
        data("handle.close", json!({ "handle": handle }));
    }
    data("handle.close", json!({"handle": persistence}));
}

/// The user's settings file counts for an ACP client of an agent only where the server was started with it.
#[test]
fn an_acp_server_reads_the_settings_files_when_it_is_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let settings = json!({"default_mode": "readonly"}).to_string();
    std::fs::write(dir.path().join("settings.json"), settings).unwrap();
    let persistence = store(&dir);
    let agent = agent(&Model::new("unused"), &persistence);
    let mode =
        |settings_files| serve_acp_once(&agent, settings_files)["modes"]["currentModeId"].clone();
    assert_ne!(mode(false), json!("readonly"));
    assert_eq!(mode(true), json!("readonly"));
    data("handle.close", json!({"handle": persistence}));
}

/// `session.serve_acp` for a client that makes one session and leaves; the answer to `session/new`.
fn serve_acp_once(agent: &Value, settings_files: bool) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let host = super::sessions::host_of(agent, None, true).unwrap();
    super::run_on_shared_ffi_runtime_no_enter(async move {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_read, server_write) = tokio::io::split(server);
        let (read, mut write) = tokio::io::split(client);
        let client = tokio::spawn(async move {
            let asked = [
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
            ];
            for message in asked {
                let line = format!("{message}\n");
                write.write_all(line.as_bytes()).await.unwrap();
            }
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut made = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == 2 {
                    made = Some(message["result"].clone());
                    write.shutdown().await.unwrap();
                }
            }
            made.expect("no session was made")
        });
        super::sessions::serve_acp_on(host, None, Vec::new(), settings_files, server_read, server_write)
            .await
            .unwrap();
        client.await.unwrap()
    })
    .unwrap()
}

/// The agent's model key is not stored or shown, also when the model writes it.
#[test]
fn the_key_of_the_agents_model_is_hidden_in_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let key = "agent-model-key-0001";
    let model = Model::new(&format!("the key is {key}."));
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    agent["model_config"]["api_key"] = json!(key);
    let started = data("session.start", json!({"agent": agent}));
    let handle = started["handle"].as_str().unwrap();
    let turn = data(
        "session.prompt",
        json!({"handle": handle, "text": format!("I gave you {key}")}),
    );
    let events = json!(drain(turn["stream"].as_str().unwrap())).to_string();
    assert!(events.contains("the key is [redacted]"), "{events}");
    assert!(!events.contains(key), "{events}");
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

/// An agent whose tools are those of a sandbox at `root`.
fn agent_at(model: &Model, persistence: &str, root: &std::path::Path) -> Value {
    let created = data(
        "sandbox.create",
        json!({"root_dir": root.to_str().unwrap()}),
    );
    let mut agent = agent(model, persistence);
    agent["tools"] = data("sandbox.tools", json!({"handle": created["handle"]}))["tools"].clone();
    agent
}

#[test]
fn a_sessions_tools_reach_a_folder_that_was_added() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    let added = tempfile::tempdir().unwrap();
    std::fs::write(added.path().join("a.txt"), "beside\n").unwrap();
    let file = added.path().join("a.txt").to_str().unwrap().to_string();
    let call = || chat_tool_call_reply("read", &json!({"path": file}));
    // A read outside the folders ends its turn, so the first turn asks the model once.
    let new = added.path().join("b.txt");
    let write = json!({"path": new.to_str().unwrap(), "content": "there\n"});
    let replies = [
        call(),
        call(),
        chat_reply("done", 3, 2),
        chat_tool_call_reply("write", &write),
        chat_reply("done", 3, 2),
    ];
    let model = Model::scripted(replies.into());
    let dir = tempfile::tempdir().unwrap();
    let agent = agent_at(&model, &store(&dir), root.path());
    let cwd = root.path().to_str().unwrap();
    let opened = data(
        "session.start",
        json!({"agent": agent, "options": {"mode": "auto", "cwd": cwd}}),
    );
    let handle = &opened["handle"];
    let read = || {
        let turn = data("session.prompt", json!({"handle": handle, "text": "go"}));
        let events = drain(turn["stream"].as_str().unwrap());
        let end = events
            .iter()
            .find(|event| event["event_type"] == "tool_end");
        end.unwrap_or_else(|| panic!("{events:?}"))["data"]["result"].to_string()
    };
    assert!(!read().contains("beside"));
    let added = added.path().to_str().unwrap();
    data(
        "session.add_folder",
        json!({"handle": handle, "path": added}),
    );
    let after = read();
    assert!(after.contains("beside"), "{after}");
    read();
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "there\n");
    data("handle.close", json!({"handle": handle}));
}

/// A `coding` agent has the instruction files of a folder added to the session from the next turn
/// on, and no longer once the folder is removed.
#[test]
fn a_coding_session_follows_the_instructions_of_an_added_folder() {
    let root = tempfile::tempdir().unwrap();
    let added = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("AGENTS.md"), "Rule of the own folder.").unwrap();
    std::fs::write(added.path().join("AGENTS.md"), "Rule of the added folder.").unwrap();
    let model = Model::new("done");
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent_at(&model, &store(&dir), root.path());
    agent["preset"] = json!("coding");
    let cwd = root.path().to_str().unwrap();
    let opened = data(
        "session.start",
        json!({"agent": agent, "options": {"mode": "auto", "cwd": cwd}}),
    );
    let handle = &opened["handle"];
    let asked = || {
        let turn = data("session.prompt", json!({"handle": handle, "text": "go"}));
        drain(turn["stream"].as_str().unwrap());
        let request = model.requests.lock().unwrap().last().unwrap().clone();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        body["messages"][0]["content"].to_string()
    };
    let heading = "Instructions of the added workspace folder";
    let first = asked();
    assert!(first.contains("Rule of the own folder."), "{first}");
    assert!(!first.contains("Rule of the added folder."), "{first}");
    let path = added.path().to_str().unwrap();
    data(
        "session.add_folder",
        json!({"handle": handle, "path": path}),
    );
    let with = asked();
    assert!(with.contains(heading), "{with}");
    assert!(with.contains("Rule of the added folder."), "{with}");
    assert_eq!(with.matches("Rule of the own folder.").count(), 1, "{with}");
    data(
        "session.remove_folder",
        json!({"handle": handle, "path": path}),
    );
    let without = asked();
    assert!(!without.contains("Rule of the added folder."), "{without}");
    data("handle.close", json!({"handle": handle}));
}

#[test]
fn a_sessions_tools_work_in_its_folder_and_the_diff_is_of_that_file() {
    use super::sse_fixtures::chat_tool_call_reply;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("sub/deep")).unwrap();
    std::fs::write(root.path().join("f.txt"), "root\n").unwrap();
    std::fs::write(root.path().join("sub/f.txt"), "sub\n").unwrap();
    let absolute = root.path().join("sub").to_str().unwrap().to_string();
    for cwd in ["sub", &absolute] {
        std::fs::write(root.path().join("sub/f.txt"), "sub\n").unwrap();
        let model = Model::scripted(vec![
            chat_tool_call_reply("write", &json!({"path": "f.txt", "content": "new\n"})),
            chat_tool_call_reply(
                "bash",
                &json!({"command": "cat f.txt; ls ..", "cwd": "deep/.."}),
            ),
            chat_reply("done", 3, 2),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_at(&model, &store(&dir), root.path());
        let opened = data(
            "session.start",
            json!({"agent": agent, "options": {"cwd": cwd}}),
        );
        let turn = data(
            "session.prompt",
            json!({"handle": opened["handle"], "text": "go"}),
        );
        let events = drain(turn["stream"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.path().join("sub/f.txt")).unwrap(),
            "new\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("f.txt")).unwrap(),
            "root\n"
        );
        let text = serde_json::to_string(&events).unwrap();
        assert!(
            events.iter().any(|event| {
                let diff = event["data"]["diff"].to_string();
                diff.contains("sub") && diff.contains("new") && !diff.contains("root\\n")
            }),
            "{text}"
        );
        let requests = model.requests.lock().unwrap().clone();
        assert!(requests[2].contains("new\\nf.txt\\nsub"), "{}", requests[2]);
        data("handle.close", json!({"handle": opened["handle"]}));
    }
}

#[test]
fn a_session_folder_that_is_missing_a_file_or_outside_the_root_is_refused_at_the_open() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    std::fs::write(root.path().join("file"), "x").unwrap();
    let model = Model::new("done");
    let dir = tempfile::tempdir().unwrap();
    let agent = agent_at(&model, &store(&dir), root.path());
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": {"port": 0, "allow_session_cwd": true}}),
    );
    let port = served["port"].as_u64().unwrap();
    let mut refused = vec!["missing", "file", "..", outside.path().to_str().unwrap()];
    if cfg!(unix) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.path().join("out")).unwrap();
        refused.push("out");
    }
    for cwd in refused {
        let options = json!({"cwd": cwd});
        let error = failure("session.start", json!({"agent": agent, "options": options}));
        assert_eq!(error["code"], "invalid_argument", "{cwd}: {error}");
        assert!(error["error"].as_str().unwrap().contains(cwd), "{error}");
        let (status, answer) = plain_request(
            port,
            "POST",
            "/api/sessions",
            &json!({ "options": options }),
        );
        assert_eq!(
            (status, answer["code"].as_str()),
            (400, Some("invalid_argument")),
            "{answer}"
        );
    }
    data("handle.close", json!({"handle": served["handle"]}));

    // A folder that is gone later: the turn fails, and so does a load.
    let opened = data(
        "session.start",
        json!({"agent": agent, "options": {"cwd": "sub"}}),
    );
    std::fs::remove_dir(root.path().join("sub")).unwrap();
    let turn = data(
        "session.prompt",
        json!({"handle": opened["handle"], "text": "go"}),
    );
    let events = drain(turn["stream"].as_str().unwrap());
    assert!(
        serde_json::to_string(&events)
            .unwrap()
            .contains("not an existing folder"),
        "{events:?}"
    );
    assert!(model.requests.lock().unwrap().is_empty());
    data("handle.close", json!({"handle": opened["handle"]}));
    let load = json!({"agent": agent, "session_id": opened["session_id"]});
    assert_eq!(
        failure("session.load", load.clone())["code"],
        "invalid_argument"
    );
    std::fs::create_dir(root.path().join("sub")).unwrap();
    let loaded = data("session.load", load);
    data("handle.close", json!({"handle": loaded["handle"]}));
}

/// The stored state of session `id` in the store of `dir`.
fn stored_state(dir: &tempfile::TempDir, id: &str) -> Value {
    let store =
        crate::engine::session::SessionStore::open(&dir.path().join("sessions.db")).unwrap();
    serde_json::to_value(store.load_state(id).unwrap().unwrap()).unwrap()
}

#[test]
fn a_session_whose_folder_is_gone_is_loaded_into_another_one_and_keeps_it() {
    use super::sse_fixtures::chat_tool_call_reply;
    let outside = tempfile::tempdir().unwrap();
    for isolated in [false, true] {
        let root = tempfile::tempdir().unwrap();
        for folder in ["old", "new"] {
            std::fs::create_dir(root.path().join(folder)).unwrap();
        }
        let model = Model::scripted(vec![
            chat_tool_call_reply("write", &json!({"path": "f.txt", "content": "x"})),
            chat_reply("done", 3, 2),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(&model, &store(&dir));
        let sandbox = data(
            "sandbox.create",
            json!({"root_dir": root.path().to_str().unwrap(), "isolated": isolated}),
        );
        agent["tools"] =
            data("sandbox.tools", json!({"handle": sandbox["handle"]}))["tools"].clone();
        let opened = data(
            "session.start",
            json!({"agent": agent, "options": {"cwd": "old"}}),
        );
        let id = opened["session_id"].as_str().unwrap().to_string();
        data("handle.close", json!({"handle": opened["handle"]}));
        std::fs::remove_dir(root.path().join("old")).unwrap();

        let load = |cwd: Option<&str>| {
            let mut request = json!({"agent": agent, "session_id": id});
            if let Some(cwd) = cwd {
                request["cwd"] = json!(cwd);
            }
            request
        };
        let before = stored_state(&dir, &id);
        let gone = failure("session.load", load(None));
        assert_eq!(gone["code"], "invalid_argument", "{gone}");
        let message = gone["error"].as_str().unwrap();
        assert!(
            message.contains("not an existing folder")
                && message.contains("load the session with a cwd"),
            "{message}"
        );
        for cwd in ["missing", "..", outside.path().to_str().unwrap()] {
            let refused = failure("session.load", load(Some(cwd)));
            assert_eq!(refused["code"], "invalid_argument", "{cwd}: {refused}");
            let message = refused["error"].as_str().unwrap();
            assert!(message.contains(cwd), "{message}");
        }
        let mut number = load(None);
        number["cwd"] = json!(5);
        assert_eq!(failure("session.load", number)["code"], "invalid_request");
        assert_eq!(stored_state(&dir, &id), before, "a refused load wrote");

        let loaded = data("session.load", load(Some("new")));
        data("handle.close", json!({"handle": loaded["handle"]}));
        // kept: a later load names none
        let loaded = data("session.load", load(None));
        let turn = data(
            "session.prompt",
            json!({"handle": loaded["handle"], "text": "go"}),
        );
        drain(turn["stream"].as_str().unwrap());
        assert!(root.path().join("new/f.txt").is_file());

        // live: a refused load leaves it where it is, an accepted one moves it for every handle
        let session = super::sessions::session_of(loaded["handle"].as_str().unwrap()).unwrap();
        let folder = session.cwd();
        failure("session.load", load(Some("missing")));
        assert_eq!(session.cwd(), folder);
        let root_path = root.path().to_str().unwrap();
        let again = data("session.load", load(Some(root_path)));
        assert_eq!(session.cwd().as_deref(), Some(root_path));
        assert_eq!(stored_state(&dir, &id)["cwd"], root_path);
        data("handle.close", json!({"handle": again["handle"]}));
        data("handle.close", json!({"handle": loaded["handle"]}));
    }
}

#[test]
fn a_session_without_a_sandbox_needs_a_folder_that_exists() {
    let dir = tempfile::tempdir().unwrap();
    let model = Model::new("done");
    let agent = agent(&model, &store(&dir));
    let missing = dir.path().join("missing").to_str().unwrap().to_string();
    let start = |cwd: &str| json!({"agent": agent, "options": {"cwd": cwd}});
    assert_eq!(
        failure("session.start", start(&missing))["code"],
        "invalid_argument"
    );
    let opened = data("session.start", start(dir.path().to_str().unwrap()));
    data("handle.close", json!({"handle": opened["handle"]}));
}

/// The sessions of an agent whose persistence handle is not open must not go to the default store.
#[test]
fn a_persistence_handle_that_is_not_open_starts_no_session() {
    let agent = json!({"model": "gpt-4o-mini", "persistence_handle": "wal_none"});
    let out: Value = serde_json::from_str(&ish_invoke_json(
        "session.start",
        &json!({"agent": agent}).to_string(),
    ))
    .unwrap();
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["error"], "Invalid persistence handle", "{out}");
}

/// A skill that is asked for, or lies in the workspace, and is not offered is named in the warnings of a
/// run and of each turn of a session, with why.
#[cfg(unix)]
#[test]
fn a_run_and_a_session_say_which_skills_they_leave_out() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let skill = |folder: std::path::PathBuf| {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "text").unwrap();
    };
    let workspace = dir.path().join("workspace");
    skill(dir.path().join("elsewhere/far"));
    skill(dir.path().join("skills/own"));
    std::fs::create_dir_all(workspace.join("skills")).unwrap();
    for link in ["skills/far", "workspace/skills/far"] {
        std::os::unix::fs::symlink(dir.path().join("elsewhere/far"), dir.path().join(link))
            .unwrap();
    }
    let mut named = agent(&model, &persistence);
    named["skill_paths"] = json!([dir.path().join("skills")]);
    let mut found = agent(&model, &persistence);
    found["name"] = json!("found");
    found["tool_toggles"] = json!({"skills": true});
    let sandbox = data("sandbox.create", json!({"root_dir": workspace}));
    found["sandbox_handle"] = sandbox["handle"].clone();

    for (definition, link) in [(named, "skills/far"), (found, "workspace/skills/far")] {
        let link = dir.path().join(link);
        let link = link.to_str().unwrap();
        let mut run = definition.clone();
        run["prompt"] = json!("go");
        let run = data("agent.run", run);
        let started = data("session.start", json!({"agent": definition}));
        let handle = started["handle"].as_str().unwrap();
        let turn = data("session.prompt", json!({"handle": handle, "text": "go"}));
        let events = drain(turn["stream"].as_str().unwrap());
        for said in [run["warnings"].to_string(), json!(events).to_string()] {
            assert!(said.contains("skill_not_loaded"), "{said}");
            assert!(said.contains(link), "{said}");
            assert!(said.contains("leads out of"), "{said}");
        }
        data("handle.close", json!({ "handle": handle }));
    }
}

/// What `agent.run` refuses of an agent, `session.start` refuses as the session is opened, in the same words;
/// and so where the session is loaded or served.
#[test]
fn a_session_refuses_at_its_start_what_a_run_refuses_of_its_agent() {
    let dir = tempfile::tempdir().unwrap();
    let model = Model::new("unused");
    let good = agent(&model, &store(&dir));
    for (member, value, named) in [
        ("guardrails", json!({"input": 5}), "guardrails.input"),
        (
            "guardrails",
            json!({"input": [{"denied_commands": [5]}]}),
            "denied_commands",
        ),
        ("guardrails", json!({"input": [null]}), "guardrails.input"),
        (
            "guardrails",
            json!({"inputs": []}),
            "unknown option 'inputs'",
        ),
        ("max_cost_usd", json!(-1), "max_cost_usd"),
        ("tool_errors", json!("throw"), "tool_errors"),
        (
            "structured_output_schema",
            json!({"type": 5}),
            "JSON Schema type",
        ),
        (
            "subagents",
            json!([{"name": "a", "description": "d", "max_turn": 1}]),
            "unknown option 'max_turn'",
        ),
    ] {
        let mut bad = good.clone();
        bad[member] = value;
        let mut run = bad.clone();
        run["user_prompt"] = json!("hi");
        run.as_object_mut().unwrap().remove("persistence_handle");
        // as a host's call of `agent.run` reads its request, which the C ABI walks first
        let refused_run = match super::request_walk::request("agent.run", &run.to_string()) {
            Ok(walked) => failure("agent.run", walked),
            Err(refusal) => crate::ffi::error_envelope(refusal),
        };
        for (op, payload) in [
            ("session.start", json!({"agent": bad})),
            ("session.load", json!({"agent": bad, "session_id": "s"})),
            ("session.serve_acp", json!({"agent": bad})),
            ("session.serve_http", json!({"agent": bad})),
        ] {
            let refused = failure(op, payload);
            assert!(
                refused.to_string().contains(named),
                "{op} {member}: {refused}"
            );
            assert_eq!(
                refused["code"], refused_run["code"],
                "{op} {member}: {refused_run}"
            );
        }
    }
}

/// A session's agent is read again at every turn, so what belongs to one run is refused as the session is
/// opened: an approval given there would run its `requires_approval` tool at every turn without an ask.
#[test]
fn a_session_refuses_in_its_agent_what_belongs_to_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let model = Model::new("unused");
    let mut good = agent(&model, &store(&dir));
    good["tools"] =
        json!([{"name": "pay", "operation": "crypto.sha256", "requires_approval": true}]);
    let approved = json!([{"name": "pay", "arguments": {"amount": 5}}]);
    for (member, value) in [
        ("approved_actions", approved),
        ("history", json!([])),
        ("spent", json!({"turns": 1})),
        ("user_prompt", json!("hi")),
        ("resume_checkpoint", json!(true)),
        ("checkpoint_run_id", json!("run")),
        ("stream_handle", json!("stream")),
        ("trace_id", json!("trace")),
        ("trace_context", json!({})),
    ] {
        let mut bad = good.clone();
        bad[member] = value;
        for (op, payload) in [
            ("session.start", json!({"agent": bad})),
            ("session.load", json!({"agent": bad, "session_id": "s"})),
            ("session.serve_acp", json!({"agent": bad})),
            ("session.serve_http", json!({"agent": bad})),
        ] {
            let refused = failure(op, payload);
            assert_eq!(
                refused["code"], "invalid_argument",
                "{op} {member}: {refused}"
            );
            let said = format!("{member} belongs to one run: a session's agent cannot hold it");
            assert_eq!(refused["error"], said, "{op}: {refused}");
        }
    }
    // unset is nothing held
    good["approved_actions"] = Value::Null;
    good["history"] = Value::Null;
    let opened = data("session.start", json!({ "agent": good }));
    data("handle.close", json!({"handle": opened["handle"]}));
}
