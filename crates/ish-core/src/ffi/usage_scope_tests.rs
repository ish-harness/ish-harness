//! A nested run the host starts with a forwarded `delegation` (a host subagent's run, an async fleet
//! job's run) counts its usage in the delegating run's totals, and that run's budgets bound it.

use super::async_fleet::open_fleet;
use super::handles::global_registry;
use super::host_ops::HostCall;
use super::{run_agent, HostRunExtras, HOST_SUBAGENT_CALLBACK_NAME};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

type ToolHandler = Box<dyn Fn(&str, &Value) -> (i32, String) + Send + Sync>;

/// A scripted model (each reply reports its own `prompt_tokens`) and a host tool callback.
struct Harness {
    replies: Mutex<VecDeque<Value>>,
    /// Called before the model answers call `n` (from 0).
    before_call: Box<dyn Fn(usize) + Send + Sync>,
    calls: Mutex<usize>,
    tool_handler: ToolHandler,
}

impl Harness {
    fn new(replies: Vec<Value>, tool_handler: ToolHandler) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            before_call: Box::new(|_| {}),
            calls: Mutex::new(0),
            tool_handler,
        }
    }

    fn model(replies: Vec<Value>) -> Self {
        Self::new(
            replies,
            Box::new(|name, _| (1, format!("unexpected tool {name}"))),
        )
    }

    fn run(&self, request: &Value) -> Result<Value, String> {
        let user_data = self as *const Harness as usize;
        run_agent(
            request,
            global_registry(),
            None,
            None,
            None,
            Some((tool_callback, release_text, user_data)),
            None,
            Some((model_callback, release_text, user_data)),
            HostRunExtras::default(),
        )
    }
}

fn reply(content: &str, prompt_tokens: u64) -> Value {
    json!({"content": content, "tool_calls": [], "prompt_tokens": prompt_tokens, "completion_tokens": 0})
}

fn tool_call(name: &str, arguments: Value, prompt_tokens: u64) -> Value {
    json!({"content": null, "tool_calls": [{"id": "call_1", "name": name, "arguments": arguments}],
           "prompt_tokens": prompt_tokens, "completion_tokens": 0})
}

unsafe extern "C" fn model_callback(
    _request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let harness = &*(user_data as *const Harness);
    let call = {
        let mut calls = harness.calls.lock();
        *calls += 1;
        *calls - 1
    };
    (harness.before_call)(call);
    let response = harness
        .replies
        .lock()
        .pop_front()
        .unwrap_or_else(|| reply("script exhausted", 0));
    *result = CString::new(response.to_string()).unwrap().into_raw();
    0
}

unsafe extern "C" fn tool_callback(
    name: *const c_char,
    arguments: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let harness = &*(user_data as *const Harness);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let arguments: Value =
        serde_json::from_str(&CStr::from_ptr(arguments).to_string_lossy()).unwrap();
    let (status, text) = (harness.tool_handler)(&name, &arguments);
    let text = if status == 0 {
        json!(text).to_string()
    } else {
        text
    };
    *result = CString::new(text).unwrap().into_raw();
    status
}

unsafe extern "C" fn release_text(result: *const c_char, _user_data: *mut c_void) {
    drop(CString::from_raw(result as *mut c_char));
}

/// The parent delegates once to the host subagent `reviewer` (10 tokens), then answers (10 tokens).
/// The host runs the child as its own run with the forwarded `delegation`; the child's model
/// reports `child_tokens`. Returns the parent's outcome and the child's envelope.
fn delegate_once(parent_extra: Value, child_tokens: u64) -> (Result<Value, String>, Value) {
    let child_envelope = Arc::new(Mutex::new(Value::Null));
    let seen = child_envelope.clone();
    let parent = Harness::new(
        vec![
            tool_call(
                "task",
                json!({"subagent_name": "reviewer", "prompt": "Review"}),
                10,
            ),
            reply("parent done", 10),
        ],
        Box::new(move |name, arguments| {
            assert_eq!(name, HOST_SUBAGENT_CALLBACK_NAME);
            assert!(
                arguments["delegation"]["usage_scope"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("us_")),
                "{arguments}"
            );
            let child = Harness::model(vec![reply("child done", child_tokens)]);
            let outcome = child.run(&json!({
                "name": "reviewer",
                "user_prompt": arguments["prepared_prompt"],
                "delegation": arguments["delegation"],
            }));
            let envelope = match &outcome {
                Ok(result) => json!({"ok": true, "data": result}),
                Err(error) => super::agent_run_error_envelope(error.clone()),
            };
            *seen.lock() = envelope.clone();
            match outcome {
                Ok(result) => (0, result["content"].as_str().unwrap_or("").to_string()),
                Err(_) => (1, envelope["error"].as_str().unwrap_or("").to_string()),
            }
        }),
    );
    let mut request = json!({
        "user_prompt": "Review the API",
        "host_subagents": [{"name": "reviewer", "description": "Reviews", "requires_approval": false}],
    });
    for (key, value) in parent_extra.as_object().unwrap() {
        request[key] = value.clone();
    }
    let outcome = parent.run(&request);
    let child = child_envelope.lock().clone();
    (outcome, child)
}

