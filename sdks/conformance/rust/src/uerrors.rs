//! The Rust runner's probes of the error, streaming and cancellation contract (u-errors): each
//! returns the `<kind>_results` value of its case kind. They drive Rust through the SDK's agent calls
//! with a scripted host model and host tool, so they need no mock server.

use crate::host;
use crate::host::{AgentHandlers, StreamHandler, ToolHandler};
use ish_harness::errors::{ApprovalRequiredDetails, ApprovalRequiredError, Error};
use ish_harness::Cancellation;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CATALOGUE: &str = include_str!("../../../../crates/ish-core/schemas/error-codes.json");

/// The catalogue type of an error code (the SDK error class without its suffix); `IshError` (the
/// base error) for no code or an uncatalogued one.
pub fn error_type(code: Option<&str>) -> String {
    let catalogue: Value = serde_json::from_str(CATALOGUE).expect("error-codes.json");
    code.and_then(|code| catalogue["codes"][code]["type"].as_str())
        .unwrap_or("IshError")
        .to_string()
}

fn envelope_code(envelope: &Value) -> Option<&str> {
    envelope.get("code").and_then(Value::as_str)
}

/// The host tool of a probe: its arguments and its own cancellation token in, the answer or the host error out.
type ToolFn = Box<dyn Fn(&Value, Option<&Cancellation>) -> Result<String, Error> + Send + Sync>;

/// A scripted host model and one host tool.
struct Probe {
    script: Mutex<VecDeque<Value>>,
    model_calls: AtomicUsize,
    tool: ToolFn,
}

impl Probe {
    fn new(script: Vec<Value>, tool: ToolFn) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            model_calls: AtomicUsize::new(0),
            tool,
        })
    }
}

fn tool_call_script(tool: &str) -> Vec<Value> {
    vec![
        json!({"tool_calls": [{"id": "call_1", "name": tool, "arguments": {"value": "x"}}]}),
        json!({"content": "done"}),
    ]
}

fn tool_request(tool: &str) -> Value {
    json!({
        "user_prompt": "go",
        "tools": [{"name": tool, "description": "probe tool",
                   "schema": {"type": "object", "properties": {"value": {"type": "string"}}}}],
    })
}

/// Run `request` with the probe's model and tool; the SDK error of a failed run.
fn run_raw(
    probe: &Arc<Probe>,
    request: &Value,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let mut request = request.clone();
    let mut handlers = AgentHandlers::default();
    let tool_probe = probe.clone();
    let tool = ToolHandler::blocking(move |_name, arguments, cancel| {
        (tool_probe.tool)(&arguments, cancel).map(Value::String)
    });
    host::host_primitives(&mut request, &mut handlers, &tool, &tool)?;
    let model_probe = probe.clone();
    handlers.model = Some(host::model_handler(move |_request| {
        model_probe.model_calls.fetch_add(1, Ordering::SeqCst);
        Ok(model_probe
            .script
            .lock()
            .pop_front()
            .unwrap_or_else(|| json!({"content": "done"})))
    }));
    host::run_agent(request, handlers, cancel)
}

/// The error envelope or `{"ok": true, ...}` of a run.
fn run(probe: &Arc<Probe>, request: &Value, cancel: Option<&Cancellation>) -> Value {
    host::envelope(run_raw(probe, request, cancel))
}

fn call(op: &str, payload: Value) -> Value {
    host::call_envelope(op, payload)
}

/// The typed details of a raised ApprovalRequired error as the probes compare them across SDKs.
fn approval_details(error: Option<&Error>) -> Value {
    let details = error.and_then(|error| match error {
        Error::ApprovalRequired(approval) => approval.details.clone(),
        _ => None,
    });
    let Some(details) = details else {
        return Value::Null;
    };
    json!({
        "reason": details.reason,
        "snapshot_id_present": !details.snapshot_id.is_empty(),
        "action": details.action.as_ref().map_or(Value::Null, |action| json!({"name": action.name, "id": action.id, "arguments": action.arguments})),
        "spent": details.spent.as_ref().map_or(Value::Null, |spent| json!({"turns": spent.turns, "tool_calls": spent.tool_calls})),
    })
}

