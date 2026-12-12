//! The Rust runner's probes of the error, streaming and cancellation contract (u-errors): each
//! returns the `<kind>_results` value of its case kind. They drive Rust through the same C entry
//! points every SDK uses, with a scripted host model and host tool, so they need no mock server.

use ish_core::ffi::{
    ish_ffi_agent_run_callbacks_v3, ish_ffi_agent_run_callbacks_v3_cancelable,
    ish_ffi_callback_failure_id, ish_ffi_cancellation_token_cancel,
    ish_ffi_cancellation_token_cancel_id, ish_ffi_cancellation_token_create,
    ish_ffi_cancellation_token_free, ish_ffi_cancellation_token_is_cancelled,
    ish_ffi_cancellation_token_new, ish_ffi_cancellation_token_release, ish_ffi_free,
    ish_ffi_workflow_sequence_run, ish_invoke_json, IshCancellationToken,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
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

type ToolFn = Box<dyn Fn(&Probe, &Value) -> (i32, String) + Send + Sync>;

/// A scripted host model and one host tool, shared with Rust through `user_data`.
struct Probe {
    script: Mutex<VecDeque<Value>>,
    model_calls: AtomicUsize,
    tool: ToolFn,
    failure_id: AtomicU64,
    /// The run's cancellation token, which the host tool watches (its own cancellation).
    token: AtomicPtr<IshCancellationToken>,
}

impl Probe {
    fn new(script: Vec<Value>, tool: ToolFn) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            model_calls: AtomicUsize::new(0),
            tool,
            failure_id: AtomicU64::new(0),
            token: AtomicPtr::new(std::ptr::null_mut()),
        })
    }

    /// Fail the current tool call with the SDK kernel's failure report.
    fn fail(&self, report: Value) -> (i32, String) {
        self.failure_id
            .store(ish_ffi_callback_failure_id(), Ordering::SeqCst);
        (1, report.to_string())
    }
}

unsafe extern "C" fn probe_model(
    _request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let probe = &*(user_data as *const Probe);
    probe.model_calls.fetch_add(1, Ordering::SeqCst);
    let response = probe
        .script
        .lock()
        .pop_front()
        .unwrap_or_else(|| json!({"content": "done"}));
    *result = CString::new(response.to_string()).unwrap().into_raw();
    0
}

unsafe extern "C" fn probe_tool(
    _name: *const c_char,
    arguments: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let probe = &*(user_data as *const Probe);
    let arguments: Value =
        serde_json::from_str(&CStr::from_ptr(arguments).to_string_lossy()).unwrap_or(Value::Null);
    let (status, text) = (probe.tool)(probe, &arguments);
    *result = CString::new(text).unwrap_or_default().into_raw();
    status
}

unsafe extern "C" fn release_text(result: *const c_char, _user_data: *mut c_void) {
    if !result.is_null() {
        drop(CString::from_raw(result as *mut c_char));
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

/// Run `request` through `ish_ffi_agent_run_callbacks_v3[_cancelable]`; the error envelope or
/// `{"ok": true, ...}`.
fn run(probe: &Probe, request: &Value, token: *mut IshCancellationToken) -> Value {
    let payload = CString::new(request.to_string()).unwrap();
    let user_data = probe as *const Probe as *mut c_void;
    probe.token.store(token, Ordering::SeqCst);
    let response = unsafe {
        if token.is_null() {
            ish_ffi_agent_run_callbacks_v3(
                payload.as_ptr(),
                None,
                None,
                None,
                Some(probe_tool),
                Some(release_text),
                None,
                None,
                Some(probe_model),
                Some(release_text),
                user_data,
            )
        } else {
            ish_ffi_agent_run_callbacks_v3_cancelable(
                payload.as_ptr(),
                None,
                None,
                None,
                Some(probe_tool),
                Some(release_text),
                None,
                None,
                Some(probe_model),
                Some(release_text),
                user_data,
                token,
            )
        }
    };
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap_or_else(|_| json!({"ok": false, "error": text}))
}

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string()))
        .unwrap_or_else(|_| json!({"ok": false, "error": "invalid envelope"}))
}