#[test]
fn a_host_subagent_run_counts_in_the_delegating_runs_totals() {
    let (outcome, child) = delegate_once(json!({}), 7);
    let result = outcome.unwrap();
    assert_eq!(child["ok"], true, "{child}");
    assert_eq!(child["data"]["prompt_tokens"], 7, "{child}");
    assert_eq!(result["content"], "parent done");
    // Its own two calls and the child's.
    assert_eq!(result["prompt_tokens"], 27, "{result}");
    assert_eq!(result["total_tokens"], 27, "{result}");
}

#[test]
fn the_delegating_runs_budget_bounds_a_host_subagent_run() {
    let (outcome, child) = delegate_once(
        json!({"max_total_tokens": 15, "on_budget_exceeded": "raise"}),
        7,
    );
    // 10 (parent) + 7 (child) is over the parent's 15: the child stops as the parent would.
    assert_eq!(child["ok"], false, "{child}");
    assert_eq!(child["code"], "budget_exceeded", "{child}");
    assert_eq!(child["details"]["total_tokens"], 17, "{child}");
    let error = outcome.unwrap_err();
    assert_eq!(
        super::agent_run_error_envelope(error)["code"],
        "budget_exceeded"
    );
}

#[test]
fn an_unknown_usage_scope_runs_the_nested_run_on_its_own() {
    let alone = Harness::model(vec![reply("alone", 4)]);
    let result = alone
        .run(&json!({"name": "solo", "user_prompt": "x",
                      "delegation": {"depth": 1, "chain": ["lead"], "usage_scope": "us_gone"}}))
        .unwrap();
    assert_eq!(result["prompt_tokens"], 4, "{result}");
}

type FleetHandler = Box<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// Fleet host: the `worker` handler runs nested runs with the job's `delegation`.
struct FleetHost {
    handler: FleetHandler,
}

impl HostCall for FleetHost {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "worker" => (self.handler)(args),
            _ => Ok(Value::Bool(true)),
        }
    }
}

