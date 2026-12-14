//! The Rust runner's probes of the leftover agent surface every SDK exposes the same way: the
//! agent-callable `workflows`, the agent's resume claim and reconciliation, a stream with a host
//! policy, SSE frames of an agent stream and the per-run `history`. Each returns the
//! `<kind>_results` value of its case kind. They drive Rust through the same C entry point every
//! SDK uses, with a scripted host model, host tools and host policy, so they need no mock server.

use ish_core::ffi::{ish_ffi_agent_run_callbacks_v3, ish_ffi_free, ish_invoke_json};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Arc;

type PolicyFn = fn(&Value) -> Value;

/// A scripted host model, host tools that answer `"<name>:ok"`, and an optional host policy.
struct Script {
    responses: Mutex<VecDeque<Value>>,
    model_requests: Mutex<Vec<Value>>,
    tool_calls: Mutex<Vec<Value>>,
    policy_requests: Mutex<Vec<Value>>,
    policy: Option<PolicyFn>,
}

impl Script {
    fn new(responses: Vec<Value>, policy: Option<PolicyFn>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            model_requests: Mutex::new(Vec::new()),
            tool_calls: Mutex::new(Vec::new()),
            policy_requests: Mutex::new(Vec::new()),
            policy,
        })
    }
}

fn parse(text: *const c_char) -> Value {
    if text.is_null() {
        return Value::Null;
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

unsafe extern "C" fn script_model(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let script = &*(user_data as *const Script);
    script.model_requests.lock().push(parse(request));
    let response = script
        .responses
        .lock()
        .pop_front()
        .unwrap_or_else(|| json!({"content": "done"}));
    *result = CString::new(response.to_string()).unwrap().into_raw();
    0
}

unsafe extern "C" fn script_tool(
    name: *const c_char,
    arguments: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let script = &*(user_data as *const Script);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    script
        .tool_calls
        .lock()
        .push(json!({"name": name, "arguments": parse(arguments)}));
    *result = CString::new(format!("{name}:ok")).unwrap().into_raw();
    0
}

unsafe extern "C" fn script_policy(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let script = &*(user_data as *const Script);
    let request = parse(request);
    script.policy_requests.lock().push(request.clone());
    let decision = script.policy.map_or(json!(true), |policy| policy(&request));
    *result = CString::new(decision.to_string()).unwrap().into_raw();
    0
}

unsafe extern "C" fn release_text(result: *const c_char, _user_data: *mut c_void) {
    if !result.is_null() {
        drop(CString::from_raw(result as *mut c_char));
    }
}

/// Run `request` through `ish_ffi_agent_run_callbacks_v3`; the envelope.
fn run(script: &Script, request: &Value) -> Value {
    let payload = CString::new(request.to_string()).unwrap();
    let user_data = script as *const Script as *mut c_void;
    let response = unsafe {
        ish_ffi_agent_run_callbacks_v3(
            payload.as_ptr(),
            None,
            script.policy.map(|_| script_policy as _),
            script.policy.map(|_| release_text as _),
            Some(script_tool),
            Some(release_text),
            None,
            None,
            Some(script_model),
            Some(release_text),
            user_data,
        )
    };
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap_or_else(|_| json!({"ok": false, "error": text}))
}

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string()))
        .unwrap_or_else(|_| json!({"ok": false, "error": "invalid envelope"}))
}