/// The host tool of `host_tool_approval`: it raises the SDK's ApprovalRequired error.
fn approval_tool() -> ToolFn {
    Box::new(|_, _| {
        Err(ApprovalRequiredError::new(
            "Approval required: needs sign-off",
            ApprovalRequiredDetails {
                reason: "needs sign-off".into(),
                ..Default::default()
            },
        )
        .into())
    })
}

/// `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details
/// `{reason: "needs sign-off"}`; the typed details of that error and of the error of a run paused by Rust's own approval
/// gate decode alike.
pub fn host_tool_approval() -> Value {
    let probe = Probe::new(tool_call_script("ship"), approval_tool());
    let outcome = run_raw(&probe, &tool_request("ship"), None);
    let caused = outcome
        .as_ref()
        .err()
        .is_some_and(|error| error.cause().is_some());
    let raised = outcome.as_ref().err().cloned();
    let envelope = host::envelope(outcome);
    let mut paused_request = tool_request("ship");
    paused_request["tools"][0]["requires_approval"] = json!(true);
    let paused = run_raw(
        &Probe::new(tool_call_script("ship"), approval_tool()),
        &paused_request,
        None,
    );
    let unreadable: ToolFn = Box::new(|_, _| {
        let mut spent = ish_harness::types::RunSpent::default();
        spent.turns = 1;
        spent.tool_calls = 1;
        spent.cost_usd = -1.0;
        spent.cost_estimate_complete = true;
        Err(ApprovalRequiredError::new(
            "Approval required: needs sign-off",
            ApprovalRequiredDetails {
                reason: "needs sign-off".into(),
                spent: Some(spent),
                ..Default::default()
            },
        )
        .into())
    });
    // a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
    // run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
    let store = call("persistence.create", json!({"mode": "memory"}))["data"]["handle"].clone();
    call(
        "persistence.snapshot.save",
        json!({"handle": store, "snapshot_id": "snap_unreadable", "payload": {
            "snapshot_id": "snap_unreadable", "trace_id": "tr_unreadable", "status": "pending_approval",
            "step_index": 0, "history_json": "[]",
            "pending_actions_json": r#"[{"id":"call_1","name":"ship","arguments":{}}]"#}}),
    );
    let session = call(
        "approval.resume.session.begin",
        json!({"persistence_handle": store, "snapshot_id": "snap_unreadable", "approved": true}),
    )["data"]["handle"]
        .clone();
    let probe = Probe::new(tool_call_script("ship"), unreadable);
    let refused = host::envelope(run_raw(&probe, &tool_request("ship"), None));
    let names_member = refused["error"].to_string().contains("`spent`");
    let model_calls = probe.model_calls.load(Ordering::SeqCst);
    let settled = call(
        "approval.resume.session.settle",
        json!({"handle": session, "outcome": "failed"}),
    );
    let claim = call(
        "persistence.snapshot.get_resume_claim",
        json!({"handle": store, "snapshot_id": "snap_unreadable"}),
    );
    call("handle.close", json!({"handle": session}));
    call("handle.close", json!({"handle": store}));
    json!({
        "error_type": error_type(envelope_code(&envelope)),
        "code": envelope["code"],
        "message": envelope["error"],
        "cause_is_original": caused,
        "unreadable_spent": {"code": refused["code"], "names_member": names_member, "model_calls": model_calls,
            "settled_status": settled["data"]["status"], "claim_status": claim["data"]["claim"]["status"]},
        "typed_details": {"host_raised": approval_details(raised.as_ref()), "runner_paused": approval_details(paused.as_ref().err())},
    })
}

/// `host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides from the
/// failure: a coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook
/// or stream handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing status lookup).
pub fn host_failure_codes() -> Value {
    // (result key, failing callback, code the host reports, failure message)
    let scenarios: [(&str, &str, Option<&str>, &str); 8] = [
        ("ambiguity", "tool", Some("ambiguity"), "host refused"),
        (
            "source_register_policy_error",
            "tool",
            Some("source_register_policy_error"),
            "host refused",
        ),
        ("trace_error", "model", Some("trace_error"), "host refused"),
        ("lifecycle_hook_failed", "lifecycle", None, "host refused"),
        ("stream_handler_failed", "stream", None, "host refused"),
        (
            "handler_timeout",
            "lifecycle",
            None,
            "HandlerTimeout: host callback 'hook' did not complete within 5 ms",
        ),
        (
            "status_lookup_not_provided",
            "lifecycle",
            None,
            "Status lookup required but not provided",
        ),
        (
            "policy_callback",
            "policy",
            Some("ambiguity"),
            "host refused",
        ),
    ];
    let mut results = serde_json::Map::new();
    for (name, via, code, message) in scenarios {
        let failure = move || Error::new(message, code, serde_json::Map::new(), None);
        let probe = Probe::new(
            tool_call_script("lookup"),
            Box::new(move |_, _| Err(failure())),
        );
        let mut request = tool_request("lookup");
        let mut handlers = AgentHandlers::default();
        let tool_probe = probe.clone();
        let tool = ToolHandler::blocking(move |_name, arguments, cancel| {
            (tool_probe.tool)(&arguments, cancel).map(Value::String)
        });
        let outcome =
            host::host_primitives(&mut request, &mut handlers, &tool, &tool).and_then(|()| {
                let model_probe = probe.clone();
                handlers.model = Some(host::model_handler(move |_request| {
                    if via == "model" {
                        return Err(failure());
                    }
                    Ok(model_probe
                        .script
                        .lock()
                        .pop_front()
                        .unwrap_or_else(|| json!({"content": "done"})))
                }));
                match via {
                    "lifecycle" => {
                        handlers.lifecycle = Some(host::lifecycle_handler(move |_| Err(failure())))
                    }
                    "stream" => {
                        handlers.stream = Some(StreamHandler::blocking(move |_, _| Err(failure())))
                    }
                    // the policy is asked about the tool call's literal argument before the tool runs
                    "policy" => {
                        request["sanitize_literal_arguments"] = json!(true);
                        handlers.policy_decision =
                            Some(host::policy_handler(move |_| Err(failure())))
                    }
                    _ => {}
                }
                host::run_agent(request, handlers, None)
            });
        let code = outcome
            .err()
            .and_then(|error| error.code().map(str::to_string));
        results.insert(
            name.into(),
            json!({"code": code, "error_type": error_type(code.as_deref())}),
        );
    }
    // the host's model reports a code with details: the run's error is the SDK's variant of that code, with typed details
    for (code, details) in [
        (
            "auth_required",
            json!({"variables": ["OPENAI_API_KEY", "AZURE_AI_KEY"]}),
        ),
        ("interrupted", json!({"stop_reason": "interrupted"})),
        ("job_not_ended", json!({"job_id": "job-7"})),
    ] {
        let members = details.as_object().cloned().unwrap_or_default();
        let failure = move || Error::new("host refused", Some(code), members.clone(), None);
        let mut request = tool_request("lookup");
        let mut handlers = AgentHandlers::default();
        let tool = ToolHandler::blocking(|_name, _arguments, _cancel| Ok(Value::Null));
        let raised = host::host_primitives(&mut request, &mut handlers, &tool, &tool)
            .and_then(|()| {
                handlers.model = Some(host::model_handler(move |_request| Err(failure())));
                host::run_agent(request, handlers, None)
            })
            .err();
        let reported = raised
            .as_ref()
            .and_then(|error| error.code().map(str::to_string));
        results.insert(
            code.into(),
            json!({
                "code": reported,
                "error_type": error_type(reported.as_deref()),
                "typed_details": match &raised {
                    Some(Error::AuthRequired(error)) => json!({"variables": error.details.as_ref().map(|d| &d.variables)}),
                    Some(Error::Interrupted(error)) => json!({"stop_reason": error.details.as_ref().map(|d| &d.stop_reason)}),
                    Some(Error::JobNotEnded(error)) => json!({"job_id": error.details.as_ref().map(|d| &d.job_id)}),
                    _ => Value::Null,
                },
            }),
        );
    }
    Value::Object(results)
}

/// `tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the
/// run's error (`original` is false in every SDK: the caller gets the typed error, whose cause
/// is the host error).
pub fn tool_error_results(
    raised: bool,
    named: Option<u64>,
    raised_callback_id: Option<u64>,
    code: Option<&str>,
) -> Value {
    if !raised {
        return json!({"raised": false, "original": false, "cause_is_original": false, "error_type": null});
    }
    json!({
        "raised": true,
        "original": false,
        "cause_is_original": named.is_some() && raised_callback_id == named,
        "error_type": error_type(code),
    })
}

/// `stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes
/// the stream and the run ends without an error raised.
pub fn stream_pull() -> Value {
    let stream_request = |probe: &Arc<Probe>| -> Result<ish_harness::AgentStream, Error> {
        let mut request = tool_request("lookup");
        let mut handlers = AgentHandlers::default();
        let tool_probe = probe.clone();
        let tool = ToolHandler::blocking(move |_name, arguments, cancel| {
            (tool_probe.tool)(&arguments, cancel).map(Value::String)
        });
        host::host_primitives(&mut request, &mut handlers, &tool, &tool)?;
        let model_probe = probe.clone();
        handlers.model = Some(host::model_handler(move |_request| {
            model_probe.model_calls.fetch_add(1, Ordering::SeqCst);
            Ok(model_probe
                .script
                .lock()
                .pop_front()
                .unwrap_or_else(|| json!({"content": "done"})))
        }));
        host::open_stream(request, handlers, None)
    };
    let probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| Ok("found".into())),
    );
    let stream = stream_request(&probe).expect("open the agent stream");
    std::thread::sleep(Duration::from_millis(100));
    let model_calls_before_first_pull = probe.model_calls.load(Ordering::SeqCst);
    let mut event_types = Vec::new();
    while let Ok(Some(event)) = stream.next() {
        event_types.push(json!(event.event_type));
    }
    // A loop over an ended stream has nothing left.
    let events_after_end = stream.clone().into_iter().count();
    let _ = stream.result();
    let _ = stream.close();

    // Early stop after the first event: later calls on a closed stream fail with Rust's `stream_closed`.
    let probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| {
            std::thread::sleep(Duration::from_millis(200));
            Ok("slow".into())
        }),
    );
    let stream = stream_request(&probe).expect("open the agent stream");
    let first = stream.next();
    let events_seen = usize::from(matches!(first, Ok(Some(_))));
    let closed = stream.close().is_ok();
    let code = |error: Option<Error>| error.and_then(|e| e.code().map(str::to_string));
    let next_after_close = code(stream.next().err());
    let result_after_close = code(stream.result().err());
    let loop_after_close = code(Iterator::next(&mut stream.clone()).and_then(Result::err));
    // Opening does not start the run: a close before any pull never does; a result() before any pull never does; the first pull does.
    let lazy_probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| Ok("found".into())),
    );
    let lazy = stream_request(&lazy_probe).expect("open the agent stream");
    let _ = lazy.close();
    std::thread::sleep(Duration::from_millis(200));
    let model_calls_after_close_before_pull = lazy_probe.model_calls.load(Ordering::SeqCst);
    let lazy_probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| Ok("found".into())),
    );
    let lazy = stream_request(&lazy_probe).expect("open the agent stream");
    std::thread::sleep(Duration::from_millis(100));
    let model_calls_before_result = lazy_probe.model_calls.load(Ordering::SeqCst);
    // result() before the end fails with stream_not_finished (it never returns an empty value) and does not start the run.
    let result_before_pull = match lazy.result() {
        Err(error) => json!(error.code()),
        Ok(_) => json!("unexpected"),
    };
    std::thread::sleep(Duration::from_millis(200));
    let model_calls_after_result_before_pull = lazy_probe.model_calls.load(Ordering::SeqCst);
    let _ = lazy.next();
    let run_started_by_pull = lazy_probe.model_calls.load(Ordering::SeqCst) > 0;
    let _ = lazy.close();
    json!({
        "model_calls_before_first_pull": model_calls_before_first_pull,
        "lazy_start": {"model_calls_after_close_before_pull": model_calls_after_close_before_pull,
                       "model_calls_before_result": model_calls_before_result,
                       "result_before_pull": result_before_pull,
                       "model_calls_after_result_before_pull": model_calls_after_result_before_pull,
                       "run_started_by_pull": run_started_by_pull},
        "event_types": event_types,
        "events_after_end": events_after_end,
        "early_stop": {"events_seen": events_seen, "closed": closed,
                       "next_after_close": next_after_close, "result_after_close": result_after_close,
                       "loop_after_close": loop_after_close},
    })
}

