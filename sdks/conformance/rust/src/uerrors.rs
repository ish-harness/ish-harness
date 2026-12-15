//! The Rust runner's probes of the error, streaming and cancellation contract (u-errors): each
//! returns the `<kind>_results` value of its case kind. They drive Rust through the SDK's agent calls
//! with a scripted host model and host tool, so they need no mock server.

use crate::host::{self, client, tool_handler};
use ish_harness::{
    AgentHandlers, CancellationToken, DurableWorkflow, DurableWorkflowOptions, Error,
    StreamHandler, ToolHandler,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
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
type ToolFn = Box<dyn Fn(&Value, &CancellationToken) -> Result<String, Error> + Send + Sync>;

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
                   "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}}],
    })
}

/// Run `request` with the probe's model and tool; the SDK error of a failed run.
fn run_raw(
    probe: &Arc<Probe>,
    request: &Value,
    cancel: Option<&CancellationToken>,
) -> Result<Value, Error> {
    let mut request = request.clone();
    let mut handlers = AgentHandlers::default();
    let tool_probe = probe.clone();
    let tool = ToolHandler::blocking(move |_name, arguments, cancel| {
        (tool_probe.tool)(&arguments, &cancel).map(Value::String)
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
fn run(probe: &Arc<Probe>, request: &Value, cancel: Option<&CancellationToken>) -> Value {
    host::envelope(run_raw(probe, request, cancel))
}

fn call(op: &str, payload: Value) -> Value {
    host::call_envelope(op, payload)
}

/// `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details
/// `{reason: "needs sign-off"}`.
pub fn host_tool_approval() -> Value {
    let probe = Probe::new(
        tool_call_script("ship"),
        Box::new(|_, _| {
            Err(ish_harness::ApprovalRequiredError::new(
                "Approval required: needs sign-off",
                Some(ish_harness::ApprovalRequiredDetails {
                    reason: Some("needs sign-off".into()),
                    ..Default::default()
                }),
            )
            .into())
        }),
    );
    let outcome = run_raw(&probe, &tool_request("ship"), None);
    let caused = outcome
        .as_ref()
        .err()
        .is_some_and(|error| error.cause().is_some());
    let envelope = host::envelope(outcome);
    json!({
        "error_type": error_type(envelope_code(&envelope)),
        "code": envelope["code"],
        "message": envelope["error"],
        "cause_is_original": caused,
    })
}

/// `host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides from the
/// failure: a coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook
/// or stream handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing status lookup).
pub fn host_failure_codes() -> Value {
    // (result key, failing callback, code the host reports, failure message)
    let scenarios: [(&str, &str, Option<&str>, &str); 7] = [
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
    ];
    let mut results = serde_json::Map::new();
    for (name, via, code, message) in scenarios {
        let failure = move || Error::new(message, code, None, None);
        let probe = Probe::new(
            tool_call_script("lookup"),
            Box::new(move |_, _| Err(failure())),
        );
        let mut request = tool_request("lookup");
        let mut handlers = AgentHandlers::default();
        let tool_probe = probe.clone();
        let tool = ToolHandler::blocking(move |_name, arguments, cancel| {
            (tool_probe.tool)(&arguments, &cancel).map(Value::String)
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
                    _ => {}
                }
                host::run_agent(request, handlers, None)
            });
        let code = outcome.err().map(|error| error.code().to_string());
        results.insert(
            name.into(),
            json!({"code": code, "error_type": error_type(code.as_deref())}),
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
            (tool_probe.tool)(&arguments, &cancel).map(Value::String)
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
        client().agent_stream(host::agent_request(request)?, handlers, None)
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
        event_types.push(event.get("event_type").cloned().unwrap_or(Value::Null));
    }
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
    let code = |error: Option<Error>| error.map(|e| e.code().to_string());
    let next_after_close = code(stream.next().err());
    let result_after_close = code(stream.result().err());
    json!({
        "model_calls_before_first_pull": model_calls_before_first_pull,
        "event_types": event_types,
        "early_stop": {"events_seen": events_seen, "closed": closed,
                       "next_after_close": next_after_close, "result_after_close": result_after_close},
    })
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
                if cancel.is_cancelled() {
                    saw.store(true, Ordering::SeqCst);
                    return Err(Error::new(
                        "operation cancelled",
                        Some("stream_cancelled"),
                        None,
                        None,
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok("never cancelled".into())
        }),
    );
    let token = CancellationToken::new();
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
        "code": envelope["code"],
        "error_type": error_type(envelope_code(&envelope)),
        "tool_saw_cancel": saw_cancel.load(Ordering::SeqCst),
        "precancelled_code": precancelled["code"],
    })
}

/// `workflow_pending_raise`: a durable step needing approval, by default and with
/// `raise_on_pending_approval`.
pub fn workflow_pending_raise() -> Value {
    let created = call("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let workflow =
        DurableWorkflow::borrow(client(), handle.clone(), DurableWorkflowOptions::default());
    let run_sequence = |workflow_id: &str, raise: bool| -> Value {
        let request = json!({
            "workflow_id": workflow_id, "initial_state": {"n": 0},
            "graph": {"entry": "gate", "nodes": [{"id": "gate", "kind": "step", "handler": "gate",
                                                   "requires_approval": true}],
                      "edges": {"gate": ["END"]}},
            "raise_on_pending_approval": raise,
        });
        let outcome = host::typed(request).and_then(|request| {
            workflow
                .run_graph(
                    request,
                    BTreeMap::new(),
                    Some(tool_handler(|_name, input| Ok(input.clone()))),
                    None,
                )
                .and_then(host::to_json)
        });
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
    let subscription =
        call("events.subscribe", json!({"handle": bus}))["data"]["subscription"].clone();
    let token = ish_core::ffi::ish_ffi_cancellation_token_create();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        ish_core::ffi::ish_ffi_cancellation_token_cancel_id(token)
    });
    let polled = call(
        "events.poll",
        json!({"subscription": subscription, "wait_ms": 10_000, "cancellation_token": token}),
    );
    let _ = canceller.join();
    ish_core::ffi::ish_ffi_cancellation_token_release(token);
    call("handle.close", json!({"handle": bus}));
    json!({"code": polled["code"]})
}

/// `json_numbers`: an integer beyond 2^53 through an untyped field (an event payload), and a
/// payload with a NaN (the SDK's non-finite marker, which it sends as a bare NaN).
pub fn json_numbers() -> Value {
    let bus = call("events.create", json!({}))["data"]["handle"].clone();
    let subscription =
        call("events.subscribe", json!({"handle": bus}))["data"]["subscription"].clone();
    call(
        "events.publish",
        json!({"handle": bus, "topic": "n", "payload": {"n": 9007199254740993u64}}),
    );
    let polled = call("events.poll", json!({"subscription": subscription}));
    let message = polled["data"]["messages"][0].as_str().unwrap_or_default();
    let exact = message.contains("9007199254740993");
    let nan_marker = serde_json::to_value(ish_harness::Float(f64::NAN)).unwrap_or(Value::Null);
    let nan = call(
        "events.publish",
        json!({"handle": bus, "topic": "n", "payload": {"n": nan_marker}}),
    );
    call("handle.close", json!({"handle": bus}));
    json!({
        "big_integer_exact": exact,
        "nan": {"code": nan["code"], "message": nan["error"]},
    })
}