#[test]
fn a_fleet_jobs_usage_is_reported_and_counts_in_the_launching_run_while_it_lasts() {
    let (first_done_tx, first_done_rx) = mpsc::channel::<()>();
    let (parent_returned_tx, parent_returned_rx) = mpsc::channel::<()>();
    let parent_returned_rx = Mutex::new(parent_returned_rx);
    let host = Arc::new(FleetHost {
        handler: Box::new(move |args| {
            let delegation = args["delegation"].clone();
            assert!(
                delegation["usage_scope"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("us_")),
                "{args}"
            );
            let first = Harness::model(vec![reply("first", 7)]);
            first
                .run(&json!({"name": "worker", "user_prompt": args["prompt"], "delegation": delegation}))
                .unwrap();
            first_done_tx.send(()).unwrap();
            parent_returned_rx
                .lock()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            let second = Harness::model(vec![reply("second", 5)]);
            second
                .run(&json!({"name": "worker", "user_prompt": args["prompt"], "delegation": delegation}))
                .unwrap();
            Ok(json!("job done"))
        }),
    });
    let reg = global_registry();
    let opened = open_fleet(
        reg,
        &json!({"subagents": ["worker"]}),
        host,
        Box::new(|| {}),
    )
    .unwrap();
    let handle = opened["handle"].as_str().unwrap().to_string();
    let tools = super::async_fleet::dispatch(
        "async_fleet.tool_definitions",
        &json!({"handle": handle}),
        reg,
    )
    .unwrap()
    .unwrap();
    let launch = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "launch_subagent")
        .unwrap()
        .clone();

    let first_done_rx = Mutex::new(first_done_rx);
    let mut parent = Harness::model(vec![
        tool_call(
            "launch_subagent",
            json!({"subagent_name": "worker", "prompt": "work"}),
            10,
        ),
        reply("parent done", 10),
    ]);
    // The parent answers only after the job's first nested run has finished.
    parent.before_call = Box::new(move |call| {
        if call == 1 {
            first_done_rx
                .lock()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
    });
    let result = parent
        .run(&json!({"user_prompt": "Start the work", "tools": [launch]}))
        .unwrap();
    parent_returned_tx.send(()).unwrap();
    // Its own two calls and the job's first run; not the job's second run.
    assert_eq!(result["prompt_tokens"], 27, "{result}");

    let drained = super::async_fleet::dispatch(
        "async_fleet.drain",
        &json!({"handle": handle, "timeout_seconds": 30}),
        reg,
    )
    .unwrap()
    .unwrap();
    assert_eq!(drained["idle"], true, "{drained}");
    let jobs = super::async_fleet::dispatch("async_fleet.list", &json!({"handle": handle}), reg)
        .unwrap()
        .unwrap();
    let job = &jobs["jobs"][0];
    assert_eq!(job["status"], "completed", "{job}");
    assert_eq!(job["usage"]["total"]["prompt_tokens"], 12, "{job}");
    assert_eq!(job["usage"]["total"]["total_tokens"], 12, "{job}");
    assert_eq!(
        job["usage"]["in_launching_run"]["prompt_tokens"], 7,
        "{job}"
    );
    let got = super::async_fleet::dispatch(
        "async_fleet.get",
        &json!({"handle": handle, "job_id": job["job_id"]}),
        reg,
    )
    .unwrap()
    .unwrap();
    assert_eq!(got["job"]["usage"], job["usage"]);
    super::async_fleet::close_fleet(reg, &handle);
}

/// A loopback model server for session turns: the n-th request gets the n-th reply, after `gate(n)`
/// returns.
struct Loopback {
    url: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Loopback {
    fn new(replies: Vec<String>, gate: impl Fn(usize) + Send + Sync + 'static) -> Self {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let replies = Arc::new(replies);
        let gate = Arc::new(gate);
        let count = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let (replies, gate, count) = (replies.clone(), gate.clone(), count.clone());
                std::thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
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
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    gate(n);
                    let _ = stream.write_all(replies[n.min(replies.len() - 1)].as_bytes());
                });
            }
        });
        Self { url, stop }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn op(name: &str, payload: Value) -> Value {
    let out: Value =
        serde_json::from_str(&super::ish_invoke_json(name, &payload.to_string())).unwrap();
    assert_eq!(out["ok"], true, "{name}: {out}");
    out["data"].clone()
}

