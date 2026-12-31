//! The Rust runner's probes of the leftover agent surface every SDK exposes the same way: the
//! agent-callable `workflows`, the agent's resume claim and reconciliation, a stream with a host
//! policy, SSE frames of an agent stream and the per-run `history`. Each returns the
//! `<kind>_results` value of its case kind. They drive Rust through the same C entry point every
//! SDK uses, with a scripted host model, host tools and host policy, so they need no mock server.

use crate::host::{self, tool_handler, AgentHandlers, HostTool, ToolHandler};
use ish_harness::errors::Error;
use ish_harness::types::ModelResponse;
use ish_harness::{Agent, AsyncSubagent, AsyncTool, Subagent, Tool};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};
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

/// The handlers of a scripted run: the scripted host model, the host tools (the request's descriptors without an
/// operation) and, when the script has one, the host policy.
fn script_handlers(script: &Arc<Script>, request: &mut Value) -> Result<AgentHandlers, Error> {
    let mut handlers = AgentHandlers::default();
    let tool_script = script.clone();
    let tool = tool_handler(move |name, arguments| {
        tool_script
            .tool_calls
            .lock()
            .push(json!({"name": name, "arguments": arguments}));
        Ok(json!(format!("{name}:ok")))
    });
    host::host_primitives(request, &mut handlers, &tool, &tool)?;
    let model_script = script.clone();
    handlers.model = Some(host::model_handler(move |request| {
        model_script.model_requests.lock().push(request);
        Ok(model_script
            .responses
            .lock()
            .pop_front()
            .unwrap_or_else(|| json!({"content": "done"})))
    }));
    if script.policy.is_some() {
        let policy_script = script.clone();
        handlers.policy_decision = Some(host::policy_handler(move |request| {
            policy_script.policy_requests.lock().push(request.clone());
            Ok(policy_script
                .policy
                .map_or(json!(true), |policy| policy(&request)))
        }));
    }
    Ok(handlers)
}

/// Run `request` through the SDK's agent run; the envelope.
fn run(script: &Arc<Script>, request: &Value) -> Value {
    let mut request = request.clone();
    let outcome = script_handlers(script, &mut request)
        .and_then(|handlers| host::run_agent(request, handlers, None));
    host::envelope(outcome)
}

fn call(op: &str, payload: Value) -> Value {
    host::call_envelope(op, payload)
}

fn tool(name: &str, description: &str) -> Value {
    json!({"name": name, "description": description,
           "schema": {"type": "object", "properties": {"value": {"type": "string"}}}})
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
    let store = call("persistence.create", json!({"mode": "memory"}))["data"]["handle"].clone();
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
        json!({"persistence_handle": store, "snapshot_id": "snap_claim", "approved": true}),
    )["data"]["handle"]
        .clone();
    let session_state_ok =
        call("approval.resume.session.state", json!({"handle": session}))["ok"].clone();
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
        "session_state_ok": session_state_ok,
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

/// A streamed run of `request` (its events pulled one by one while the run produces them); the run's envelope and
/// the events in order.
fn stream(script: &Arc<Script>, request: &Value) -> (Value, Vec<Value>) {
    let mut request = request.clone();
    let mut events = Vec::new();
    let outcome = script_handlers(script, &mut request).and_then(|handlers| {
        host::stream_agent(request, handlers, None, |event| events.push(event))
    });
    (host::envelope(outcome), events)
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
            {"role": "user", "content": [{"type": "text", "text": "earlier question"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "earlier answer"}]}]}),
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

/// One run whose host tool is asynchronous: blocking (the tool is rejected) or not.
fn async_tool_run(blocking: bool) -> Value {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut request = json!({"user_prompt": "go", "tools": [tool("echo", "Echo a value")]});
    let mut handlers = AgentHandlers::default();
    let tool = ToolHandler::asynchronous(|_name, _args, _cancel| async { Ok(json!("echo:ok")) });
    let outcome = host::host_primitives(&mut request, &mut handlers, &tool, &tool).and_then(|_| {
        handlers.model = Some(host::model_handler(move |_request| {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(if call.is_multiple_of(2) {
                tool_call("echo", json!({"value": "x"}))
            } else {
                json!({"content": "done"})
            })
        }));
        if blocking {
            host::run_agent(request, handlers, None)
        } else {
            host::run_agent_async(request, handlers)
        }
    });
    host::envelope(outcome)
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
        "sse_event_types": outcomes[4],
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

/// `host_handler_forms`: every kind of host function, plain and asynchronous, in `run` and in
/// `run_async`: one run of an agent that calls it per cell. "done" only when the run answered and
/// that function ran. `on_lifecycle` and `policy_handler` take a plain function only.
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
    let mut out = json!({"kinds": kinds});
    for kind in kinds {
        for (asynchronous, blocking) in [(false, true), (false, false), (true, false), (true, true)]
        {
            let cell = format!(
                "{}_in_{}",
                if asynchronous { "async" } else { "sync" },
                if blocking { "blocking" } else { "async" },
            );
            out[kind][cell] = json!(handler_form(kind, asynchronous, blocking));
        }
    }
    out
}