fn call_raw(op: &str, payload: &str) -> Value {
    serde_json::from_str(&ish_invoke_json(op, payload))
        .unwrap_or_else(|_| json!({"ok": false, "error": "invalid envelope"}))
}

/// `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details
/// `{reason: "needs sign-off"}`.
pub fn host_tool_approval() -> Value {
    let probe = Probe::new(
        tool_call_script("ship"),
        Box::new(|probe, _| {
            probe.fail(json!({
                "type": "ApprovalRequiredError",
                "message": "Approval required: needs sign-off",
                "code": "approval_required",
                "details": {"reason": "needs sign-off"},
            }))
        }),
    );
    let envelope = run(&probe, &tool_request("ship"), std::ptr::null_mut());
    let named = probe.failure_id.load(Ordering::SeqCst);
    json!({
        "error_type": error_type(envelope_code(&envelope)),
        "code": envelope["code"],
        "message": envelope["error"],
        "cause_is_original": named != 0 && envelope["details"]["callback_id"].as_u64() == Some(named),
    })
}

/// `tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the
/// run's envelope (`original` is false in every SDK: the caller gets the typed error, whose cause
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

fn open_stream() -> String {
    call("agent.stream.open", json!({}))["data"]["stream"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// `stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes
/// the stream and the run ends without an error raised.
pub fn stream_pull() -> Value {
    let probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| (0, "found".into())),
    );
    let stream = open_stream();
    let mut request = tool_request("lookup");
    request["stream_handle"] = json!(stream);
    let runner = {
        let probe = probe.clone();
        let request = request.clone();
        std::thread::spawn(move || run(&probe, &request, std::ptr::null_mut()))
    };
    std::thread::sleep(Duration::from_millis(100));
    let model_calls_before_first_pull = probe.model_calls.load(Ordering::SeqCst);
    let mut event_types = Vec::new();
    loop {
        let page = call("agent.stream.next", json!({"stream": stream}));
        if page["ok"] != true {
            break;
        }
        for event in page["data"]["events"].as_array().into_iter().flatten() {
            event_types.push(event["event_type"].clone());
        }
        if page["data"]["done"] == true {
            break;
        }
    }
    runner.join().ok();
    call("handle.close", json!({"handle": stream}));

    // Early stop after the first event.
    let probe = Probe::new(
        tool_call_script("lookup"),
        Box::new(|_, _| {
            std::thread::sleep(Duration::from_millis(200));
            (0, "slow".into())
        }),
    );
    let stream = open_stream();
    request["stream_handle"] = json!(stream);
    let runner = {
        let probe = probe.clone();
        std::thread::spawn(move || run(&probe, &request, std::ptr::null_mut()))
    };
    let first = call(
        "agent.stream.next",
        json!({"stream": stream, "max_events": 1}),
    );
    let events_seen = first["data"]["events"].as_array().map_or(0, Vec::len);
    call("agent.stream.close", json!({"stream": stream}));
    let mut ended = false;
    for _ in 0..1000 {
        let page = call("agent.stream.next", json!({"stream": stream}));
        if page["ok"] != true || page["data"]["done"] == true {
            ended = page["ok"] == true;
            break;
        }
    }
    let stopped = runner.join().unwrap_or(Value::Null);
    call("handle.close", json!({"handle": stream}));
    // A cancelled early stop is not raised; any other failure is.
    let error = if stopped["ok"] == true || envelope_code(&stopped) == Some("stream_cancelled") {
        Value::Null
    } else {
        stopped["error"].clone()
    };
    json!({
        "model_calls_before_first_pull": model_calls_before_first_pull,
        "event_types": event_types,
        "early_stop": {"events_seen": events_seen, "error": error, "run_stopped": ended},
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
        Box::new(move |probe, _| {
            tool_started.store(true, Ordering::SeqCst);
            let token = probe.token.load(Ordering::SeqCst);
            for _ in 0..1000 {
                if unsafe { ish_ffi_cancellation_token_is_cancelled(token) } == 1 {
                    saw.store(true, Ordering::SeqCst);
                    return probe.fail(json!({"type": "CancelledError",
                                             "message": "operation cancelled",
                                             "code": "stream_cancelled"}));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            (0, "never cancelled".into())
        }),
    );
    let token = ish_ffi_cancellation_token_new();
    let token_address = token as usize;
    let canceller = {
        let started = started.clone();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                if started.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            unsafe { ish_ffi_cancellation_token_cancel(token_address as *const _) };
        })
    };
    let envelope = run(&probe, &tool_request("wait_for_cancel"), token);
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
        &Probe::new(tool_call_script("x"), Box::new(|_, _| (0, "x".into()))),
        &json!({"user_prompt": "go"}),
        token,
    );
    unsafe { ish_ffi_cancellation_token_free(token) };
    json!({
        "code": envelope["code"],
        "error_type": error_type(envelope_code(&envelope)),
        "tool_saw_cancel": saw_cancel.load(Ordering::SeqCst),
        "precancelled_code": precancelled["code"],
    })
}