/// One session turn that launches a fleet job (5 tokens), waits for the job's nested run (7 tokens,
/// started with the job's forwarded `delegation`), then answers (5 tokens). Returns the turn's
/// result and the nested run's envelope.
fn session_turn_with_a_fleet_job(budget: Option<u64>) -> (Value, Value) {
    use super::sse_fixtures::{chat_reply, chat_tool_call_reply};
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let done_rx = Mutex::new(done_rx);
    let nested = Arc::new(Mutex::new(Value::Null));
    let seen = nested.clone();
    let host = Arc::new(FleetHost {
        handler: Box::new(move |args| {
            let child = Harness::model(vec![reply("job run", 7)]);
            let outcome = child.run(
                &json!({"name": "worker", "user_prompt": args["prompt"], "delegation": args["delegation"]}),
            );
            *seen.lock() = match &outcome {
                Ok(result) => json!({"ok": true, "data": result}),
                Err(error) => super::agent_run_error_envelope(error.clone()),
            };
            done_tx.send(()).unwrap();
            Ok(json!("job done"))
        }),
    });
    let reg = global_registry();
    let opened = open_fleet(
        reg,
        &json!({"subagents": ["worker"]}),
        host,
        Box::new(|| {}),
    )
    .unwrap();
    let fleet = opened["handle"].as_str().unwrap().to_string();
    let tools = op("async_fleet.tool_definitions", json!({"handle": fleet}));
    let launch = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "launch_subagent")
        .unwrap()
        .clone();
    let model = Loopback::new(
        vec![
            chat_tool_call_reply(
                "launch_subagent",
                &json!({"subagent_name": "worker", "prompt": "work"}),
            ),
            chat_reply("turn done", 3, 2),
        ],
        move |n| {
            if n == 1 {
                done_rx
                    .lock()
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
            }
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let persistence = op(
        "persistence.create",
        json!({"path": dir.path().join("sessions.db").to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let mut agent = json!({
        "name": "session-turn",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
        "persistence_handle": persistence,
        "tools": [launch],
    });
    if let Some(budget) = budget {
        agent["max_total_tokens"] = json!(budget);
        agent["on_budget_exceeded"] = json!("raise");
    }
    let session = op("session.start", json!({"agent": agent}))["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let turn = op(
        "session.prompt",
        json!({"handle": session, "text": "start the work"}),
    );
    let stream = turn["stream"].as_str().unwrap().to_string();
    while !op(
        "agent.stream.advance",
        crate::ffi::stream::behind(stream.clone()),
    )["event"]
        .is_null()
    {}
    let result: Value = serde_json::from_str(&super::ish_invoke_json(
        "agent.stream.result",
        &json!({"stream": stream}).to_string(),
    ))
    .unwrap();
    super::async_fleet::close_fleet(reg, &fleet);
    op("handle.close", json!({"handle": session}));
    op("handle.close", json!({"handle": persistence}));
    let nested = nested.lock().clone();
    (result, nested)
}

#[test]
fn a_fleet_job_launched_by_a_session_turn_counts_in_the_turns_usage() {
    let (result, nested) = session_turn_with_a_fleet_job(None);
    assert_eq!(nested["ok"], true, "{nested}");
    assert_eq!(result["ok"], true, "{result}");
    // The turn's two calls (3 + 3) and the job's run (7).
    assert_eq!(result["data"]["prompt_tokens"], 13, "{result}");
}

#[test]
fn the_session_turns_budget_bounds_a_fleet_job_it_launched() {
    // 5 (the turn's first call) + 7 (the job's run) is over the turn's 8.
    let (result, nested) = session_turn_with_a_fleet_job(Some(8));
    assert_eq!(nested["code"], "budget_exceeded", "{nested}");
    assert_eq!(nested["details"]["total_tokens"], 12, "{nested}");
    assert_eq!(result["ok"], false, "{result}");
}

#[test]
fn a_session_turn_started_with_a_forwarded_delegation_counts_in_the_delegating_run() {
    use super::sse_fixtures::chat_reply;
    // The host subagent's handler runs one session turn with the delegation it received.
    let parent = Harness::new(
        vec![
            tool_call(
                "task",
                json!({"subagent_name": "reviewer", "prompt": "Review"}),
                10,
            ),
            reply("parent done", 10),
        ],
        Box::new(move |_, arguments| {
            let model = Loopback::new(vec![chat_reply("session answer", 4, 2)], |_| {});
            let dir = tempfile::tempdir().unwrap();
            let persistence = op(
                "persistence.create",
                json!({"path": dir.path().join("sessions.db").to_str().unwrap()}),
            )["handle"]
                .as_str()
                .unwrap()
                .to_string();
            let agent = json!({
                "name": "reviewer",
                "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
                "persistence_handle": persistence,
                "delegation": arguments["delegation"],
            });
            let session = op("session.start", json!({"agent": agent}))["handle"]
                .as_str()
                .unwrap()
                .to_string();
            let turn = op(
                "session.prompt",
                json!({"handle": session, "text": "review"}),
            );
            let stream = turn["stream"].as_str().unwrap().to_string();
            while !op(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.clone()),
            )["event"]
                .is_null()
            {}
            let result = op("agent.stream.result", json!({"stream": stream}));
            op("handle.close", json!({"handle": session}));
            op("handle.close", json!({"handle": persistence}));
            (0, result["content"].as_str().unwrap_or("").to_string())
        }),
    );
    let result = parent
        .run(&json!({
            "user_prompt": "Review the API",
            "host_subagents": [{"name": "reviewer", "description": "Reviews", "requires_approval": false}],
        }))
        .unwrap();
    // Its own two calls and the session turn's.
    assert_eq!(result["prompt_tokens"], 24, "{result}");
}

/// A fleet with the one subagent `worker`, and its `launch_subagent` tool descriptor.
fn open_worker_fleet(handler: FleetHandler) -> (String, Value) {
    let reg = global_registry();
    let opened = open_fleet(
        reg,
        &json!({"subagents": ["worker"]}),
        Arc::new(FleetHost { handler }),
        Box::new(|| {}),
    )
    .unwrap();
    let handle = opened["handle"].as_str().unwrap().to_string();
    let tools = super::async_fleet::dispatch(
        "async_fleet.tool_definitions",
        &json!({"handle": handle}),
        reg,
    )
    .unwrap()
    .unwrap();
    let launch = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "launch_subagent")
        .unwrap()
        .clone();
    (handle, launch)
}

fn launch_worker_replies() -> Vec<Value> {
    vec![
        tool_call(
            "launch_subagent",
            json!({"subagent_name": "worker", "prompt": "work"}),
            1,
        ),
        reply("lead done", 1),
    ]
}

#[test]
fn a_fleet_job_launched_by_a_run_is_that_runs_child() {
    let (seen_tx, seen_rx) = mpsc::channel::<(Value, Value)>();
    let (handle, launch) = open_worker_fleet(Box::new(move |args| {
        let mut delegation = args["delegation"].clone();
        let nested = Harness::model(vec![reply("nested", 1)]);
        let error = nested
            .run(&json!({"name": "worker", "user_prompt": "x", "delegation": delegation}))
            .unwrap_err();
        delegation.as_object_mut().unwrap().remove("usage_scope");
        seen_tx
            .send((delegation, super::agent_run_error_envelope(error)))
            .unwrap();
        Ok(json!("job done"))
    }));
    Harness::model(launch_worker_replies())
        .run(&json!({"name": "lead", "user_prompt": "go", "tools": [launch], "max_depth": 1}))
        .unwrap();
    let (delegation, refused) = seen_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(
        delegation,
        json!({"depth": 1, "max_depth": 1, "chain": ["lead"]})
    );
    // The job's own run is held to the launching run's limit.
    assert_eq!(refused["code"], "subagent_depth_exceeded", "{refused}");
    assert_eq!(refused["details"]["chain"], json!(["lead", "worker"]));
    super::async_fleet::close_fleet(global_registry(), &handle);
}

#[test]
fn a_run_cannot_launch_a_fleet_job_of_an_agent_already_in_its_chain() {
    let (handle, launch) = open_worker_fleet(Box::new(|_| Ok(json!("must not run"))));
    let error = Harness::model(launch_worker_replies())
        .run(
            &json!({"name": "worker", "user_prompt": "go", "tools": [launch],
                      "delegation": {"depth": 1, "max_depth": 5, "chain": ["lead"]}}),
        )
        .unwrap_err();
    let envelope = super::agent_run_error_envelope(error);
    assert_eq!(envelope["code"], "subagent_cycle", "{envelope}");
    assert_eq!(
        envelope["error"],
        "Circular subagent delegation detected: lead -> worker"
    );
    assert_eq!(envelope["details"]["target_agent"], "worker", "{envelope}");
    // No job was created.
    let jobs = super::async_fleet::dispatch(
        "async_fleet.list",
        &json!({"handle": handle}),
        global_registry(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(jobs["jobs"], json!([]));
    super::async_fleet::close_fleet(global_registry(), &handle);
}

#[test]
fn a_run_resumed_with_the_pauses_spent_is_held_to_the_original_budget() {
    let request = |extra: Value| {
        let mut request = json!({
            "tools": [{"name": "delete", "description": "deletes", "requires_approval": true,
                       "parameters": {"type": "object", "properties": {}}}],
            "on_budget_exceeded": "raise",
        });
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        request
    };
    let error = Harness::model(vec![tool_call("delete", json!({}), 40)])
        .run(&request(
            json!({"user_prompt": "go", "max_total_tokens": 50, "max_turns": 6}),
        ))
        .unwrap_err();
    let paused = super::agent_run_error_envelope(error);
    assert_eq!(paused["code"], "approval_required", "{paused}");
    let details = &paused["details"];
    assert_eq!(details["spent"]["turns"], 1, "{details}");
    assert_eq!(details["spent"]["prompt_tokens"], 40);
    assert_eq!(details["spent"]["max_turns"], 6);
    assert_eq!(details["spent"]["max_total_tokens"], 50);

    let mut history = details["history"].clone();
    history.as_array_mut().unwrap().push(json!({
        "role": "tool", "name": "delete", "tool_call_id": details["action"]["id"],
        "content": [{"type": "text", "text": "deleted"}],
    }));
    let resume = |spent: Value| {
        Harness::model(vec![tool_call("delete", json!({}), 11)]).run(&request(json!({
            "history": history, "spent": spent, "max_total_tokens": 1_000,
            "approved_actions": [details["action"]],
        })))
    };
    let over = super::agent_run_error_envelope(resume(details["spent"].clone()).unwrap_err());
    assert_eq!(over["code"], "budget_exceeded", "{over}");
    assert_eq!(over["details"]["total_tokens"], 51, "{over}");

    let mut broken = details["spent"].clone();
    broken["cost_usd"] = json!(-1.0);
    for spent in [broken, json!({"turns": 1})] {
        let refused = super::agent_run_error_envelope(resume(spent).unwrap_err());
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("spent"));
    }
}

/// The schema's null `content` of an assistant message that only calls tools is an empty list.
#[test]
fn a_history_may_have_null_content_only_on_an_assistant_message_that_calls_tools() {
    let history = |role: &str, calls: Value| {
        json!([
            {"role": "user", "content": [{"type": "text", "text": "read it"}]},
            {"role": role, "content": null, "tool_calls": calls},
            {"role": "tool", "name": "read", "tool_call_id": "c1",
             "content": [{"type": "text", "text": "the file"}]},
        ])
    };
    let calls = json!([{"id": "c1", "name": "read", "arguments": {}}]);
    let run = |history: Value| {
        Harness::model(vec![reply("done", 1)])
            .run(&json!({"user_prompt": "go", "history": history}))
    };
    let result = run(history("assistant", calls.clone())).unwrap();
    assert_eq!(result["content"], "done");
    let messages = result["history"].as_array().unwrap();
    assert!(messages
        .iter()
        .any(|message| message["tool_calls"] == calls && message["content"] == json!([])));

    // Content that is left out is null content: an SDK may drop a null member.
    let without_content = |role: &str, calls: Value| {
        let mut messages = history(role, calls);
        messages[1].as_object_mut().unwrap().remove("content");
        messages
    };
    let result = run(without_content("assistant", calls.clone())).unwrap();
    assert_eq!(result["content"], "done");

    for broken in [
        without_content("user", Value::Null),
        without_content("assistant", Value::Null),
        history("user", Value::Null),
        history("assistant", Value::Null),
        history("assistant", json!([])),
    ] {
        let refused = super::agent_run_error_envelope(run(broken).unwrap_err());
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("null content"));
    }
}

/// The same rule for a run that is streamed (`agent.stream.*`).
#[test]
fn a_streamed_runs_history_follows_the_same_null_content_rule() {
    fn invoke(operation: &str, args: Value) -> Value {
        serde_json::from_str(&super::ish_invoke_json(operation, &args.to_string())).unwrap()
    }
    fn streamed(role: &str) -> Value {
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"].clone();
        let request = json!({
            "user_prompt": "go", "stream_handle": stream,
            "history": [
                {"role": "user", "content": [{"type": "text", "text": "read it"}]},
                {"role": role, "content": null,
                 "tool_calls": [{"id": "c1", "name": "read", "arguments": {}}]},
                {"role": "tool", "name": "read", "tool_call_id": "c1",
                 "content": [{"type": "text", "text": "the file"}]},
            ],
        });
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let harness = Harness::model(vec![reply("done", 1)]);
            let payload = CString::new(request.to_string()).unwrap();
            let text = unsafe {
                let response = super::c_api::ish_ffi_agent_run_callbacks_v3(
                    payload.as_ptr(),
                    None,
                    None,
                    None,
                    Some(tool_callback),
                    Some(release_text),
                    None,
                    None,
                    Some(model_callback),
                    Some(release_text),
                    &harness as *const Harness as *mut c_void,
                );
                let text = CStr::from_ptr(response).to_string_lossy().into_owned();
                super::c_api::ish_ffi_free(response);
                text
            };
            let _ = done_tx.send(serde_json::from_str(&text).unwrap());
        });
        let reader = stream.clone();
        std::thread::spawn(move || loop {
            let page = invoke(
                "agent.stream.advance",
                crate::ffi::stream::behind(reader.clone()),
            );
            if page["ok"] != true || page["data"]["event"].is_null() {
                break;
            }
        });
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the streamed run ends");
        invoke("handle.close", json!({"handle": stream}));
        outcome
    }

    let accepted = streamed("assistant");
    assert_eq!(accepted["ok"], true, "{accepted}");
    let refused = streamed("user");
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("null content"));
}
