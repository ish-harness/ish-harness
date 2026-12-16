//! `ish_ffi_agent_*_completion_v2`: policy, lifecycle and model handlers through the completion mode,
//! plus `model.generate` and the cancellation-token getter.

use super::c_api::*;
use super::completion::*;
use super::{ish_ffi_free, ish_invoke_json};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::raw::{c_char, c_void};
use std::time::Duration;

static NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn envelope(response: *mut c_char) -> Value {
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap()
}

/// Answers every request from a fresh thread: a model call with a ModelResponse, a policy decision
/// with `allow`, and a lifecycle event with `null` (no change).
unsafe extern "C" fn answer(id: u64, name: *const c_char, _args: *const c_char, _: *mut c_void) {
    if id == 0 {
        return;
    }
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    NAMES.lock().push(name.clone());
    std::thread::spawn(move || {
        let result = match name.as_str() {
            "__ish_model" => c"{\"content\":\"from host model\",\"tool_calls\":[]}",
            "__ish_policy_decision" => c"true",
            "__ish_lifecycle" => c"null",
            _ => c"{}",
        };
        assert_eq!(
            unsafe { ish_ffi_callback_complete(id, result.as_ptr()) },
            COMPLETION_OK
        );
    });
}

fn payload() -> CString {
    CString::new(
        json!({
            "agent_name": "v2",
            "system_prompt": "s",
            "user_prompt": "p",
            "model": {"provider": "openai_chat", "name": "fixture",
                      "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"},
        })
        .to_string(),
    )
    .unwrap()
}

#[test]
fn model_and_lifecycle_handlers_are_served_through_notify() {
    NAMES.lock().clear();
    let payload = payload();
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            HANDLER_MODEL | HANDLER_LIFECYCLE | HANDLER_POLICY_DECISION,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    assert!(out.to_string().contains("from host model"), "{out}");
    let names = NAMES.lock().clone();
    assert!(names.iter().any(|name| name == "__ish_model"), "{names:?}");
    assert!(
        names.iter().any(|name| name == "__ish_lifecycle"),
        "{names:?}"
    );
}

#[test]
fn without_the_model_bit_the_provider_is_used() {
    let payload = payload();
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            0,
        )
    });
    assert_eq!(out["ok"], false, "{out}");
    assert!(!out.to_string().contains("from host model"), "{out}");
}

#[test]
fn unknown_handler_bits_and_a_missing_notify_are_errors() {
    let payload = payload();
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            64,
        )
    });
    assert_eq!(out["ok"], false);
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            None,
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            4,
        )
    });
    assert_eq!(out["ok"], false);
    let out = envelope(unsafe {
        ish_ffi_agent_stream_completion_v2(
            payload.as_ptr(),
            None,
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            4,
        )
    });
    assert_eq!(out["ok"], false);
}

#[test]
fn the_cancellation_token_reports_cancellation() {
    unsafe {
        assert_eq!(ish_ffi_cancellation_token_is_cancelled(std::ptr::null()), 0);
        let token = ish_ffi_cancellation_token_new();
        assert_eq!(ish_ffi_cancellation_token_is_cancelled(token), 0);
        ish_ffi_cancellation_token_cancel(token);
        assert_eq!(ish_ffi_cancellation_token_is_cancelled(token), 1);
        ish_ffi_cancellation_token_free(token);
        let failed = ish_ffi_cancellation_token_new();
        ish_ffi_cancellation_token_fail(failed, c"boom".as_ptr());
        assert_eq!(ish_ffi_cancellation_token_is_cancelled(failed), 1);
        ish_ffi_cancellation_token_free(failed);
    }
}

#[test]
fn the_cancellation_token_id_reports_the_state_rust_holds() {
    assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(0), 0);
    let id = ish_ffi_cancellation_token_create();
    assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(id), 0);
    assert_eq!(ish_ffi_cancellation_token_cancel_id(id), 0);
    assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(id), 1);
    let failed = ish_ffi_cancellation_token_create();
    unsafe { ish_ffi_cancellation_token_fail_id(failed, c"boom".as_ptr()) };
    assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(failed), 1);
    assert_eq!(ish_ffi_cancellation_token_release(id), 0);
    ish_ffi_cancellation_token_release(failed);
    assert_eq!(
        ish_ffi_cancellation_token_is_cancelled_id(id),
        0,
        "a released id reads as not cancelled"
    );
    assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(u64::MAX), 0);
}