/// The host function of one cell: counts its run and answers `answer`.
fn form_tool(
    ran: &Arc<std::sync::atomic::AtomicUsize>,
    name: &str,
    asynchronous: bool,
    answer: Value,
) -> Tool {
    let ran = ran.clone();
    let run = move || {
        ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok::<_, Error>(answer.clone())
    };
    if asynchronous {
        AsyncTool::new(name, "Echo", "value: string", move |_args, _cancel| {
            let run = run.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                run()
            }
        })
    } else {
        Tool::new(name, "Echo", "value: string", move |_args, _cancel| run())
    }
}

fn handler_form(kind: &str, asynchronous: bool, blocking: bool) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ran = Arc::new(AtomicUsize::new(0));
    let name = match kind {
        "tool" | "policy" => Some("echo"),
        "workflow" => Some("flow"),
        "subagent" => Some("task"),
        _ => None,
    };
    let arguments = if kind == "subagent" {
        json!({"subagent_name": "helper", "prompt": "x"})
    } else {
        json!({"value": "x"})
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let model = move || -> Result<ModelResponse, Error> {
        let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
        let answer = match name {
            Some(name) if first => tool_call(name, arguments.clone()),
            _ => json!({"content": "ok"}),
        };
        Ok(serde_json::from_value(answer).expect("a model response"))
    };
    let mut agent = Agent::new().model("openai:x");
    let counted = ran.clone();
    agent = match (kind, asynchronous) {
        ("model", true) => agent.async_model_handler(move |_request, _chunks| {
            let (model, counted) = (model.clone(), counted.clone());
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                counted.fetch_add(1, Ordering::SeqCst);
                model()
            }
        }),
        ("model", false) => agent.model_handler(move |_request, _chunks| {
            counted.fetch_add(1, Ordering::SeqCst);
            model()
        }),
        _ => agent.model_handler(move |_request, _chunks| model()),
    };
    agent = match kind {
        "tool" => agent.tools([form_tool(&ran, "echo", asynchronous, json!("v"))]),
        "workflow" => agent.workflows([form_tool(&ran, "flow", asynchronous, json!("v"))]),
        "subagent" => {
            let ran = ran.clone();
            let run = move || {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Error>(json!("v"))
            };
            agent.subagents([if asynchronous {
                AsyncSubagent::new("helper", "Help", move |_args, _cancel| {
                    let run = run.clone();
                    async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        run()
                    }
                })
            } else {
                Subagent::new("helper", "Help", move |_args, _cancel| run())
            }])
        }
        "lifecycle" if asynchronous => {
            let ran = ran.clone();
            agent.on_lifecycle_async(move |_request| {
                let ran = ran.clone();
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    ran.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Error>(Value::Null)
                }
            })
        }
        "lifecycle" => {
            let ran = ran.clone();
            agent.on_lifecycle(move |_request| {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Error>(Value::Null)
            })
        }
        "policy" => {
            let ran = ran.clone();
            let agent = agent
                .tools([Tool::new(
                    "echo",
                    "Echo",
                    "value: string",
                    |_args, _cancel| Ok::<_, Error>(json!("v")),
                )])
                .sanitize_literal_arguments(true);
            if asynchronous {
                agent.policy_handler_async(move |_request| {
                    let ran = ran.clone();
                    async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        ran.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Error>(json!(true))
                    }
                })
            } else {
                agent.policy_handler(move |_request| {
                    ran.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Error>(json!(true))
                })
            }
        }
        "persistence" => {
            let hook = form_tool(&ran, "start_trace", asynchronous, Value::Null);
            agent.persistence_hooks(hook.function().map(|run| ("start_trace", run.clone())))
        }
        _ => agent,
    };
    let outcome = if blocking {
        agent.run("go")
    } else {
        tokio::runtime::Runtime::new()
            .expect("a Tokio runtime")
            .block_on(agent.run_async("go"))
    };
    match outcome {
        Err(error) => error
            .code()
            .map_or_else(|| error.to_string(), str::to_string),
        Ok(response) => {
            let content = serde_json::to_value(&response).expect("a response")["content"].clone();
            if content != "ok" {
                format!("content {content}")
            } else if ran.load(Ordering::SeqCst) == 0 {
                "handler_not_run".to_string()
            } else {
                "done".to_string()
            }
        }
    }
}

/// What the C-ABI host of [`refused_handler_notice`] saw: the refused request, the notices for it and the end of the call.
#[derive(Default)]
struct RefusedStep {
    id: Mutex<u64>,
    told: Mutex<usize>,
    answer: Mutex<Option<Value>>,
}

unsafe extern "C" fn refuse_step(
    id: u64,
    name: *const std::ffi::c_char,
    args: *const std::ffi::c_char,
    seen: *mut std::ffi::c_void,
) {
    let seen = &*(seen as *const RefusedStep);
    let args: Value =
        serde_json::from_str(&std::ffi::CStr::from_ptr(args).to_string_lossy()).unwrap();
    match std::ffi::CStr::from_ptr(name).to_bytes() {
        b"__ish_done" => *seen.answer.lock() = Some(args),
        b"__ish_cancel" => *seen.told.lock() += usize::from(args["id"] == *seen.id.lock()),
        _ => {
            *seen.id.lock() = id;
            ish_core::ffi::ish_ffi_callback_reject_async(id);
        }
    }
}