unsafe extern "C" fn sequence_step(
    _name: *const c_char,
    input: *const c_char,
    result: *mut *const c_char,
    _user_data: *mut c_void,
) -> i32 {
    let text = CStr::from_ptr(input).to_string_lossy().into_owned();
    *result = CString::new(text).unwrap_or_default().into_raw();
    0
}

/// `workflow_pending_raise`: a sequence step needing approval, by default and with
/// `raise_on_pending_approval`.
pub fn workflow_pending_raise() -> Value {
    let created = call("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let run_sequence = |workflow_id: &str, raise: bool| {
        let request = json!({
            "handle": handle, "workflow_id": workflow_id, "initial_state": {"n": 0},
            "steps": [{"name": "gate", "handler_id": "gate", "durable": true,
                       "requires_approval": true}],
            "raise_on_pending_approval": raise,
        });
        let request = CString::new(request.to_string()).unwrap();
        let response = unsafe {
            ish_ffi_workflow_sequence_run(
                request.as_ptr(),
                Some(sequence_step),
                Some(release_text),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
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

/// `event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait.
pub fn event_bus_wait() -> Value {
    let bus = call("events.create", json!({}))["data"]["handle"].clone();
    let subscription =
        call("events.subscribe", json!({"handle": bus}))["data"]["subscription"].clone();
    let token = ish_ffi_cancellation_token_create();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        ish_ffi_cancellation_token_cancel_id(token);
    });
    let polled = call(
        "events.poll",
        json!({"subscription": subscription, "wait_ms": 10_000, "cancellation_token": token}),
    );
    canceller.join().ok();
    ish_ffi_cancellation_token_release(token);
    call("handle.close", json!({"handle": bus}));
    json!({"code": polled["code"]})
}

/// `json_numbers`: an integer beyond 2^53 through an untyped field (an event payload), and a
/// payload with a bare NaN.
pub fn json_numbers() -> Value {
    let bus = call("events.create", json!({}))["data"]["handle"].clone();
    let subscription =
        call("events.subscribe", json!({"handle": bus}))["data"]["subscription"].clone();
    let bus_text = bus.to_string();
    call_raw(
        "events.publish",
        &format!(r#"{{"handle": {bus_text}, "topic": "n", "payload": {{"n": 9007199254740993}}}}"#),
    );
    let polled = call("events.poll", json!({"subscription": subscription}));
    let message = polled["data"]["messages"][0].as_str().unwrap_or_default();
    let exact = message.contains("9007199254740993");
    let nan = call_raw(
        "events.publish",
        &format!(r#"{{"handle": {bus_text}, "topic": "n", "payload": {{"n": NaN}}}}"#),
    );
    call("handle.close", json!({"handle": bus}));
    json!({
        "big_integer_exact": exact,
        "nan": {"code": nan["code"], "message": nan["error"]},
    })
}