#[test]
fn the_live_token_count_follows_create_and_release() {
    let a = ish_ffi_cancellation_token_create();
    let b = ish_ffi_cancellation_token_create();
    // Other tests create tokens too, so the count is read as an ordering of the ids this test owns.
    assert!(ish_ffi_cancellation_token_live_count() >= 2);
    assert_eq!(ish_ffi_cancellation_token_release(a), 0);
    assert_eq!(ish_ffi_cancellation_token_release(b), 0);
    assert_eq!(ish_ffi_cancellation_token_release(b), TOKEN_UNKNOWN);
}

#[test]
fn model_generate_returns_one_raw_completion() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request).into_owned();
            if read == 0 {
                break;
            }
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if body.len() >= length {
                    break;
                }
            }
        }
        let body = json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "raw reply"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        })
        .to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    });
    let request = json!({
        "model": {"provider": "openai_chat", "name": "fixture",
                  "base_url": format!("http://{address}/v1"), "api_key": "fixture"},
        "messages": [{"role": "user", "content": "hello"}],
    });
    let response: Value =
        serde_json::from_str(&ish_invoke_json("model.generate", &request.to_string())).unwrap();
    let _ = server.join();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["content"], "raw reply", "{response}");
    assert_eq!(response["data"]["prompt_tokens"], 3, "{response}");

    let bad: Value = serde_json::from_str(&ish_invoke_json(
        "model.generate",
        &json!({"model": {"provider": "nope"}, "messages": []}).to_string(),
    ))
    .unwrap();
    assert_eq!(bad["ok"], false);
}

static SEEN: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

/// Records every request and completes the real ones (id > 0) from a fresh thread with `{"ok":1}`.
unsafe extern "C" fn record_and_complete(
    id: u64,
    name: *const c_char,
    _args: *const c_char,
    _: *mut c_void,
) {
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    SEEN.lock().push((id, name));
    if id != 0 {
        std::thread::spawn(move || {
            assert_eq!(
                unsafe { ish_ffi_callback_complete(id, c"{\"ok\":1}".as_ptr()) },
                COMPLETION_OK
            );
        });
    }
}

fn invoke(op: &str, args: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap()
}