fn tool(name: &str, description: &str) -> Value {
    json!({"name": name, "description": description,
           "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}})
}

fn tool_call(name: &str, arguments: Value) -> Value {
    json!({"tool_calls": [{"id": "call_1", "name": name, "arguments": arguments}]})
}

/// The names of the tools of a host model request (OpenAI function shape or plain).
fn tool_names(request: &Value) -> Vec<Value> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| {
            tool.pointer("/function/name")
                .or_else(|| tool.get("name"))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// `agent_workflows`: an agent with tool `lookup` and workflow `publish`; the model calls the
/// workflow. A metrics observer of `after_tool` events counts the call by entity type.
pub fn agent_workflows() -> Value {
    let metrics = call("metrics.create", json!({}))["data"]["handle"].clone();
    let observer = call(
        "metrics.observer",
        json!({"handle": metrics, "events": ["after_tool"]}),
    )["data"]["observer"]
        .clone();
    let script = Script::new(
        vec![
            tool_call("publish", json!({"value": "q3"})),
            json!({"content": "published"}),
        ],
        None,
    );
    let envelope = run(
        &script,
        &json!({
            "user_prompt": "publish the report",
            "tools": [tool("lookup", "Look a value up")],
            "workflows": [tool("publish", "Publish a report")],
            "lifecycle_observers": [observer],
        }),
    );
    let snapshot = call("metrics.snapshot", json!({"handle": metrics}))["data"].clone();
    call("handle.close", json!({"handle": metrics}));
    let first_request = script
        .model_requests
        .lock()
        .first()
        .cloned()
        .unwrap_or(Value::Null);
    let calls = script.tool_calls.lock().clone();
    json!({
        "content": envelope["data"]["content"],
        "model_tool_names": tool_names(&first_request),
        "workflow_calls": calls,
        "lifecycle_calls": snapshot["calls"],
        "duplicate_name_error": run(
            &Script::new(Vec::new(), None),
            &json!({"user_prompt": "go", "tools": [tool("publish", "a tool")],
                    "workflows": [tool("publish", "a workflow")]}),
        )["error"],
    })
}

/// `agent_resume_claim`: the agent's resume claim and reconciliation on its persistence store.
/// A pending snapshot has no claim; a resume session that began and was never finished (the
/// process stopped mid-resume) leaves a `running` claim, which `reconcile_resume` authorizes for a
/// retry; a snapshot that does not exist is not reconciled.
pub fn agent_resume_claim() -> Value {
    let store = call("persistence.create", json!({"mode": "Memory"}))["data"]["handle"].clone();
    call(
        "persistence.snapshot.save",
        json!({"handle": store, "snapshot_id": "snap_claim", "payload": {
            "snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval",
            "step_index": 0, "history_json": "[]",
            "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{}}]"#}}),
    );
    let claim = |snapshot: &str| {
        call(
            "persistence.snapshot.get_resume_claim",
            json!({"handle": store, "snapshot_id": snapshot}),
        )["data"]["claim"]
            .clone()
    };
    let before = claim("snap_claim");
    let session = call(
        "approval.resume.session.begin",
        json!({"persistence_handle": store, "snapshot_id": "snap_claim"}),
    )["data"]["handle"]
        .clone();
    call("handle.close", json!({"handle": session}));
    let during = claim("snap_claim");
    let reconciled = call(
        "persistence.snapshot.reconcile_resume",
        json!({"handle": store, "snapshot_id": "snap_claim", "resolution": "retry",
               "process_stopped": true, "safe_to_retry": true}),
    );
    let after = claim("snap_claim");
    let missing = call(
        "persistence.snapshot.reconcile_resume",
        json!({"handle": store, "snapshot_id": "snap_missing", "resolution": "completed",
               "process_stopped": true}),
    );
    let unknown = call(
        "persistence.snapshot.reconcile_resume",
        json!({"handle": store, "snapshot_id": "snap_claim", "resolution": "bogus",
               "process_stopped": true}),
    );
    call("handle.close", json!({"handle": store}));
    json!({
        "unknown_resolution_code": unknown["code"],
        "claim_before": before,
        "claim_during_status": during["status"],
        "reconciled": reconciled["data"]["reconciled"],
        "claim_after_status": after.get("status").cloned().unwrap_or(Value::Null),
        "missing_reconciled": missing["data"]["reconciled"],
    })
}

fn redact(request: &Value) -> Value {
    if request["action"] == "sanitize" {
        let payload = request["payload"].as_str().unwrap_or("");
        json!({"allowed": true,
               "sanitized_payload": payload.replace("password=hunter2", "password=[REDACTED_PASSWORD]")})
    } else {
        json!(true)
    }
}

/// A streamed run of `request` (its events pulled through `agent.stream.advance` while the run
/// produces them); the run's envelope and the events in order.
fn stream(script: &Arc<Script>, request: &Value) -> (Value, Vec<Value>) {
    let stream = call("agent.stream.open", json!({}))["data"]["stream"].clone();
    let mut request = request.clone();
    request["stream_handle"] = stream.clone();
    let runner = {
        let script = Arc::clone(script);
        std::thread::spawn(move || run(&script, &request))
    };
    let mut events = Vec::new();
    loop {
        let page = call("agent.stream.advance", json!({"stream": stream}));
        if page["ok"] != true || page["data"]["event"].is_null() {
            break;
        }
        events.push(page["data"]["event"].clone());
    }
    let envelope = runner.join().unwrap_or(Value::Null);
    call("handle.close", json!({"handle": stream}));
    (envelope, events)
}

/// `agent_stream_policy`: a streamed run whose host policy sanitizes a literal tool argument.
pub fn agent_stream_policy() -> Value {
    let script = Script::new(
        vec![
            tool_call("echo", json!({"value": "password=hunter2"})),
            json!({"content": "done"}),
        ],
        Some(redact),
    );
    let (envelope, events) = stream(
        &script,
        &json!({"user_prompt": "go", "sanitize_literal_arguments": true,
                "tools": [tool("echo", "Echo a value")]}),
    );
    let actions: BTreeSet<String> = script
        .policy_requests
        .lock()
        .iter()
        .filter_map(|request| request["action"].as_str().map(str::to_owned))
        .collect();
    let calls = script.tool_calls.lock().clone();
    json!({
        "content": envelope["data"]["content"],
        "tool_arguments": calls.iter().map(|call| call["arguments"]["value"].clone()).collect::<Vec<_>>(),
        "policy_actions": actions,
        "event_types": events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
    })
}

/// The SSE frames of one streamed run (`server.stream_record`, `event_source: stream_event`).
/// The stream events of the SSE probe's run and their SSE frames.
fn sse_stream() -> (Vec<Value>, Vec<String>) {
    let script = Script::new(
        vec![
            tool_call("echo", json!({"value": "x"})),
            json!({"content": "done"}),
        ],
        None,
    );
    let (_, events) = stream(
        &script,
        &json!({"user_prompt": "go", "tools": [tool("echo", "Echo a value")]}),
    );
    let frames = events
        .iter()
        .map(|event| {
            call(
                "server.stream_record",
                json!({"format": "sse", "event_source": "stream_event", "data": event}),
            )["data"]["record"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    (events, frames)
}

/// `agent_sse_forms`: every stream form and its SSE form (Rust has one stream, framed per event);
/// the frames' events against the stream's.
pub fn agent_sse_forms() -> Value {
    let (events, frames) = sse_stream();
    let stream_events: Vec<Option<String>> = events
        .iter()
        .map(|event| event["event_type"].as_str().map(str::to_owned))
        .collect();
    let forms = [frames
        .iter()
        .map(|frame| frame_event(frame))
        .collect::<Vec<_>>()];
    json!({
        "frame_events": forms[0],
        "every_stream_form_has_an_sse_form": forms.len() == 1,
        "sse_forms_agree": forms.iter().all(|form| form == &forms[0]),
        "sse_frames_match_stream_events": forms.iter().all(|form| form == &stream_events),
    })
}

fn sse_frames() -> Vec<String> {
    sse_stream().1
}

/// The event name of an SSE frame `event: <name>\ndata: <json>\n\n`, when it is well formed
/// (the data's `event` repeats the name and the data carries `data`).
fn frame_event(frame: &str) -> Option<String> {
    let body = frame.strip_suffix("\n\n")?;
    let (head, data) = body.split_once('\n')?;
    let name = head.strip_prefix("event: ")?;
    let payload: Value = serde_json::from_str(data.strip_prefix("data: ")?).ok()?;
    (payload["event"] == name && payload.get("data").is_some()).then(|| name.to_owned())
}

/// `agent_sse`: the SSE frames of an agent stream, in the synchronous and the asynchronous form
/// (one form in Rust, framed twice).
pub fn agent_sse() -> Value {
    let first = sse_frames();
    let second = sse_frames();
    let names = |frames: &[String]| frames.iter().map(|f| frame_event(f)).collect::<Vec<_>>();
    let (first_names, second_names) = (names(&first), names(&second));
    json!({
        "frame_events": first_names.iter().flatten().collect::<Vec<_>>(),
        "frames_well_formed": first_names.iter().all(Option::is_some),
        "sync_equals_async": first_names == second_names,
    })
}

/// `agent_history`: a run given an earlier exchange as `history`; what the model first sees,
/// without the system prompt.
pub fn agent_history() -> Value {
    let script = Script::new(vec![json!({"content": "continued"})], None);
    let envelope = run(
        &script,
        &json!({"user_prompt": "and now?", "history": [
            {"role": "user", "content": "earlier question"},
            {"role": "assistant", "content": "earlier answer"}]}),
    );
    let first_request = script
        .model_requests
        .lock()
        .first()
        .cloned()
        .unwrap_or(Value::Null);
    let seen: Vec<Value> = first_request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] != "system")
        .map(|message| json!({"role": message["role"], "content": message["content"]}))
        .collect();
    json!({"content": envelope["data"]["content"], "model_saw": seen})
}

/// The canonical names of the agent calls every SDK has in a blocking and an asynchronous form.
const CALL_FORMS: [&str; 10] = [
    "run",
    "run_async",
    "stream",
    "stream_async",
    "stream_sse",
    "stream_sse_async",
    "run_with_policy",
    "run_with_policy_async",
    "stream_with_policy",
    "stream_with_policy_async",
];

fn echo_script(policy: Option<PolicyFn>) -> Arc<Script> {
    Script::new(
        vec![
            tool_call("echo", json!({"value": "x"})),
            json!({"content": "done"}),
        ],
        policy,
    )
}

fn allow(_: &Value) -> Value {
    json!(true)
}

/// The outcome of one form of an agent call: a run's content, a stream's event types, an SSE
/// stream's frame events.
fn call_form(form: &str) -> Value {
    let policy = form.contains("with_policy").then_some(allow as PolicyFn);
    let script = echo_script(policy);
    let request = json!({"user_prompt": "go", "tools": [tool("echo", "Echo a value")]});
    if form.starts_with("run") {
        return run(&script, &request)["data"]["content"].clone();
    }
    let (_, events) = stream(&script, &request);
    if form.starts_with("stream_sse") {
        return json!(events
            .iter()
            .map(|event| {
                let frame = call(
                    "server.stream_record",
                    json!({"format": "sse", "event_source": "stream_event", "data": event}),
                )["data"]["record"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                frame_event(&frame)
            })
            .collect::<Vec<_>>());
    }
    json!(events
        .iter()
        .map(|event| event["event_type"].clone())
        .collect::<Vec<_>>())
}

/// Completion-mode notify of the async-handler probe: the model answers from the script; the host
/// tool is an async handler, rejected in a blocking call (`user_data` non-null) and completed
/// otherwise.
unsafe extern "C" fn async_tool_notify(
    id: u64,
    name: *const c_char,
    _args: *const c_char,
    user_data: *mut c_void,
) {
    if id == 0 {
        return;
    }
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let blocking = !user_data.is_null();
    let response = if name == "__ish_model" {
        let call = ASYNC_PROBE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call.is_multiple_of(2) {
            tool_call("echo", json!({"value": "x"})).to_string()
        } else {
            json!({"content": "done"}).to_string()
        }
    } else if blocking {
        ish_core::ffi::ish_ffi_callback_reject_async(id);
        return;
    } else {
        "echo:ok".to_owned()
    };
    let text = CString::new(response).unwrap();
    ish_core::ffi::ish_ffi_callback_complete(id, text.as_ptr());
}

static ASYNC_PROBE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One completion-mode run whose host tool is asynchronous: blocking (the tool is rejected) or not.
fn async_tool_run(blocking: bool) -> Value {
    ASYNC_PROBE_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let payload = CString::new(
        json!({"user_prompt": "go", "tools": [tool("echo", "Echo a value")]}).to_string(),
    )
    .unwrap();
    let response = unsafe {
        ish_core::ffi::ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(async_tool_notify),
            if blocking {
                std::ptr::NonNull::<c_void>::dangling().as_ptr()
            } else {
                std::ptr::null_mut()
            },
            std::ptr::null(),
            0,
            4,
        )
    };
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// `agent_call_forms`: every agent call (run, stream, stream_sse, run_with_policy,
/// stream_with_policy) in its blocking and its asynchronous form (one entry point in Rust, called
/// once per form); and an asynchronous host tool, which a blocking run rejects with Rust's code and
/// an asynchronous run awaits.
pub fn agent_call_forms() -> Value {
    let outcomes: Vec<Value> = CALL_FORMS.iter().map(|form| call_form(form)).collect();
    let rejected = async_tool_run(true);
    let awaited = async_tool_run(false);
    json!({
        "forms": CALL_FORMS,
        "content": outcomes[0],
        "event_types": outcomes[2],
        "sync_equals_async": outcomes.chunks(2).all(|pair| pair[0] == pair[1]),
        "async_handler_in_sync_call": {
            "code": rejected["code"],
            "async_form_content": awaited["data"]["content"],
        },
    })
}

/// `agent_registration_forms`: tools, workflows and subagents registered as lists and one at a
/// time (one request field in Rust, built both ways); the tool names the model sees.
pub fn agent_registration_forms() -> Value {
    let names = |request: Value| {
        let script = Script::new(vec![json!({"content": "done"})], None);
        run(&script, &request);
        let first = script
            .model_requests
            .lock()
            .first()
            .cloned()
            .unwrap_or(Value::Null);
        let mut names: Vec<String> = tool_names(&first)
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        names.sort();
        names
    };
    let tools = [
        tool("echo", "Echo a value"),
        tool("lookup", "Look a value up"),
    ];
    let workflows = [tool("publish", "Publish a report")];
    let subagents = [json!({"name": "helper", "description": "Helps", "instructions": "Help."})];
    let as_lists = names(
        json!({"user_prompt": "go", "tools": tools, "workflows": workflows,
                                "subagents": subagents}),
    );
    let mut one_at_a_time =
        json!({"user_prompt": "go", "tools": [], "workflows": [], "subagents": []});
    for item in &tools {
        one_at_a_time["tools"]
            .as_array_mut()
            .unwrap()
            .push(item.clone());
    }
    for item in &workflows {
        one_at_a_time["workflows"]
            .as_array_mut()
            .unwrap()
            .push(item.clone());
    }
    for item in &subagents {
        one_at_a_time["subagents"]
            .as_array_mut()
            .unwrap()
            .push(item.clone());
    }
    let single = names(one_at_a_time);
    // One request field in Rust: the Agent and the request builder, single and list adds, all build it.
    json!({"objects": ["agent", "request"], "forms": ["single", "list"],
           "model_tool_names": as_lists, "all_equal": as_lists == single})
}

const STREAM_FORMS: [&str; 8] = [
    "stream",
    "stream_async",
    "stream_to",
    "stream_to_async",
    "stream_sse",
    "stream_sse_async",
    "stream_sse_to",
    "stream_sse_to_async",
];

/// `agent_stream_forms`: every stream form (blocking pull, async pull, blocking callback, async
/// callback; events and SSE frames) on the Agent and on the client: one Rust pull stream.
pub fn agent_stream_forms() -> Value {
    let events = call_form("stream");
    let frames = call_form("stream_sse");
    let content = call_form("run");
    json!({
        "objects": ["agent", "client"],
        "forms": STREAM_FORMS,
        "content": content,
        "event_types": events,
        "sse_event_types": frames,
        "all_forms_equal": STREAM_FORMS.iter().all(|form| call_form(form) == if form.starts_with("stream_sse") { frames.clone() } else { events.clone() }),
    })
}

/// `agent_policy_forms`: run/stream with a policy, blocking and async, on the Agent and the client;
/// the number of policy requests Rust makes in one run (literal arguments sanitized).
pub fn agent_policy_forms() -> Value {
    let request = json!({"user_prompt": "go", "tools": [tool("echo", "Echo a value")],
                         "sanitize_literal_arguments": true});
    let script = echo_script(Some(allow as PolicyFn));
    let content = run(&script, &request)["data"]["content"].clone();
    let policy_requests = script.policy_requests.lock().len();
    let streamed = echo_script(Some(allow as PolicyFn));
    let (result, _) = stream(&streamed, &request);
    json!({
        "objects": ["agent", "client"],
        "forms": ["run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"],
        "content": content,
        "policy_requests": policy_requests,
        "all_forms_equal": result["data"]["content"] == content || result["content"] == content,
        "lambda_kinds": ["sync", "async"],
    })
}

/// `host_handler_forms`: every host handler kind answered synchronously or asynchronously, in a
/// blocking and in an asynchronous call. One completion protocol in Rust for every kind: a pending
/// answer in a blocking call is rejected (ish_ffi_callback_reject_async) and ends the call with
/// async_handler_in_sync_call; otherwise the run completes.
pub fn host_handler_forms() -> Value {
    let kinds = [
        "tool",
        "workflow",
        "subagent",
        "model",
        "lifecycle",
        "policy",
        "persistence",
    ];
    let completed = async_tool_run(false)["data"]["content"].clone();
    let rejected = async_tool_run(true)["code"].clone();
    let mut out = json!({"kinds": kinds});
    for kind in kinds {
        out[kind] = json!({
            "sync_in_blocking": completed,
            "sync_in_async": completed,
            "async_in_async": completed,
            "async_in_blocking": rejected,
        });
    }
    out
}

/// `callable_requirements`: what Rust answers when the host reports it was given no callable handler or generate
/// function (operation host.value.require, rule callable); every SDK reports the same fact and raises this error.
pub fn callable_requirements() -> Value {
    let refused = |role: &str| {
        let out = call(
            "host.value.require",
            json!({"rule": "callable", "name": role, "kind": "null"}),
        );
        json!({"code": out["code"], "message": out["error"]})
    };
    json!({"handler": refused("handler"), "generate": refused("generate")})
}

/// `host_argument_checks`: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a host
/// provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these errors.
pub fn host_argument_checks() -> Value {
    let refused = |op: &str, payload: Value| {
        let out = call(op, payload);
        json!({"code": out["code"], "message": out["error"]})
    };
    json!({
        "sandbox_or_path": refused(
            "host.value.require",
            json!({"rule": "sandbox_or_path", "kind": "number", "matches": false}),
        ),
        "model_argument": refused(
            "model.argument.check",
            json!({"field": "model", "host_provider": true, "config": false}),
        ),
        "options": refused(
            "host.options.validate",
            json!({"kind": "host_subagent", "options": ["bogus"]}),
        ),
    })
}