/// `refused_handler_notice`: a function that still runs when a blocking call refuses its request is told so once. A Rust function
/// of a blocking call cannot return a future, so the typed SDK never gets there: the call is made through the C ABI, as the other SDKs do.
pub fn refused_handler_notice() -> Value {
    let store = call("persistence.create", json!({"mode": "memory"}));
    let step = json!({"handle": store["data"]["handle"], "workflow_id": "refused", "step_name": "hold", "step_key": "k", "input": {}});
    let step = std::ffi::CString::new(step.to_string()).unwrap();
    let seen: &'static RefusedStep = Box::leak(Box::default());
    let status = unsafe {
        ish_core::ffi::ish_ffi_spawn_completion(
            c"ish_ffi_workflow_callback_step_run_completion".as_ptr(),
            step.as_ptr(),
            None,
            Some(refuse_step),
            seen as *const RefusedStep as *mut std::ffi::c_void,
            0,
            0,
            1 << 31,
        )
    };
    assert_eq!(status, 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while seen.answer.lock().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let code = seen
        .answer
        .lock()
        .as_ref()
        .map(|answer| answer["code"].clone());
    json!({"code": code, "told": *seen.told.lock()})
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
    // The typed ModelConfig cannot name a member it does not have; the agent's `model_config` takes a plain object too.
    let config = json!({"provider": "openai_chat", "name": "m", "api_key": "test", "base_url": "http://127.0.0.1:1", "modle": 1});
    let member = match Agent::new().model_config(config).run("x") {
        Err(error) => json!({"code": error.code(), "message": error.message()}),
        Ok(_) => json!({"code": null, "message": null}),
    };
    // what Python's and TypeScript's ModelConfig constructor asks Rust about a member it does not have
    refused(
        "host.value.require",
        json!({"rule": "object", "kind": "object", "name": "ModelConfig"}),
    );
    refused(
        "host.options.validate",
        json!({"kind": "model_config", "options": ["modle"]}),
    );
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
        "model_config_member": member,
        "valid_text": refused(
            "host.value.require",
            json!({"rule": "callable", "kind": "null", "name": "na\u{ef}ve \u{1F600} \"q\" \\ \t end"}),
        ),
        "invalid_text": invalid_text(),
    })
}

/// A Rust `String` cannot hold a lone surrogate, so this one goes to the operation as JSON text with the unit escaped, which is
/// how the hosts that can hold one send it, and Rust refuses it with its own invalid_argument.
fn invalid_text() -> Value {
    let envelope = call_text(
        "host.value.require",
        r#"{"rule":"callable","kind":"null","name":"lone \ud800 surrogate"}"#,
    );
    json!({"code": envelope["code"], "message": envelope["error"].as_str().map(|text| text.chars().take(21).collect::<String>())})
}

/// One operation of the native bridge with its payload as JSON text: Rust's envelope.
pub(crate) fn call_text(operation: &str, payload: &str) -> Value {
    let operation = std::ffi::CString::new(operation).unwrap();
    let payload = std::ffi::CString::new(payload).unwrap();
    let answer = unsafe {
        let raw = ish_core::ffi::ish_ffi_call(operation.as_ptr(), payload.as_ptr());
        let text = std::ffi::CStr::from_ptr(raw).to_string_lossy().into_owned();
        ish_core::ffi::ish_ffi_free(raw);
        text
    };
    serde_json::from_str(&answer).unwrap()
}

/// `required_member_missing`: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error.
pub fn required_member_missing() -> Value {
    let out = call(
        "tool.from_descriptors",
        json!({"descriptors": [{"description": "d", "schema": {}}]}),
    );
    json!({"code": out["code"], "message": out["error"]})
}

/// `host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an executor)
/// and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself.
pub fn host_primitive_without_descriptor() -> Value {
    let handlers = AgentHandlers {
        tools: vec![HostTool {
            descriptor: Value::Null,
            handler: tool_handler(|_name, _args| Ok(json!("unused"))),
        }],
        model: Some(host::model_handler(|_request| {
            Ok(json!({"content": "done"}))
        })),
        ..Default::default()
    };
    let out = host::envelope(host::run_agent(
        json!({"user_prompt": "go"}),
        handlers,
        None,
    ));
    json!({"code": out["code"], "message": out["error"]})
}

const NESTED_SCHEMA: &str = r#"{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}"#;

/// `json_schema_members`: nested JSON-schema members come back from Rust unchanged.
pub fn json_schema_members() -> Value {
    let schema: Value = serde_json::from_str(NESTED_SCHEMA).expect("the nested schema is JSON");
    let out = call(
        "tool.from_descriptors",
        json!({"descriptors": [{"name": "t", "description": "d", "schema": schema, "output_schema": schema}]}),
    );
    let tool = &out["data"]["tools"][0];
    json!({"parameters": tool["schema"], "output_schema": tool["output_schema"]})
}