#[test]
fn a_callback_step_and_a_graph_run_through_notify() {
    let created = invoke("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let request = CString::new(
        json!({"handle": handle, "workflow_id": "wf_v2", "step_name": "fetch",
               "step_key": "k1", "input": {"x": 1}})
        .to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_workflow_callback_step_run_completion(
            request.as_ptr(),
            Some(record_and_complete),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    assert!(out.to_string().contains("\"ok\":1"), "{out}");
    assert!(SEEN.lock().iter().any(|(_, name)| name == "fetch"));

    let graph = json!({
        "handle": handle, "workflow_id": "wf_graph", "initial_state": {"n": 0},
        "graph": {"entry": "a", "max_steps": 5, "nodes": [{"id": "a", "handler": "step_a"}], "edges": {"a": ["END"]}},
    });
    let request = CString::new(graph.to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_workflow_graph_run_completion(
            request.as_ptr(),
            Some(record_and_complete),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    assert!(SEEN.lock().iter().any(|(_, name)| name == "step_a"));

    let out = envelope(unsafe {
        ish_ffi_workflow_callback_step_run_completion(
            request.as_ptr(),
            None,
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["ok"], false);
}

#[test]
fn a_connector_serves_storage_requests_through_notify_and_reports_its_close() {
    let options = CString::new(json!({"mode": "DiskSync"}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(record_and_complete),
            std::ptr::null_mut(),
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    let started = invoke(
        "persistence.trace.start",
        json!({"handle": handle, "trace_id": "tr_v2", "agent_name": "a", "input_prompt": "p"}),
    );
    assert_eq!(started["ok"], true, "{started}");
    let flushed = invoke("persistence.flush", json!({"handle": handle}));
    assert_eq!(flushed["ok"], true, "{flushed}");
    assert!(
        SEEN.lock().iter().any(|(_, name)| name == "__ish_storage"),
        "{:?}",
        SEEN.lock()
    );
    let closed = invoke("handle.close", json!({"handle": handle}));
    assert_eq!(closed["ok"], true, "{closed}");
    assert!(
        SEEN.lock()
            .iter()
            .any(|(id, name)| *id == 0 && name == "__ish_storage_closed"),
        "{:?}",
        SEEN.lock()
    );
}

unsafe extern "C" fn fail_storage(
    id: u64,
    _name: *const c_char,
    _args: *const c_char,
    _: *mut c_void,
) {
    if id != 0 {
        std::thread::spawn(move || {
            assert_eq!(
                unsafe {
                    ish_ffi_callback_fail(
                        id,
                        c"must run synchronously on the running asyncio event-loop thread".as_ptr(),
                    )
                },
                COMPLETION_OK
            );
        });
    }
}

#[test]
fn a_failing_storage_callback_surfaces_the_host_failure_text() {
    let options = CString::new(json!({"mode": "DiskSync"}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(fail_storage),
            std::ptr::null_mut(),
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    let _ = invoke(
        "persistence.trace.start",
        json!({"handle": handle, "trace_id": "tr_fail", "agent_name": "a", "input_prompt": "p"}),
    );
    let listed = invoke("persistence.trace.list", json!({"handle": handle}));
    assert_eq!(listed["ok"], false, "{listed}");
    let text = listed.to_string();
    assert!(
        text.contains("synchronously on the running asyncio event-loop thread"),
        "{text}"
    );
    assert!(!text.contains("failed with status"), "{text}");
    let _ = invoke("handle.close", json!({"handle": handle}));
}

#[test]
fn connector_options_and_persistence_arguments_fail_with_invalid_argument() {
    for options in [
        json!({"capacity": -1}),
        json!({"mode": "Bogus"}),
        json!({"overflow_policy": "Bogus"}),
    ] {
        let options = CString::new(options.to_string()).unwrap();
        let out = envelope(unsafe {
            ish_ffi_persistence_open_connector_completion(
                options.as_ptr(),
                Some(record_and_complete),
                std::ptr::null_mut(),
                0,
            )
        });
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["code"], "invalid_argument", "{out}");
    }
    let bad_capacity = invoke("persistence.create", json!({"capacity": -1}));
    assert_eq!(bad_capacity["code"], "invalid_argument", "{bad_capacity}");
    assert_eq!(
        bad_capacity["error"], "capacity must be a non-negative integer in range",
        "{bad_capacity}"
    );
    let bad_mode = invoke("persistence.create", json!({"mode": "Bogus"}));
    assert_eq!(bad_mode["code"], "invalid_argument", "{bad_mode}");
    assert_eq!(bad_mode["error"], "unsupported persistence mode 'Bogus'");
    let bad_policy = invoke("persistence.create", json!({"overflow_policy": "Nope"}));
    assert_eq!(bad_policy["error"], "unsupported overflow policy 'Nope'");
    let created = invoke("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    for op in ["persistence.trace.list", "persistence.workflow.list"] {
        let out = invoke(op, json!({"handle": handle, "limit": -1}));
        assert_eq!(out["code"], "invalid_argument", "{out}");
        assert_eq!(
            out["error"],
            "limit must be a non-negative integer in range"
        );
    }
    let out = invoke("eval.run.list", json!({"handle": handle, "limit": 0}));
    assert_eq!(out["code"], "invalid_argument", "{out}");
    let out = invoke("eval.run.list", json!({"handle": handle, "limit": "x"}));
    assert_eq!(out["code"], "invalid_argument", "{out}");
}

#[test]
fn a_workflow_sequence_runs_through_notify() {
    let created = invoke("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let request = CString::new(
        json!({
            "handle": handle, "workflow_id": "wf_seq", "initial_state": {"n": 0},
            "steps": [
                {"name": "one", "handler_id": "h_one", "durable": true},
                {"name": "two", "handler_id": "h_two", "durable": false},
            ],
        })
        .to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_workflow_sequence_run_completion(
            request.as_ptr(),
            Some(record_and_complete),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    let seen: Vec<String> = SEEN.lock().iter().map(|(_, name)| name.clone()).collect();
    let steps: Vec<&String> = seen.iter().filter(|name| name.starts_with("h_")).collect();
    assert_eq!(steps, ["h_one", "h_two"], "{out}");
    let bad = CString::new(json!({"handle": handle, "workflow_id": "w"}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_workflow_sequence_run_completion(
            bad.as_ptr(),
            Some(record_and_complete),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["ok"], false);
}

#[test]
fn a_sequence_paused_for_approval_raises_only_on_request() {
    let created = invoke("persistence.create", json!({"mode": "Memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let run = |workflow_id: &str, raise: Value| {
        let mut request = json!({
            "handle": handle, "workflow_id": workflow_id, "initial_state": {"n": 0},
            "steps": [{"name": "gate", "handler_id": "h_gate", "durable": true,
                       "requires_approval": true}],
        });
        if !raise.is_null() {
            request["raise_on_pending_approval"] = raise;
        }
        let request = CString::new(request.to_string()).unwrap();
        envelope(unsafe {
            ish_ffi_workflow_sequence_run_completion(
                request.as_ptr(),
                Some(record_and_complete),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
            )
        })
    };
    let pending = run("wf_gate_default", Value::Null);
    assert_eq!(pending["data"]["status"], "pending_approval", "{pending}");
    let raised = run("wf_gate_raise", json!(true));
    assert_eq!(raised["ok"], false, "{raised}");
    assert_eq!(raised["code"], "approval_required", "{raised}");
    assert_eq!(
        raised["error"],
        "Approval required: Workflow step 'gate' requires manual approval."
    );
    let details = &raised["details"];
    assert_eq!(details["kind"], "approval_required");
    assert_eq!(details["step_name"], "gate");
    assert_eq!(details["state"], json!({"n": 0}));
    assert!(details["snapshot_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(details["action"]["name"], "gate");
    let wrong = run("wf_gate_wrong", json!("yes"));
    assert_eq!(wrong["code"], "invalid_type", "{wrong}");
}

/// Forwards every request to `answer` and sends the `__ish_done` response through the channel that
/// `user_data` points at.
unsafe extern "C" fn answer_until_done(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
        assert_eq!(id, 0);
        let done = &*(user_data as *const std::sync::Mutex<std::sync::mpsc::Sender<String>>);
        let text = CStr::from_ptr(args).to_string_lossy().into_owned();
        done.lock().unwrap().send(text).unwrap();
    } else {
        answer(id, name, args, user_data);
    }
}

/// `user_data` for `answer_until_done`. The `__ish_done` notification wakes the test through the
/// channel and then returns into Rust, still holding the sender's mutex guard. The test may finish
/// (and its thread stack be freed or reused) before the guard is released, so the state must
/// outlive the test: it is leaked instead of living on the test's stack.
fn done_user_data(sender: std::sync::mpsc::Sender<String>) -> *mut c_void {
    let done: &'static std::sync::Mutex<std::sync::mpsc::Sender<String>> =
        Box::leak(Box::new(std::sync::Mutex::new(sender)));
    done as *const _ as *mut c_void
}

#[test]
fn a_spawned_call_returns_at_once_and_reports_its_response_through_notify() {
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let user = done_user_data(sender);
    let spawn = |entry: &std::ffi::CStr, payload: &CString| unsafe {
        ish_ffi_spawn_completion(
            entry.as_ptr(),
            payload.as_ptr(),
            None,
            Some(answer_until_done),
            user,
            0,
            0,
            HANDLER_MODEL,
        )
    };
    let wait = || -> Value {
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap()
    };
    let runs = 4;
    for _ in 0..runs {
        assert_eq!(spawn(c"ish_ffi_agent_run_completion_v2", &payload()), 0);
    }
    for _ in 0..runs {
        let out = wait();
        assert_eq!(out["ok"], true, "{out}");
        assert!(out.to_string().contains("from host model"), "{out}");
    }
    let call = CString::new(
        json!({"operation": "model.cacheable_text", "payload": {"content": "hi"}}).to_string(),
    )
    .unwrap();
    assert_eq!(spawn(c"ish_ffi_call", &call), 0);
    assert_eq!(wait()["data"]["block"]["text"], "hi");
    let bad = CString::new("{}").unwrap();
    assert_eq!(spawn(c"ish_ffi_call", &bad), 0);
    assert_eq!(wait()["ok"], false);
    assert_eq!(spawn(c"ish_ffi_free", &payload()), 1);
    let status = unsafe {
        ish_ffi_spawn_completion(
            std::ptr::null(),
            std::ptr::null(),
            None,
            Some(answer_until_done),
            user,
            0,
            0,
            0,
        )
    };
    assert_eq!(status, COMPLETION_INVALID_ARGUMENT);
    assert!(
        receiver.try_recv().is_err(),
        "a refused spawn never notifies"
    );
}

#[test]
fn token_ids_are_checked_and_a_spawned_call_holds_its_token() {
    assert_eq!(ish_ffi_cancellation_token_cancel_id(0), TOKEN_INVALID);
    assert_eq!(ish_ffi_cancellation_token_release(0), TOKEN_INVALID);
    assert_eq!(
        ish_ffi_cancellation_token_cancel_id(u64::MAX),
        TOKEN_UNKNOWN
    );
    assert_eq!(
        unsafe { ish_ffi_cancellation_token_fail_id(123_456_789, std::ptr::null()) },
        TOKEN_UNKNOWN
    );
    let id = ish_ffi_cancellation_token_create();
    assert_ne!(id, 0);
    assert_eq!(ish_ffi_cancellation_token_cancel_id(id), 0);
    assert_eq!(ish_ffi_cancellation_token_release(id), 0);
    assert_eq!(ish_ffi_cancellation_token_release(id), TOKEN_UNKNOWN);
    assert_eq!(ish_ffi_cancellation_token_cancel_id(id), TOKEN_UNKNOWN);

    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let user = done_user_data(sender);
    let payload = payload();
    let spawn = |token: u64| unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(answer_until_done),
            user,
            token,
            0,
            HANDLER_MODEL,
        )
    };
    assert_eq!(spawn(id), 2, "a released id is refused");
    let live = ish_ffi_cancellation_token_create();
    assert_eq!(ish_ffi_cancellation_token_cancel_id(live), 0);
    assert_eq!(spawn(live), 0);
    assert_eq!(ish_ffi_cancellation_token_release(live), 0); // the run still holds the token
    let out: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
    assert_eq!(out["code"], "stream_cancelled", "{out}");
}

/// Notices and requests of one completion fleet, in arrival order: (id, name, args).
type FleetLog = Mutex<Vec<(u64, String, Value)>>;

/// Completes a `fast` job with `"done:<prompt>"` from a fresh thread; leaves `slow` jobs pending
/// until their `__ish_cancel` notice, which the host answers by failing the request (as an SDK host
/// does once the cancelled handler returns).
unsafe extern "C" fn fleet_notify(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user: *mut c_void,
) {
    let log = &*(user as *const FleetLog);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let args: Value = serde_json::from_str(&CStr::from_ptr(args).to_string_lossy()).unwrap();
    log.lock().push((id, name.clone(), args.clone()));
    if id == 0 && name == "__ish_cancel" {
        let request = args["id"].as_u64().unwrap();
        std::thread::spawn(move || {
            let error = CString::new("handler cancelled").unwrap();
            unsafe { ish_ffi_callback_fail(request, error.as_ptr()) };
        });
    }
    if id != 0 && name == "fast" {
        let result =
            CString::new(json!(format!("done:{}", args["prompt"].as_str().unwrap())).to_string())
                .unwrap();
        std::thread::spawn(move || {
            assert_eq!(
                unsafe { ish_ffi_callback_complete(id, result.as_ptr()) },
                COMPLETION_OK
            );
        });
    }
}

#[test]
fn a_completion_fleet_runs_jobs_through_notify_cancels_their_requests_and_reports_its_close() {
    let log: &'static FleetLog = Box::leak(Box::new(Mutex::new(Vec::new())));
    let user = log as *const FleetLog as *mut c_void;
    let options = CString::new(json!({"subagents": ["fast", "slow"]}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_async_jobs_open_fleet_completion(options.as_ptr(), Some(fleet_notify), user, 0)
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();

    let launched = invoke(
        "async_fleet.launch",
        json!({"handle": handle, "subagent_name": "fast", "prompt": "p1"}),
    );
    let fast = launched["data"]["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let drained = invoke(
        "async_fleet.drain",
        json!({"handle": handle, "timeout_seconds": 10}),
    );
    assert_eq!(drained["data"]["idle"], true, "{drained}");
    let job = invoke("async_fleet.get", json!({"handle": handle, "job_id": fast}));
    assert_eq!(job["data"]["job"]["status"], "completed", "{job}");
    assert_eq!(job["data"]["job"]["result"], "done:p1", "{job}");

    let launched = invoke(
        "async_fleet.launch",
        json!({"handle": handle, "subagent_name": "slow", "prompt": "p2"}),
    );
    let slow = launched["data"]["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let request = (0..400)
        .find_map(|_| {
            let id = log
                .lock()
                .iter()
                .find(|(id, name, _)| *id != 0 && name == "slow")
                .map(|e| e.0);
            if id.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            id
        })
        .expect("the slow job is requested");
    let cancelled = invoke(
        "async_fleet.cancel",
        json!({"handle": handle, "job_id": slow}),
    );
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    let drained = invoke(
        "async_fleet.drain",
        json!({"handle": handle, "timeout_seconds": 10}),
    );
    assert_eq!(drained["data"]["idle"], true, "{drained}");
    let job = invoke("async_fleet.get", json!({"handle": handle, "job_id": slow}));
    assert_eq!(job["data"]["job"]["status"], "cancelled", "{job}");
    assert!(
        log.lock()
            .iter()
            .any(|(id, name, args)| *id == 0 && name == "__ish_cancel" && args["id"] == request),
        "{:?}",
        log.lock()
    );
    assert!(!log
        .lock()
        .iter()
        .any(|(id, name, _)| *id != 0 && name == "__ish_cancel"));

    let closed = invoke("async_fleet.close", json!({"handle": handle}));
    assert_eq!(closed["ok"], true, "{closed}");
    let notices = log
        .lock()
        .iter()
        .filter(|(id, name, _)| *id == 0 && name == "__ish_fleet_closed")
        .count();
    assert_eq!(notices, 1, "{:?}", log.lock());

    let bad = CString::new("[]").unwrap();
    let before = log.lock().len();
    let out = envelope(unsafe {
        ish_ffi_async_jobs_open_fleet_completion(bad.as_ptr(), Some(fleet_notify), user, 0)
    });
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(log.lock().len(), before, "a failed open sends no notice");
    let out = envelope(unsafe {
        ish_ffi_async_jobs_open_fleet_completion(options.as_ptr(), None, user, 0)
    });
    assert_eq!(out["ok"], false, "{out}");
}

/// The `__ish_cancel` notices [`reject_kind`] received: a refused request is finished on Rust's side, so none.
static REJECT_KIND_CANCELS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Rejects every request of `user_data`'s kind as an async handler in a blocking call, and answers the rest.
unsafe extern "C" fn reject_kind(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    if id == 0 {
        if CStr::from_ptr(name).to_bytes() == b"__ish_cancel" {
            let args = CStr::from_ptr(args).to_string_lossy().into_owned();
            REJECT_KIND_CANCELS.lock().push(args);
        }
        return;
    }
    let kind = CStr::from_ptr(user_data as *const c_char)
        .to_string_lossy()
        .into_owned();
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    std::thread::spawn(move || {
        if name == kind {
            assert_eq!(ish_ffi_callback_reject_async(id), COMPLETION_OK);
            assert_eq!(
                ish_ffi_callback_reject_async(id),
                COMPLETION_ALREADY_COMPLETED
            );
            return;
        }
        let result = match name.as_str() {
            "__ish_model" => c"{\"content\":\"from host model\",\"tool_calls\":[]}",
            "__ish_policy_decision" => c"true",
            "__ish_lifecycle" => c"null",
            _ => c"{}",
        };
        unsafe { ish_ffi_callback_complete(id, result.as_ptr()) };
    });
}

#[test]
fn a_handler_rejected_as_async_in_a_blocking_call_ends_the_run_with_its_code() {
    assert_eq!(
        ish_ffi_callback_reject_async(u64::MAX),
        COMPLETION_UNKNOWN_ID
    );
    for kind in [c"__ish_model", c"__ish_lifecycle"] {
        let payload = payload();
        let out = envelope(unsafe {
            ish_ffi_agent_run_completion_v2(
                payload.as_ptr(),
                Some(reject_kind),
                kind.as_ptr() as *mut c_void,
                std::ptr::null(),
                0,
                HANDLER_MODEL | HANDLER_LIFECYCLE,
            )
        });
        assert_eq!(out["ok"], false, "{kind:?} {out}");
        assert_eq!(out["code"], "async_handler_in_sync_call", "{kind:?} {out}");
    }
    // Rust ends a refused request with its own internal cancellation: the host is not told to cancel it (the handler
    // still pending keeps its token, and the caller's token is never cancelled by the refusal).
    assert!(
        REJECT_KIND_CANCELS.lock().is_empty(),
        "{:?}",
        REJECT_KIND_CANCELS.lock()
    );
}

static FANOUT_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static FANOUT_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Serves each handler request from its own thread for 40 ms, counting how many run at once.
unsafe extern "C" fn overlap_counter(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    use std::sync::atomic::Ordering::SeqCst;
    if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
        answer_until_done(id, name, args, user_data);
    } else if id != 0 {
        let now = FANOUT_RUNNING.fetch_add(1, SeqCst) + 1;
        FANOUT_PEAK.fetch_max(now, SeqCst);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            FANOUT_RUNNING.fetch_sub(1, SeqCst);
            assert_eq!(
                unsafe { ish_ffi_callback_complete(id, c"{\"ok\":1}".as_ptr()) },
                COMPLETION_OK
            );
        });
    }
}

/// The most handlers of a four-way fan-out that ran at once, started with `mask`.
fn fan_out_peak(mask: u32) -> usize {
    use std::sync::atomic::Ordering::SeqCst;
    FANOUT_RUNNING.store(0, SeqCst);
    FANOUT_PEAK.store(0, SeqCst);
    let handle = invoke("persistence.create", json!({"mode": "Memory"}))["data"]["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let request = CString::new(
        json!({"handle": handle, "workflow_id": "wf_fan", "initial_state": {"items": [1, 2, 3, 4]},
               "graph": {"entry": "map", "max_steps": 5, "edges": {"map": ["END"]},
                         "nodes": [{"id": "map", "kind": "map_fan_out", "handler": "item",
                                    "items_path": "items", "output_key": "mapped", "max_concurrency": 4}]}})
        .to_string(),
    )
    .unwrap();
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_workflow_graph_run_completion".as_ptr(),
            request.as_ptr(),
            None,
            Some(overlap_counter),
            done_user_data(sender),
            0,
            0,
            mask,
        )
    };
    assert_eq!(status, 0);
    let out: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
    assert_eq!(out["ok"], true, "{out}");
    FANOUT_PEAK.load(SeqCst)
}

#[test]
fn a_blocking_call_serves_one_handler_at_a_time_and_an_asynchronous_call_is_not_bounded_by_rust() {
    // The two runs share the counters, so one test runs both in sequence.
    assert_eq!(BLOCKING_HANDLER_BOUND, 1);
    assert_eq!(fan_out_peak(SPAWN_BLOCKING_CALL), 1);
    assert!(
        fan_out_peak(0) > 1,
        "an asynchronous call serves its handlers concurrently"
    );
}