/// `queued_tool_after_cancel`: a blocking run is cancelled while the first of two calls that change something runs; the second never starts.
pub fn queued_tool_after_cancel() -> Value {
    let started = Arc::new(Mutex::new(Vec::new()));
    let token = Cancellation::new();
    let write = |path: &str| json!({"id": format!("call_{path}"), "name": "write", "arguments": {"path": path}});
    let script = vec![
        json!({"tool_calls": [write("a"), write("b")]}),
        json!({"content": "done"}),
    ];
    let tool = {
        let (started, token) = (started.clone(), token.clone());
        move |arguments: &Value, _cancel: Option<&Cancellation>| {
            started.lock().push(arguments["path"].clone());
            // The second call is asked for meanwhile.
            std::thread::sleep(Duration::from_millis(300));
            token.cancel();
            Ok("written".to_string())
        }
    };
    // Declared parallel, so Rust asks for both calls at once.
    let request = json!({
        "user_prompt": "go",
        "tools": [{"name": "write", "description": "Write a file.", "parallel_safe": true,
                   "schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
    });
    let envelope = run(&Probe::new(script, Box::new(tool)), &request, Some(&token));
    let started = started.lock().len();
    json!({
        "started": started,
        "stop_reason": envelope["data"]["stop_reason"],
        "tool_calls_count": envelope["data"]["tool_calls_count"],
    })
}

/// `tool_timeout_code`: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors
/// ends with `handler_timeout`, the model of the other one reads the error and goes on.
pub fn tool_timeout_code() -> Value {
    let outcome = |tool_errors: &str| {
        let mut request = tool_request("slow");
        request["tool_errors"] = json!(tool_errors);
        let probe = Probe::new(
            tool_call_script("slow"),
            Box::new(|_, _| {
                std::thread::sleep(Duration::from_secs(3));
                Ok("late".into())
            }),
        );
        let (code, content) = match run_raw(&probe, &request, None) {
            Ok(response) => (None, response["content"].clone()),
            Err(error) => (error.code().map(str::to_string), Value::Null),
        };
        let code = code.as_deref();
        json!({
            "code": code,
            "error_type": code.map(|code| error_type(Some(code))),
            "content": content,
        })
    };
    json!({"raise": outcome("raise"), "report": outcome("report")})
}

/// `cancel_code`: a host tool blocks until its own cancellation fires; the caller cancels mid-run.
pub fn cancel_code() -> Value {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let saw = saw_cancel.clone();
    let started = Arc::new(AtomicBool::new(false));
    let tool_started = started.clone();
    let probe = Probe::new(
        tool_call_script("wait_for_cancel"),
        Box::new(move |_, cancel| {
            tool_started.store(true, Ordering::SeqCst);
            for _ in 0..1000 {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    saw.store(true, Ordering::SeqCst);
                    return Err(Error::new(
                        "operation cancelled",
                        Some("stream_cancelled"),
                        serde_json::Map::new(),
                        None,
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok("never cancelled".into())
        }),
    );
    let token = Cancellation::new();
    let canceller = {
        let started = started.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                if started.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            token.cancel();
        })
    };
    let envelope = run(&probe, &tool_request("wait_for_cancel"), Some(&token));
    canceller.join().ok();
    // The tool's thread may still be finishing after the run returned.
    for _ in 0..200 {
        if saw_cancel.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // A token already cancelled when the call starts.
    let precancelled = run(
        &Probe::new(tool_call_script("x"), Box::new(|_, _| Ok("x".into()))),
        &json!({"user_prompt": "go"}),
        Some(&token),
    );
    json!({
        "stop_reason": envelope["data"]["stop_reason"],
        "tool_saw_cancel": saw_cancel.load(Ordering::SeqCst),
        "precancelled_stop_reason": precancelled["data"]["stop_reason"],
    })
}

/// `workflow_pending_raise`: a durable step needing approval, by default and with
/// `raise_on_pending_approval`.
pub fn workflow_pending_raise() -> Value {
    let created = call("persistence.create", json!({"mode": "memory"}));
    let handle = created["data"]["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let run_sequence = |workflow_id: &str, raise: bool| -> Value {
        let request = json!({
            "workflow_id": workflow_id, "initial_state": {"n": 0},
            "graph": {"entry": "gate", "nodes": [{"id": "gate", "kind": "step", "handler": "gate",
                                                   "requires_approval": true}],
                      "edges": {"gate": ["END"]}},
            "raise_on_pending_approval": raise,
        });
        let outcome = crate::wf::run_graph(
            &handle,
            &request,
            crate::wf::Handlers::Steps(crate::wf::step(|_name, input| Ok(input.clone()))),
            None,
        );
        host::envelope(outcome)
    };
    let default = run_sequence("u_errors_pending_default", false);
    let raised = run_sequence("u_errors_pending_raise", true);
    call("handle.close", json!({"handle": handle}));
    json!({
        "default_status": default["data"]["status"],
        "raise": {
            "code": raised["code"],
            "error_type": error_type(envelope_code(&raised)),
            "message": raised["error"],
        },
    })
}

/// `event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the native cancellation
/// token its `cancellation_token` member names (the typed request carries the raw token id).
pub fn event_bus_wait() -> Value {
    let bus = call("events.create", json!({}))["data"]["handle"].clone();
    let subscription = call("events.subscribe", json!({"handle": bus, "pattern": "n"}))["data"]
        ["subscription"]
        .as_str()
        .map(str::to_string);
    let cancel = Cancellation::new();
    let trigger = cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    let events = ish_harness::conformance::attach_event_bus(bus.as_str().unwrap_or_default());
    let polled = events.poll_with(
        subscription.unwrap_or_default(),
        ish_harness::types::EventsPollRequest::new()
            .wait_ms(10_000)
            .cancellation(cancel.clone()),
    );
    let _ = canceller.join();
    let _ = events.close();
    call("handle.close", json!({"handle": bus}));
    json!({"code": polled.err().and_then(|error| error.code().map(str::to_string))})
}

/// `cancellation_wait`: `Cancellation::wait(timeout)` for each timeout of the case. Rust decides how long a wait lasts (a negative or
/// non-finite timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that
/// many seconds in, so a wait that would last days ends at once.
pub fn cancellation_wait(test_case: &Value) -> Value {
    let mut results = serde_json::Map::new();
    for item in test_case["timeouts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        let timeout = match &item["seconds"] {
            Value::String(_) => Some(f64::NAN),
            seconds => seconds.as_f64(),
        };
        let cancellation = Cancellation::new();
        let trigger = cancellation.clone();
        let canceller = item["cancel_after"].as_f64().map(|after| {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs_f64(after));
                trigger.cancel();
            })
        });
        let decided = host::wait_milliseconds(timeout);
        let outcome = match cancellation.wait(timeout) {
            Ok(cancelled) => {
                json!({"cancelled": cancelled, "waited": decided.map(|ms| ms > 0).unwrap_or(false), "code": null, "message": null})
            }
            Err(error) => {
                json!({"cancelled": null, "waited": null, "code": error.code(), "message": error.message()})
            }
        };
        cancellation.cancel();
        if let Some(canceller) = canceller {
            let _ = canceller.join();
        }
        results.insert(
            item["label"].as_str().unwrap_or_default().to_string(),
            outcome,
        );
    }
    Value::Object(results)
}

/// `json_numbers`: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an event
/// payload, and merged by Rust (`agent.request.layer`) into the request the typed response hands back. A payload with a NaN
/// (this runner's own marker, which it sends as a bare NaN).
pub fn json_numbers(test_case: &Value) -> Value {
    let integers = test_case["numbers"]["integers"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut members = serde_json::Map::new();
    for (name, text) in &integers {
        let number: Value =
            serde_json::from_str(text.as_str().unwrap_or_default()).unwrap_or(Value::Null);
        members.insert(name.clone(), number);
    }
    members.insert(
        "fraction".to_string(),
        test_case["numbers"]["fraction"].clone(),
    );
    let bus = call("events.create", json!({}))["data"]["handle"].clone();
    let subscription = call("events.subscribe", json!({"handle": bus, "pattern": "n"}))["data"]
        ["subscription"]
        .clone();
    call(
        "events.publish",
        json!({"handle": bus, "topic": "n", "payload": members}),
    );
    let polled = call("events.poll", json!({"subscription": subscription}));
    let message = polled["data"]["messages"][0].as_str().unwrap_or_default();
    let exact = integers
        .values()
        .all(|text| message.contains(text.as_str().unwrap_or_default()));
    let layered = call(
        "agent.request.layer",
        json!({"layers": [{"numbers": members}, {"other": true}]}),
    );
    let mut round_trip = serde_json::Map::new();
    if let Some(seen) = layered["data"]["request"]["numbers"].as_object() {
        for (name, value) in seen {
            let whole = matches!(value, Value::Number(number) if !number.is_f64());
            round_trip.insert(
                name.clone(),
                if whole {
                    Value::String(value.to_string())
                } else {
                    value.clone()
                },
            );
        }
    }
    let mut typed_round_trip = serde_json::Map::new();
    if let Some(typed_integers) = test_case["numbers"]["typed_integers"].as_object() {
        for (name, text) in typed_integers {
            let worker_id = text.as_str().unwrap_or_default().parse::<i64>().unwrap();
            let resp =
                host::call("runner.options.validate", json!({"worker_id": worker_id})).unwrap();
            typed_round_trip.insert(
                name.clone(),
                Value::String(resp["worker_id"].as_i64().unwrap().to_string()),
            );
        }
    }
    let nan_marker = Value::String("$runner:NaN".to_string());
    let nan = call(
        "events.publish",
        json!({"handle": bus, "topic": "n", "payload": {"n": nan_marker}}),
    );
    call("handle.close", json!({"handle": bus}));
    json!({
        "big_integer_exact": exact,
        "round_trip": round_trip,
        "typed_round_trip": typed_round_trip,
        "nan": {"code": nan["code"], "message": nan["error"]},
    })
}

/// `wire_contract`: an A2A message the history could not decode is refused by Rust (every SDK then decodes the history
/// the same), and an error prints as Rust's message, the same text in every SDK.
pub fn wire_contract() -> Value {
    fn attempt(operation: &str, payload: Value) -> Result<Value, Value> {
        let answer =
            host::invoke_step(operation, payload.clone(), false).or_else(|failed| match failed {
                // the typed request cannot hold a message with a member missing: Rust is asked with it as written
                host::Failed::Unholdable(_) => crate::dispatch::raw(operation, &payload),
                sent => Err(sent.into()),
            });
        answer.map_err(|error| {
            json!({
                "refused": true,
                "code": error.code(),
                "message": error.message(),
                "printed": error.to_string(),
            })
        })
    }
    fn or_not_refused(outcome: Result<Value, Value>) -> Value {
        outcome.err().unwrap_or_else(
            || json!({"refused": false, "code": null, "message": null, "printed": null}),
        )
    }
    let handle = attempt("a2a.create", json!({})).unwrap_or_default()["handle"].clone();
    let message = attempt(
        "a2a.message.create",
        json!({"handle": handle, "sender": "a", "recipient": "b", "action": "query", "payload": {"x": 1}}),
    )
    .unwrap_or_default()["message"]
        .clone();
    let without = |member: &str| {
        let mut copy = message.clone();
        copy.as_object_mut().map(|object| object.remove(member));
        copy
    };
    let appended = attempt(
        "a2a.message.append",
        json!({"handle": handle, "message": message}),
    )
    .unwrap_or_default();
    // Rust fills message_id and timestamp (the append succeeds); a message without sender or recipient is refused.
    let no_id = attempt(
        "a2a.message.append",
        json!({"handle": handle, "message": without("message_id")}),
    );
    let no_timestamp = attempt(
        "a2a.message.append",
        json!({"handle": handle, "message": without("timestamp")}),
    );
    let no_sender = attempt(
        "a2a.message.append",
        json!({"handle": handle, "message": without("sender")}),
    );
    let no_recipient = attempt(
        "a2a.message.append",
        json!({"handle": handle, "message": without("recipient")}),
    );
    let history = attempt("a2a.history", json!({"handle": handle})).unwrap_or_default();
    let unknown = attempt("a2a.history", json!({"handle": "no-such-handle"}));
    let _ = attempt("handle.close", json!({"handle": handle}));
    let entries = history["messages"].as_array().cloned().unwrap_or_default();
    let run: ish_harness::AgentRunResponse = host::from_json(host::run_agent(
        json!({"user_prompt": "go"}),
        AgentHandlers {
            model: Some(host::model_handler(|_| {
                Ok(json!({"content": "done", "prompt_tokens": 5, "completion_tokens": 2, "reasoning_tokens": 3}))
            })),
            ..Default::default()
        },
        None,
    )
    .expect("typed run"))
    .expect("typed response");
    let paused = ApprovalRequiredError::new(
        "Approval required: sign-off",
        ApprovalRequiredDetails {
            reason: "sign-off".into(),
            action: Some(
                ish_harness::types::ToolInvocation::new()
                    .name("ship")
                    .arguments(json!({"x": 1}).as_object().cloned().unwrap_or_default())
                    .id("c1"),
            ),
            ..Default::default()
        },
    );
    let action = paused
        .details
        .as_ref()
        .and_then(|d| d.action.clone())
        .expect("the action the error was built with");
    let approves = host::call(
        "approval.actions.validate",
        json!({"approved_actions": [action.clone()]}),
    )
    .map(|answer| answer["valid"] == json!(true))
    .unwrap_or(false);
    json!({
        "typed_run": {"reasoning_tokens": run.reasoning_tokens, "cost_estimate_complete": run.cost_estimate_complete, "verification_status": serde_json::to_value(&run.verification.status).unwrap_or(Value::Null)},
        "approval_action": {"name": action.name, "id": action.id, "arguments": action.arguments, "approves": approves},
        "appended": appended["appended"],
        "refused": {
            "without_sender": or_not_refused(no_sender),
            "without_recipient": or_not_refused(no_recipient),
        },
        "filled": {"without_message_id": no_id.is_ok(), "without_timestamp": no_timestamp.is_ok()},
        "history_count": entries.len(),
        "history_ids_are_text": entries.iter().all(|entry| entry["message_id"].as_str().is_some_and(|id| !id.is_empty())),
        "unknown_handle": or_not_refused(unknown),
    })
}
