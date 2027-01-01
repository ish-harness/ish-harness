//! `ish_ffi_agent_*_completion_v2`: policy, lifecycle and model handlers through the completion mode,
//! plus `model.generate` and the cancellation-token getter.

use super::c_api::*;
use super::completion::*;
use super::{ish_ffi_free, ish_invoke_json, IshCompletionCallback};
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
            "name": "v2",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "fixture",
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
fn an_async_model_handler_is_served_like_a_model_handler() {
    let payload = payload();
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            HANDLER_ASYNC_MODEL,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    assert!(out.to_string().contains("from host model"), "{out}");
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
            128,
        )
    });
    assert_eq!(out["ok"], false, "{out}");
    assert!(
        out.to_string().contains("unknown completion handler bits"),
        "{out}"
    );
    // A run takes one model handler: the bits of model_handler and async_model_handler together are refused.
    let both = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            HANDLER_MODEL | HANDLER_ASYNC_MODEL,
        )
    });
    assert_eq!(both["ok"], false);
    assert_eq!(both["code"], "invalid_argument");
    assert!(
        both["error"]
            .as_str()
            .unwrap()
            .contains("async_model_handler"),
        "{both}"
    );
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
    assert_eq!(out["ok"], false, "{out}");
    assert!(
        out.to_string().contains("completion callback is required"),
        "{out}"
    );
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
    // Other tests create tokens too, far fewer than these: the count follows these ones.
    let own: Vec<_> = (0..1000)
        .map(|_| ish_ffi_cancellation_token_create())
        .collect();
    assert!(ish_ffi_cancellation_token_live_count() >= 1000);
    for token in &own {
        assert_eq!(ish_ffi_cancellation_token_release(*token), 0);
    }
    assert!(ish_ffi_cancellation_token_live_count() < 1000);
    assert_eq!(ish_ffi_cancellation_token_release(own[0]), TOKEN_UNKNOWN);
}

#[test]
fn a_model_call_that_runs_out_its_timeout_fails_as_a_run_does() {
    // Accepts the request and never answers it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let request = json!({
        "model_config": {"provider": "openai_chat", "name": "fixture",
                  "base_url": format!("http://{address}/v1"), "api_key": "fixture"},
        "prompt": "hello",
        "timeout": 0.5,
    });
    let response: Value =
        serde_json::from_str(&ish_invoke_json("model.generate", &request.to_string())).unwrap();
    assert_eq!(response["code"], "model_failure", "{response}");
    assert_eq!(response["details"]["kind"], "model_failure", "{response}");
    drop(listener);
}

#[test]
fn model_generate_returns_one_raw_completion() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // Never wait forever for a client that failed before it connected.
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        };
        stream.set_nonblocking(false).unwrap();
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
        let _ = stream.write_all(super::sse_fixtures::chat_reply("raw reply", 3, 2).as_bytes());
    });
    let request = json!({
        "model_config": {"provider": "openai_chat", "name": "fixture",
                  "base_url": format!("http://{address}/v1"), "api_key": "fixture"},
        "prompt": "hello",
    });
    let response: Value =
        serde_json::from_str(&ish_invoke_json("model.generate", &request.to_string())).unwrap();
    if response["ok"] != true {
        // The request never reached the fixture server: release it before reporting.
        let _ = std::net::TcpStream::connect(address);
    }
    let _ = server.join();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["content"], "raw reply", "{response}");
    assert_eq!(response["data"]["prompt_tokens"], 3, "{response}");

    let bad: Value = serde_json::from_str(&ish_invoke_json(
        "model.generate",
        &json!({"model_config": {"provider": "nope"}, "prompt": "x"}).to_string(),
    ))
    .unwrap();
    assert_eq!(bad["ok"], false);
    let both: Value = serde_json::from_str(&ish_invoke_json(
        "model.generate",
        &json!({"model": "gpt-4o", "model_config": {}, "prompt": "x"}).to_string(),
    ))
    .unwrap();
    assert_eq!(both["code"], "invalid_argument");
    assert!(both["error"].as_str().unwrap().contains("both"), "{both}");
}

static SEEN: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
/// The `op` of every storage request [`record_and_complete`] answered.
static STORED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The `user_data` of every storage close reported to [`record_and_complete`]: the tests share the callback.
static CLOSED_STORES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Records every request and completes the real ones (id > 0) from a fresh thread: a storage request with what
/// `schemas/host-callbacks.json` has its operation answer (a store that is empty and takes every write), any other
/// with `{"ok":1}`.
unsafe extern "C" fn record_and_complete(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    if id == 0 && name == "__ish_storage_closed" {
        CLOSED_STORES.lock().push(user_data as usize);
    }
    let answer = if id != 0 && name == "__ish_storage" {
        let request: Value = serde_json::from_str(&CStr::from_ptr(args).to_string_lossy()).unwrap();
        let op = request["op"].as_str().unwrap().to_owned();
        STORED.lock().push(op.clone());
        match op.as_str() {
            "put_if" | "delete" => c"true",
            "query" | "scan" => c"[]",
            _ => c"null",
        }
    } else {
        c"{\"ok\":1}"
    };
    SEEN.lock().push((id, name));
    if id != 0 {
        std::thread::spawn(move || {
            assert_eq!(
                unsafe { ish_ffi_callback_complete(id, answer.as_ptr()) },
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
    let created = invoke("persistence.create", json!({"mode": "memory"}));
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
        "graph_handle": crate::ffi::workflow_graph::test_graph_handle(&json!({"entry": "a", "max_steps": 5, "nodes": [{"id": "a", "handler": "step_a"}], "edges": {"a": ["END"]}})),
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
fn a_cancelled_graph_run_does_not_wait_for_the_running_step() {
    static NAMES: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
    /// Cancels the run from its step, which is never completed.
    unsafe extern "C" fn cancel_and_never_complete(
        _: u64,
        name: *const c_char,
        _: *const c_char,
        token: *mut c_void,
    ) {
        let name = CStr::from_ptr(name).to_string_lossy().into_owned();
        if name == "step_a" {
            ish_ffi_cancellation_token_cancel(token.cast());
        }
        NAMES.lock().push(name);
    }
    let created = invoke("persistence.create", json!({"mode": "memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let graph = json!({
        "handle": handle, "workflow_id": "wf_graph_cancel", "initial_state": {},
        "graph_handle": crate::ffi::workflow_graph::test_graph_handle(&json!({"entry": "a", "max_steps": 5, "nodes": [{"id": "a", "handler": "step_a"}], "edges": {"a": ["END"]}})),
    });
    let request = CString::new(graph.to_string()).unwrap();
    let token = ish_ffi_cancellation_token_new();
    let out = envelope(unsafe {
        ish_ffi_workflow_graph_run_completion(
            request.as_ptr(),
            Some(cancel_and_never_complete),
            token.cast(),
            token,
            0,
        )
    });
    unsafe { ish_ffi_cancellation_token_free(token) };
    assert_eq!(out["error"], "workflow graph cancelled", "{out}");
    assert_eq!(out["code"], "stream_cancelled", "{out}");
    assert_eq!(*NAMES.lock(), ["step_a", "__ish_cancel"]);
}

#[test]
fn a_connector_serves_storage_requests_through_notify_and_reports_its_close() {
    let options = CString::new(json!({"mode": "disk_sync"}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(record_and_complete),
            0xC105_usize as *mut c_void,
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
    assert!(
        STORED.lock().iter().any(|op| op == "put_if"),
        "{:?}",
        STORED.lock()
    );
    let closed = invoke("handle.close", json!({"handle": handle}));
    assert_eq!(closed["ok"], true, "{closed}");
    assert!(CLOSED_STORES.lock().contains(&0xC105), "{:?}", SEEN.lock());
}

/// Closing the store ends what its session serves: no later call needs that pair of `notify` and `user_data` for it.
#[test]
fn a_closed_connector_is_served_by_its_session_no_longer() {
    let user_data = 0x5107_usize;
    let options = CString::new(json!({"mode": "disk_sync"}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(record_and_complete),
            user_data as *mut c_void,
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    let host = (
        record_and_complete as IshCompletionCallback as usize,
        user_data,
    );
    assert!(super::uses::needed([&handle], host));
    let closed = invoke("handle.close", json!({"handle": handle}));
    assert_eq!(closed["ok"], true, "{closed}");
    assert!(!super::uses::needed([&handle], host));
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
    let options = CString::new(json!({"mode": "disk_sync"}).to_string()).unwrap();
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
    let created = invoke("persistence.create", json!({"mode": "memory"}));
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
    let created = invoke("persistence.create", json!({"mode": "memory"}));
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
    let created = invoke("persistence.create", json!({"mode": "memory"}));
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

/// The spawned `ish_ffi_call` reads its `{"operation", "payload"}` wrapper and leaves the payload the whole read depth:
/// it answers as the direct call does, at the deepest request and one level past it.
#[test]
fn a_spawned_call_reads_its_payload_as_deep_as_a_direct_one() {
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let user = done_user_data(sender);
    let read = super::abi_operation_schemas()["json_depth"]["read"]
        .as_u64()
        .unwrap() as usize;
    // the payload object is one level itself
    let payload = |levels: usize| {
        format!(
            r#"{{"x":{}{}}}"#,
            "[".repeat(levels - 1),
            "]".repeat(levels - 1)
        )
    };
    let token = ish_ffi_cancellation_token_create();
    for levels in [read, read + 1] {
        let body = CString::new(payload(levels)).unwrap();
        let direct = envelope(unsafe { ish_ffi_call(c"a2a.create".as_ptr(), body.as_ptr()) });
        let call = CString::new(format!(
            r#"{{"operation":"a2a.create","payload":{}}}"#,
            payload(levels)
        ))
        .unwrap();
        for token_id in [0, token] {
            let status = unsafe {
                ish_ffi_spawn_completion(
                    c"ish_ffi_call".as_ptr(),
                    call.as_ptr(),
                    None,
                    Some(answer_until_done),
                    user,
                    token_id,
                    0,
                    0,
                )
            };
            assert_eq!(status, 0);
            let spawned: Value =
                serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(30)).unwrap())
                    .unwrap();
            if levels == read {
                assert_eq!(spawned, direct);
                assert_eq!(spawned["code"], "invalid_argument", "{spawned}");
                assert_eq!(spawned["error"], "unknown option 'x'", "{spawned}");
            } else {
                assert_eq!(spawned["code"], "invalid_argument", "{spawned}");
                assert_eq!(direct["code"], "invalid_argument", "{direct}");
            }
        }
    }
    assert_eq!(ish_ffi_cancellation_token_release(token), 0);
}

#[test]
fn a_spawned_call_without_a_payload_takes_an_empty_one() {
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let user = done_user_data(sender);
    let call = CString::new(json!({"operation": "a2a.limits"}).to_string()).unwrap();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_call".as_ptr(),
            call.as_ptr(),
            None,
            Some(answer_until_done),
            user,
            0,
            0,
            0,
        )
    };
    assert_eq!(status, 0);
    let spawned: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
    let direct = envelope(unsafe { ish_ffi_call(c"a2a.limits".as_ptr(), std::ptr::null()) });
    assert_eq!(spawned["ok"], true, "{spawned}");
    assert_eq!(spawned, direct);
}

#[test]
fn a_release_sent_through_a_spawned_call_closes_an_unpinned_handle_at_once() {
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let user = done_user_data(sender);
    let spawn = |operation: &str, handle: &str| {
        let call = CString::new(
            json!({"operation": operation, "payload": {"handle": handle}}).to_string(),
        )
        .unwrap();
        let status = unsafe {
            ish_ffi_spawn_completion(
                c"ish_ffi_call".as_ptr(),
                call.as_ptr(),
                None,
                Some(answer_until_done),
                user,
                0,
                0,
                0,
            )
        };
        assert_eq!(status, 0);
        serde_json::from_str::<Value>(&receiver.recv_timeout(Duration::from_secs(30)).unwrap())
            .unwrap()
    };
    for operation in ["handle.release", "handle.close"] {
        let created: Value =
            serde_json::from_str(&ish_invoke_json("context.create", "{}")).unwrap();
        let context = created["data"]["handle"].as_str().unwrap().to_string();
        // The call that carries the release names the handle, and must not pin it itself.
        let answer = spawn(operation, &context);
        assert_eq!(answer["data"]["closed"], true, "{operation}: {answer}");
        assert!(!super::global_registry().contexts.contains_key(&context));
        assert_eq!(super::handles::pin_count(&context), 0);
    }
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
    // A token cancelled before the run starts returns a result with stop reason `cancelled`.
    assert_eq!(out["data"]["stop_reason"], "cancelled", "{out}");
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
    let request = (0..12_000)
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

/// The arguments of the `__ish_cancel` notices [`reject_kind`] received.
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
    // The function that answered later may still run: the host is told once for each refused request.
    let told: Vec<Value> = REJECT_KIND_CANCELS
        .lock()
        .iter()
        .map(|args| serde_json::from_str(args).unwrap())
        .collect();
    assert_eq!(told.len(), 2, "{told:?}");
    assert_ne!(told[0]["id"], told[1]["id"], "{told:?}");
}

static FANOUT_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static FANOUT_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Set for the blocking form of the fan-out, whose handlers never overlap.
static FANOUT_ONE_AT_A_TIME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn user_data_wants_one_at_a_time() -> bool {
    FANOUT_ONE_AT_A_TIME.load(std::sync::atomic::Ordering::SeqCst)
}

/// Serves each handler request from its own thread, counting how many run at once.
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
        let alone = user_data_wants_one_at_a_time();
        std::thread::spawn(move || {
            // Where handlers may overlap, each waits for a second one, with a generous limit; where they may
            // not, each stays a moment, in which a second one would be seen.
            let deadline =
                std::time::Instant::now() + Duration::from_secs(if alone { 0 } else { 20 });
            std::thread::sleep(Duration::from_millis(40));
            while FANOUT_PEAK.load(SeqCst) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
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
    FANOUT_ONE_AT_A_TIME.store(mask == SPAWN_BLOCKING_CALL, SeqCst);
    let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let request = CString::new(
        json!({"handle": handle, "workflow_id": "wf_fan", "initial_state": {"items": [1, 2, 3, 4]},
               "graph_handle": crate::ffi::workflow_graph::test_graph_handle(&json!({"entry": "map", "max_steps": 5, "edges": {"map": ["END"]},
                         "nodes": [{"id": "map", "kind": "map_fan_out", "handler": "item",
                                    "items_path": "items", "output_key": "mapped", "max_concurrency": 4}]}))})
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

/// A stream needs no host `on_event`: the host pulls the events with agent.stream.advance and then asks for the result.
#[test]
fn a_stream_without_on_event_is_pulled_to_the_end_and_has_a_result() {
    let call = |operation: &str, payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
    };
    let stream = call("agent.stream.open", json!({}))["data"]["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut request: Value = serde_json::from_str(payload().to_str().unwrap()).unwrap();
    request["stream_handle"] = json!(stream);
    // The stream takes the same agent definition as a run: the short form is expanded and the model string resolved alike.
    request["tools"] =
        json!([{"name": "t", "description": "d", "parameters": "city: string, days: integer?"}]);
    let payload = CString::new(request.to_string()).unwrap();
    let runner = std::thread::spawn(move || {
        envelope(unsafe {
            ish_ffi_agent_stream_completion_v2(
                payload.as_ptr(),
                None,
                Some(answer),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                HANDLER_MODEL,
            )
        })
    });
    let early = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(early["code"], "stream_not_finished", "{early}");
    let mut events = 0;
    loop {
        let page = call(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert_eq!(page["ok"], true, "{page}");
        if page["data"]["event"].is_null() {
            break;
        }
        events += 1;
    }
    assert!(events > 0);
    let outcome = runner.join().unwrap();
    assert_eq!(outcome["ok"], true, "{outcome}");
    let result = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["ok"], true, "{result}");
    assert!(
        result["data"]["content"]
            .as_str()
            .unwrap()
            .contains("from host model"),
        "{result}"
    );
    call("handle.close", json!({"handle": stream}));
}

/// The shape of a JSON value: object keys and the kinds of the leaves.
fn shape(value: &Value) -> Value {
    match value {
        Value::Object(members) => {
            Value::Object(members.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().take(1).map(shape).collect()),
        Value::Null => json!("null"),
        Value::Bool(_) => json!("bool"),
        Value::Number(_) => json!("number"),
        Value::String(_) => json!("string"),
    }
}

/// `agent.stream.result` is the response of the run it streams: the same type and shape as `agent.run`'s data.
#[test]
fn the_stream_result_has_the_shape_of_the_run_response() {
    let run = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload().as_ptr(),
            Some(answer),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            HANDLER_MODEL,
        )
    });
    assert_eq!(run["ok"], true, "{run}");
    let call = |operation: &str, payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
    };
    let stream = call("agent.stream.open", json!({}))["data"]["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut request: Value = serde_json::from_str(payload().to_str().unwrap()).unwrap();
    request["stream_handle"] = json!(stream);
    let request = CString::new(request.to_string()).unwrap();
    let runner = std::thread::spawn(move || {
        envelope(unsafe {
            ish_ffi_agent_stream_completion_v2(
                request.as_ptr(),
                None,
                Some(answer),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                HANDLER_MODEL,
            )
        })
    });
    while !call(
        "agent.stream.advance",
        crate::ffi::stream::behind(stream.clone()),
    )["data"]["event"]
        .is_null()
    {}
    let streamed_response = runner.join().unwrap();
    let result = call("agent.stream.result", json!({"stream": stream}));
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        shape(&result["data"]),
        shape(&run["data"]),
        "{result} vs {run}"
    );
    assert_eq!(shape(&streamed_response["data"]), shape(&run["data"]));
    assert!(
        result["data"]["content"].is_string() && result["data"].get("data").is_none(),
        "{result}"
    );
}

static CATALOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static FAIL_MODEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records the skill catalog handles the model request carries, then answers (or fails the model call when told to).
unsafe extern "C" fn record_catalog(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    _: *mut c_void,
) {
    if id == 0 {
        return;
    }
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let _ = args;
    if name == "__ish_model" {
        // The catalog of this test is the registered one that lists its skill.
        let handles: Vec<String> = crate::ffi::global_registry()
            .skills
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for handle in handles {
            let listed = ish_invoke_json("skills.list", &json!({"handle": handle}).to_string());
            let mut seen = CATALOGS.lock();
            if listed.contains("release-greeter") && !seen.contains(&handle) {
                seen.push(handle);
            }
        }
    }
    let fail = name == "__ish_model" && FAIL_MODEL.load(std::sync::atomic::Ordering::SeqCst);
    std::thread::spawn(move || unsafe {
        if fail {
            assert_eq!(
                ish_ffi_callback_fail(id, c"model down".as_ptr()),
                COMPLETION_OK
            );
        } else {
            let result = match name.as_str() {
                "__ish_model" => c"{\"content\":\"done\",\"tool_calls\":[]}",
                _ => c"{}",
            };
            assert_eq!(
                ish_ffi_callback_complete(id, result.as_ptr()),
                COMPLETION_OK
            );
        }
    });
}

/// The catalog a run builds from `skill_paths` is released when the run ends: run, spawned (async) run and stream, and a failing run.
#[test]
fn the_catalog_built_from_skill_paths_is_released_at_the_end_of_every_run() {
    let directory = std::env::temp_dir().join(format!("ish-skill-release-{}", std::process::id()));
    let skill = directory.join("release-greeter");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release-greeter\ndescription: Greets people.\n---\nSay hello.\n",
    )
    .unwrap();
    let base = || -> Value {
        let mut request: Value = serde_json::from_str(payload().to_str().unwrap()).unwrap();
        request["skill_paths"] = json!([directory.to_string_lossy()]);
        request
    };
    let released = |handle: &str| {
        let out: Value = serde_json::from_str(&ish_invoke_json(
            "skills.list",
            &json!({"handle": handle}).to_string(),
        ))
        .unwrap();
        out["ok"] == false
    };
    let take_seen = || -> String {
        let mut seen = CATALOGS.lock();
        assert_eq!(seen.len(), 1, "one catalog per run: {seen:?}");
        seen.pop().unwrap()
    };
    let run = |request: Value, stream: bool| -> Value {
        let payload = CString::new(request.to_string()).unwrap();
        envelope(unsafe {
            if stream {
                ish_ffi_agent_stream_completion_v2(
                    payload.as_ptr(),
                    None,
                    Some(record_catalog),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    HANDLER_MODEL,
                )
            } else {
                ish_ffi_agent_run_completion_v2(
                    payload.as_ptr(),
                    Some(record_catalog),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    HANDLER_MODEL,
                )
            }
        })
    };
    CATALOGS.lock().clear();
    FAIL_MODEL.store(false, std::sync::atomic::Ordering::SeqCst);

    // A run.
    assert_eq!(run(base(), false)["ok"], true);
    assert!(released(&take_seen()));

    // A spawned (async) run.
    let payload = CString::new(base().to_string()).unwrap();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(record_catalog),
            std::ptr::null_mut(),
            0,
            0,
            HANDLER_MODEL,
        )
    };
    assert_eq!(status, 0);
    let started = std::time::Instant::now();
    while CATALOGS.lock().is_empty() && started.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let handle = take_seen();
    let started = std::time::Instant::now();
    while !released(&handle) && started.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(released(&handle), "the spawned run released {handle}");

    // A stream.
    let stream = serde_json::from_str::<Value>(&ish_invoke_json("agent.stream.open", "{}"))
        .unwrap()["data"]["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut request = base();
    request["stream_handle"] = json!(stream);
    let runner = std::thread::spawn(move || run(request, true));
    loop {
        let page: Value = serde_json::from_str(&ish_invoke_json(
            "agent.stream.advance",
            &super::stream::behind(stream.as_str()).to_string(),
        ))
        .unwrap();
        if page["data"]["event"].is_null() {
            break;
        }
    }
    assert_eq!(runner.join().unwrap()["ok"], true);
    assert!(released(&take_seen()));

    // A run that fails (the host model call fails) releases it too.
    FAIL_MODEL.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(run(base(), false)["ok"], false);
    assert!(released(&take_seen()));
    FAIL_MODEL.store(false, std::sync::atomic::Ordering::SeqCst);
    std::fs::remove_dir_all(&directory).ok();
}

/// The pending request of the host tool `slow_write` and the cancel notices received for it.
static SLOW_WRITE: Mutex<(Option<u64>, usize)> = Mutex::new((None, 0));

/// A host whose model calls the mutating tool `slow_write` once; the tool never finishes on its own and
/// completes only when its cancel notice arrives (a handler that waits on its cancellation).
unsafe extern "C" fn mutating_tool_host(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    _: *mut c_void,
) {
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let args = CStr::from_ptr(args).to_string_lossy().into_owned();
    if id == 0 {
        if name == CANCEL_NOTICE {
            let cancelled = serde_json::from_str::<Value>(&args).unwrap()["id"].as_u64();
            let mut slow = SLOW_WRITE.lock();
            if let Some(id) = cancelled.filter(|id| Some(*id) == slow.0) {
                slow.1 += 1;
                std::thread::spawn(move || unsafe {
                    ish_ffi_callback_complete(id, c"\"stopped\"".as_ptr());
                });
            }
        }
        return;
    }
    match name.as_str() {
        "__ish_model" => {
            let first = SLOW_WRITE.lock().0.is_none();
            let reply = if first {
                c"{\"content\":null,\"tool_calls\":[{\"id\":\"w1\",\"name\":\"slow_write\",\"arguments\":{}}]}"
            } else {
                c"{\"content\":\"after\",\"tool_calls\":[]}"
            };
            std::thread::spawn(move || unsafe {
                ish_ffi_callback_complete(id, reply.as_ptr());
            });
        }
        "slow_write" => {
            SLOW_WRITE.lock().0 = Some(id);
        }
        _ => {
            std::thread::spawn(move || unsafe {
                ish_ffi_callback_complete(id, c"null".as_ptr());
            });
        }
    }
}

#[test]
fn closing_a_stream_tells_a_mutating_host_tool_its_run_was_cancelled() {
    *SLOW_WRITE.lock() = (None, 0);
    let call = |operation: &str, payload: Value| -> Value {
        serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
    };
    let stream = call("agent.stream.open", json!({}))["data"]["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let mut request: Value = serde_json::from_str(payload().to_str().unwrap()).unwrap();
    request["stream_handle"] = json!(stream);
    request["tools"] = json!([{"name": "slow_write", "description": "writes", "read_only": false}]);
    let payload = CString::new(request.to_string()).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        let outcome = envelope(unsafe {
            ish_ffi_agent_stream_completion_v2(
                payload.as_ptr(),
                None,
                Some(mutating_tool_host),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                HANDLER_MODEL,
            )
        });
        let _ = done_tx.send(outcome);
    });
    // The first pull starts the run (a pull blocks, so it runs on a thread of its own and is waited
    // for with a deadline); the run then reaches the tool with the events it buffers.
    let (pulled_tx, pulled_rx) = std::sync::mpsc::channel();
    {
        let stream = stream.clone();
        std::thread::spawn(move || {
            let page: Value = serde_json::from_str(&ish_invoke_json(
                "agent.stream.advance",
                &super::stream::behind(stream.as_str()).to_string(),
            ))
            .unwrap();
            let _ = pulled_tx.send(page);
        });
    }
    let page = pulled_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the first pull never returned");
    assert_eq!(page["ok"], true, "{page}");
    assert!(page["data"]["event"].is_object(), "{page}");
    // Wait until the tool is running on the host.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while SLOW_WRITE.lock().0.is_none() {
        assert!(std::time::Instant::now() < deadline, "the tool never ran");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The user stops reading: the run is cancelled; Rust awaits the mutating tool, which hears of the
    // cancel and stops, so the run ends.
    call("agent.stream.close", json!({"stream": stream}));
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the run waited forever for a mutating tool that was never told of the cancel");
    runner.join().unwrap();
    assert_eq!(outcome["ok"], true, "{outcome}");
    assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
    assert_eq!(
        SLOW_WRITE.lock().1,
        1,
        "one cancel notice for the tool request"
    );
    call("handle.close", json!({"handle": stream}));
}

/// A spawned call no longer pins the handles its request names when the host hears it is done.
#[test]
fn a_spawned_call_drops_its_pins_before_its_done_notice() {
    unsafe extern "C" fn pins_at_done(
        _id: u64,
        name: *const c_char,
        _args: *const c_char,
        user_data: *mut c_void,
    ) {
        if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
            let (handle, done) =
                &*(user_data as *const (String, std::sync::Mutex<std::sync::mpsc::Sender<usize>>));
            let pins = super::handles::pin_count(handle);
            done.lock().unwrap().send(pins).unwrap();
        }
    }
    let created: Value = serde_json::from_str(&ish_invoke_json("context.create", "{}")).unwrap();
    let context = created["data"]["handle"].as_str().unwrap().to_owned();
    let (sender, receiver) = std::sync::mpsc::channel::<usize>();
    // Leaked: the notify returns into Rust after the test may have ended (see `done_user_data`).
    let user: &'static (String, std::sync::Mutex<std::sync::mpsc::Sender<usize>>) =
        Box::leak(Box::new((context.clone(), std::sync::Mutex::new(sender))));
    let call = CString::new(
        json!({"operation": "context.list", "payload": {"handle": context}}).to_string(),
    )
    .unwrap();
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_call".as_ptr(),
            call.as_ptr(),
            None,
            Some(pins_at_done),
            user as *const _ as *mut c_void,
            0,
            0,
            0,
        )
    };
    assert_eq!(status, 0);
    let pins = receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the spawned call never reported done");
    assert_eq!(
        pins, 0,
        "the call still pinned its handle at its done notice"
    );
    let _ = ish_invoke_json("handle.close", &json!({"handle": context}).to_string());
}

fn open_stream() -> String {
    let opened: Value = serde_json::from_str(&ish_invoke_json("agent.stream.open", "{}")).unwrap();
    opened["data"]["stream"].as_str().unwrap().to_owned()
}

/// Pull `stream` once on a thread of its own; the page, or a failure when the pull did not return.
fn pull_returns(stream: &str) -> Value {
    let (sender, receiver) = std::sync::mpsc::channel();
    let asked = super::stream::behind(stream).to_string();
    let puller = std::thread::spawn(move || {
        let _ = sender.send(ish_invoke_json("agent.stream.advance", &asked));
    });
    let page = receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the stream's consumer waits for a run that never comes");
    puller.join().unwrap();
    serde_json::from_str(&page).unwrap()
}

/// `agent.stream.result` of `stream`, on a thread of its own: fails when it does not answer in time.
fn result_returns(stream: &str) -> Value {
    let request = json!({"stream": stream}).to_string();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = done_tx.send(ish_invoke_json("agent.stream.result", &request));
    });
    let result = done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the stream's result waits for an outcome no one records");
    waiter.join().unwrap();
    serde_json::from_str(&result).unwrap()
}

/// A run payload that is not UTF-8 still ends the stream it names, refused before it starts (no
/// notify) or failed on its payload, and the stream's result is the run's error.
#[test]
fn a_run_payload_that_is_not_utf8_ends_the_stream_it_names() {
    for notify in [None, Some(answer as super::IshCompletionCallback)] {
        let stream = open_stream();
        let mut bytes = format!(r#"{{"stream_handle": "{stream}", "user_prompt": ""#).into_bytes();
        bytes.push(0xff);
        bytes.extend_from_slice(b"\"}");
        let payload = CString::new(bytes).unwrap();
        let out = envelope(unsafe {
            ish_ffi_agent_run_completion_v2(
                payload.as_ptr(),
                notify,
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                0,
            )
        });
        assert_eq!(out["ok"], false, "{out}");
        let page = pull_returns(&stream);
        assert_eq!(page["ok"], true, "{page}");
        assert_eq!(page["data"]["event"], Value::Null, "{page}");
        let result = result_returns(&stream);
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"], out["error"], "{result}");
        let _ = ish_invoke_json("handle.close", &json!({"handle": stream}).to_string());
    }
}

/// A run the operation or a classic run entry refuses before it starts ends the stream it names,
/// with the refusal as its outcome.
#[test]
fn a_run_refused_before_it_starts_ends_the_stream_it_names() {
    type Refuse = fn(&CStr) -> Value;
    let operation: Refuse = |payload| {
        let request = payload.to_str().unwrap();
        serde_json::from_str(&super::ish_invoke_json_from_host("agent.run", request)).unwrap()
    };
    // The classic entry with a policy callback and no callback to free its decision.
    let classic: Refuse = |payload| {
        unsafe extern "C" fn policy(
            _: *const c_char,
            _: *mut *const c_char,
            _: *mut c_void,
        ) -> i32 {
            0
        }
        envelope(unsafe {
            super::c_api::ish_ffi_agent_run_callbacks_v2(
                payload.as_ptr(),
                None,
                Some(policy),
                None,
                None,
                None,
                None,
                None,
                std::ptr::null_mut(),
            )
        })
    };
    // The tool entries with no tool callback, and with no token.
    let tools: Refuse = |payload| {
        envelope(unsafe {
            super::c_api::ish_ffi_agent_stream_with_tools(
                payload.as_ptr(),
                None,
                None,
                None,
                std::ptr::null_mut(),
            )
        })
    };
    let tools_cancelable: Refuse = |payload| {
        envelope(unsafe {
            super::c_api::ish_ffi_agent_stream_with_tools_cancelable(
                payload.as_ptr(),
                None,
                None,
                None,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })
    };
    let no_token: Refuse = |payload| {
        unsafe extern "C" fn event(_: *const c_char, _: *mut c_void) {}
        unsafe extern "C" fn tool(
            _: *const c_char,
            _: *const c_char,
            _: *mut *const c_char,
            _: *mut c_void,
        ) -> i32 {
            0
        }
        unsafe extern "C" fn free(_: *const c_char, _: *mut c_void) {}
        envelope(unsafe {
            super::c_api::ish_ffi_agent_stream_with_tools_cancelable(
                payload.as_ptr(),
                Some(event),
                Some(tool),
                Some(free),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })
    };
    // refused by the walk, and by the run's own reading after it
    for (member, value) in [("max_turn", 1), ("max_cost_usd", -1)] {
        for refuse in [operation, classic, tools, tools_cancelable, no_token] {
            let stream = open_stream();
            let mut request = json!({"stream_handle": stream, "user_prompt": "p"});
            request[member] = json!(value);
            let payload = CString::new(request.to_string()).unwrap();
            let running = std::thread::spawn(move || refuse(&payload));
            assert_eq!(pull_returns(&stream)["data"]["event"], Value::Null);
            let out = running.join().unwrap();
            assert_eq!(out["ok"], false, "{member}: {out}");
            let result = result_returns(&stream);
            assert_eq!(result["ok"], false, "{member}: {result}");
            assert_eq!(result["error"], out["error"], "{member}: {result}");
            let _ = ish_invoke_json("handle.close", &json!({"handle": stream}).to_string());
        }
    }
}

/// A run that fails on its own request (a member nothing declares) ends
/// the stream it names, and the stream's result is the run's error.
#[test]
fn a_run_that_fails_on_its_request_gives_the_stream_it_names_its_error() {
    for (member, value, says) in [
        ("max_turn", 1, "unknown option 'max_turn'"),
        ("max_cost_usd", -1, "max_cost_usd"),
    ] {
        let stream = open_stream();
        let mut request = json!({"stream_handle": stream, "user_prompt": "p"});
        request[member] = json!(value);
        let payload = CString::new(request.to_string()).unwrap();
        let running = std::thread::spawn(move || {
            envelope(unsafe {
                ish_ffi_agent_run_completion_v2(
                    payload.as_ptr(),
                    Some(answer),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    0,
                )
            })
        });
        let page = pull_returns(&stream);
        assert_eq!(page["data"]["event"], Value::Null, "{page}");
        let out = running.join().unwrap();
        assert_eq!(out["ok"], false, "{out}");
        assert!(out["error"].as_str().unwrap().contains(says), "{out}");
        let result = result_returns(&stream);
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"], out["error"], "{result}");
        let _ = ish_invoke_json("handle.close", &json!({"handle": stream}).to_string());
    }
    // a run the request walk refuses answers on the caller's thread: it waits for no one to pull
    let stream = open_stream();
    let request = json!({"stream_handle": stream, "user_prompt": "p", "max_turn": 1});
    let payload = CString::new(request.to_string()).unwrap();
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
    let _ = ish_invoke_json("handle.close", &json!({"handle": stream}).to_string());
}

/// What the host of [`a_failing_event_handler_tells_the_model_handler_in_flight_before_its_host_closes`] saw.
#[derive(Default)]
struct EventFailureHost {
    model_request: Mutex<Option<u64>>,
    /// The cancel notices of the model request.
    cancel_notices: std::sync::atomic::AtomicUsize,
    /// Told of each of those notices.
    noticed: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

/// Leaves its model request unanswered after one chunk of text and fails the event of that text.
unsafe extern "C" fn fail_the_text_event(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    let host = &*(user_data as *const EventFailureHost);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let args = CStr::from_ptr(args).to_string_lossy().into_owned();
    if id == 0 {
        if name == CANCEL_NOTICE {
            let cancelled = serde_json::from_str::<Value>(&args).unwrap()["id"].as_u64();
            if cancelled == *host.model_request.lock() {
                host.cancel_notices
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(noticed) = host.noticed.lock().as_ref() {
                    let _ = noticed.send(());
                }
            }
        }
        return;
    }
    match name.as_str() {
        "__ish_model" => {
            *host.model_request.lock() = Some(id);
            std::thread::spawn(move || unsafe {
                ish_ffi_callback_chunk(id, c"partial text".as_ptr());
            });
        }
        "__ish_event" => {
            let fails = args.contains("partial text");
            std::thread::spawn(move || unsafe {
                if fails {
                    ish_ffi_callback_fail(id, c"consumer broke".as_ptr());
                } else {
                    ish_ffi_callback_complete(id, c"null".as_ptr());
                }
            });
        }
        _ => {}
    }
}

/// Host-served events and no caller token: when an event handler fails, the run ends with
/// `stream_handler_failed` and the model handler still in flight hears `__ish_cancel` once, from the
/// run's own token: the notice comes while the run's host is still open, not from its close.
#[test]
fn a_failing_event_handler_tells_the_model_handler_in_flight_before_its_host_closes() {
    // Leaked: a notify may still be returning into Rust when the test ends.
    let host: &'static EventFailureHost = Box::leak(Box::default());
    let (noticed_tx, noticed_rx) = std::sync::mpsc::channel();
    *host.noticed.lock() = Some(noticed_tx);
    // The run stays in front of its host's close until the notice came (or never does).
    let key = format!("{:p}", host as *const EventFailureHost);
    let (open_tx, open_rx) = std::sync::mpsc::channel();
    let (noticed_rx, open_tx) = (Mutex::new(noticed_rx), Mutex::new(open_tx));
    super::test_pause::set("agent_run.before_host_close", &key, move || {
        let noticed = noticed_rx.lock().recv_timeout(Duration::from_secs(10));
        let _ = open_tx.lock().send(noticed.is_ok());
    });
    let payload = payload();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        let outcome = envelope(unsafe {
            ish_ffi_agent_run_completion_v2(
                payload.as_ptr(),
                Some(fail_the_text_event),
                host as *const EventFailureHost as *mut c_void,
                std::ptr::null(),
                0,
                HANDLER_MODEL | HANDLER_EVENT,
            )
        });
        let _ = done_tx.send(outcome);
    });
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the run never returned");
    runner.join().unwrap();
    super::test_pause::clear(&key);
    assert_eq!(outcome["code"], "stream_handler_failed", "{outcome}");
    assert!(
        open_rx.try_recv().unwrap(),
        "the model handler heard no __ish_cancel while the run's host was open"
    );
    assert_eq!(
        host.cancel_notices
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

/// The storage requests of [`queue_storage`] that wait for the host thread, and whether the
/// connector reported its close.
static QUEUED_STORAGE: Mutex<(Vec<(u64, String)>, bool)> = Mutex::new((Vec::new(), false));

/// A host with one thread, as a JavaScript host has: a storage request waits in a queue until that
/// thread is free to answer it.
unsafe extern "C" fn queue_storage(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    _: *mut c_void,
) {
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let mut queued = QUEUED_STORAGE.lock();
    if id != 0 {
        let args = CStr::from_ptr(args).to_string_lossy().into_owned();
        queued.0.push((id, args));
    } else if name == "__ish_storage_closed" {
        queued.1 = true;
    }
}

/// The host thread is free: it answers every queued storage request. Answers how many it answered.
fn answer_queued_storage() -> usize {
    let requests = std::mem::take(&mut QUEUED_STORAGE.lock().0);
    for (id, args) in &requests {
        let args: Value = serde_json::from_str(args).unwrap();
        let answer = match args["op"].as_str() {
            Some("get") => c"null",
            Some("query" | "scan") => c"[]",
            _ => c"true",
        };
        assert_eq!(
            unsafe { ish_ffi_callback_complete(*id, answer.as_ptr()) },
            COMPLETION_OK
        );
    }
    requests.len()
}

/// A blocking `ish_ffi_call` on a thread of its own, and the channel its envelope arrives on.
fn blocking_call(operation: &str, request: Value) -> std::sync::mpsc::Receiver<Value> {
    let operation = CString::new(operation).unwrap();
    let request = CString::new(request.to_string()).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = envelope(unsafe { ish_ffi_call(operation.as_ptr(), request.as_ptr()) });
        let _ = done_tx.send(out);
    });
    done_rx
}

/// A call the host pumps (its request names the store): the host answers storage requests while it
/// waits for the call.
fn pumped_call(operation: &str, request: Value) -> Value {
    let done = blocking_call(operation, request);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        answer_queued_storage();
        match done.recv_timeout(Duration::from_millis(2)) {
            Ok(out) => return out,
            Err(_) => assert!(
                std::time::Instant::now() < deadline,
                "{operation:?} never returned"
            ),
        }
    }
}

/// The last pin of a released store a host connector backs drops inside a plain blocking call that
/// does not name the store (closing the evaluation run that named it). The store's flush needs the
/// host thread, which is inside that call: the call returns without it, and the host answers the
/// flush once it is free.
#[test]
fn a_plain_call_that_drops_the_last_pin_of_a_released_connector_store_does_not_wait_for_its_flush()
{
    let options = CString::new(json!({"mode": "tiered"}).to_string()).unwrap();
    let opened = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(queue_storage),
            std::ptr::null_mut(),
            0,
        )
    });
    assert_eq!(opened["ok"], true, "{opened}");
    let store = opened["data"]["handle"].as_str().unwrap().to_string();
    // One write the store has not flushed.
    let started = pumped_call(
        "persistence.trace.start",
        json!({"handle": store, "trace_id": "tr_q1", "agent_name": "a", "input_prompt": "p"}),
    );
    assert_eq!(started["ok"], true, "{started}");
    // An evaluation run that names the store (in the tool call a case expects, with no claim in it)
    // pins it.
    let prepared = pumped_call(
        "eval.run.prepare",
        json!({"cases": [{"input": "x", "expected_tool_calls": [
            {"name": "list_traces", "arguments": {"handle": store}},
        ]}]}),
    );
    assert_eq!(prepared["ok"], true, "{prepared}");
    let run = prepared["data"]["run_handle"].as_str().unwrap().to_string();
    let released = pumped_call("handle.release", json!({"handle": store}));
    assert_eq!(released["data"]["closed"], false, "{released}");
    answer_queued_storage();

    // The plain call: nothing answers storage requests while it runs.
    let closing = blocking_call("handle.close", json!({"handle": run}));
    let closed = closing.recv_timeout(Duration::from_secs(10));
    if closed.is_err() {
        // Let the stuck call end before the test fails.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while closing.recv_timeout(Duration::from_millis(2)).is_err()
            && std::time::Instant::now() < deadline
        {
            answer_queued_storage();
        }
    }
    let closed =
        closed.expect("the plain call waited for a flush only its own thread could answer");
    assert_eq!(closed["data"]["closed"], true, "{closed}");

    // The host thread is free again: it answers the flush and the store closes.
    let mut answered = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !QUEUED_STORAGE.lock().1 {
        assert!(
            std::time::Instant::now() < deadline,
            "the released store never closed"
        );
        answered += answer_queued_storage();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(answered > 0, "the store closed without flushing its write");
    let gone = envelope(unsafe {
        ish_ffi_call(
            c"persistence.flush".as_ptr(),
            CString::new(json!({"handle": store}).to_string())
                .unwrap()
                .as_ptr(),
        )
    });
    assert_eq!(gone["ok"], false, "{gone}");
}

/// Notices and requests of one host in arrival order, and what Rust answered each failure report.
#[derive(Default)]
struct FailingLog {
    seen: Vec<(u64, String)>,
    answers: Vec<i32>,
    /// A request the host holds back until the test releases it (a handler still running).
    held: Option<u64>,
}

/// Fails every request from a fresh thread (as a handler that raised) and records Rust's answer; a
/// request named `held` is kept pending for the test to answer.
unsafe extern "C" fn failing_notify(
    id: u64,
    name: *const c_char,
    _args: *const c_char,
    user: *mut c_void,
) {
    let log = &*(user as *const Mutex<FailingLog>);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    log.lock().seen.push((id, name.clone()));
    if id == 0 {
        return;
    }
    if name == "held" {
        log.lock().held = Some(id);
        return;
    }
    let user = user as usize;
    std::thread::spawn(move || {
        let log = &*(user as *const Mutex<FailingLog>);
        let status = unsafe { ish_ffi_callback_fail(id, c"the handler raised".as_ptr()) };
        log.lock().answers.push(status);
    });
}

fn failing_log() -> (&'static Mutex<FailingLog>, *mut c_void) {
    let log: &'static Mutex<FailingLog> = Box::leak(Box::default());
    (log, log as *const Mutex<FailingLog> as *mut c_void)
}

fn eventually(check: impl Fn() -> bool) -> bool {
    (0..1000).any(|_| {
        let held = check();
        if !held {
            std::thread::sleep(Duration::from_millis(5));
        }
        held
    })
}

#[test]
fn a_failure_its_requester_answers_is_reported_as_answered_and_one_a_call_may_name_as_kept() {
    // A fleet records a job handler's failure as the job's error and no error envelope ever names
    // it: the failure report is answered COMPLETION_FAILURE_ANSWERED, so the host drops the error
    // object it kept for the request.
    let (log, user) = failing_log();
    let options = CString::new(json!({"subagents": ["broken"]}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_async_jobs_open_fleet_completion(options.as_ptr(), Some(failing_notify), user, 0)
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    let launched = invoke(
        "async_fleet.launch",
        json!({"handle": handle, "subagent_name": "broken", "prompt": "p"}),
    );
    let job = launched["data"]["job"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let drained = invoke(
        "async_fleet.drain",
        json!({"handle": handle, "timeout_seconds": 10}),
    );
    assert_eq!(drained["data"]["idle"], true, "{drained}");
    let failed = invoke("async_fleet.get", json!({"handle": handle, "job_id": job}));
    assert_eq!(failed["data"]["job"]["status"], "failed", "{failed}");
    assert_eq!(failed["data"]["job"]["error"], "the handler raised");
    assert!(eventually(|| !log.lock().answers.is_empty()));
    assert_eq!(log.lock().answers, [COMPLETION_FAILURE_ANSWERED]);
    assert_eq!(
        invoke("async_fleet.close", json!({"handle": handle}))["ok"],
        true
    );

    // A model handler of a run: the run's error names the failed request, so the report is kept.
    let (log, user) = failing_log();
    let payload = payload();
    let out = envelope(unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(failing_notify),
            user,
            std::ptr::null(),
            0,
            HANDLER_MODEL,
        )
    });
    assert_eq!(out["ok"], false, "{out}");
    assert!(out["details"]["callback_id"].is_u64(), "{out}");
    assert_eq!(log.lock().answers, [COMPLETION_OK]);
}

#[test]
fn no_notice_follows_the_terminal_one() {
    // A spawned call: `__ish_done` is the last call of its `notify`. The call's host is closed
    // before the call returns (every request still pending got its `__ish_cancel` by then, and a
    // request made later is not sent), and only then is the done notice sent.
    let (log, user) = failing_log();
    let token = ish_ffi_cancellation_token_create();
    let payload = payload();
    let spawned = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(held_model_notify),
            user,
            token,
            0,
            HANDLER_MODEL,
        )
    };
    assert_eq!(spawned, 0);
    assert!(
        eventually(|| log.lock().held.is_some()),
        "the model request never came"
    );
    let held = log.lock().held.unwrap();
    assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
    assert!(eventually(|| log
        .lock()
        .seen
        .iter()
        .any(|(_, name)| name == "__ish_done")));
    // The abandoned handler answers late, and the token is released: neither makes Rust call again.
    assert_eq!(
        unsafe { ish_ffi_callback_complete(held, c"{}".as_ptr()) },
        COMPLETION_ALREADY_COMPLETED
    );
    assert_eq!(ish_ffi_cancellation_token_release(token), 0);
    std::thread::sleep(Duration::from_millis(200));
    let seen = log.lock().seen.clone();
    let names: Vec<&str> = seen.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(names.last(), Some(&"__ish_done"), "{names:?}");
    assert_eq!(
        names.iter().filter(|name| **name == "__ish_done").count(),
        1
    );
    assert!(
        names.contains(&"__ish_cancel"),
        "the abandoned request was not told: {names:?}"
    );

    // A retained session (a fleet): its closed notice is the last call of its `notify`, also when
    // a job's handler is still running when the fleet closes and answers afterwards.
    let (log, user) = failing_log();
    let options = CString::new(json!({"subagents": ["held"]}).to_string()).unwrap();
    let out = envelope(unsafe {
        ish_ffi_async_jobs_open_fleet_completion(options.as_ptr(), Some(failing_notify), user, 0)
    });
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    let launched = invoke(
        "async_fleet.launch",
        json!({"handle": handle, "subagent_name": "held", "prompt": "p"}),
    );
    assert_eq!(launched["ok"], true, "{launched}");
    assert!(
        eventually(|| log.lock().held.is_some()),
        "the job was never requested"
    );
    let held = log.lock().held.unwrap();
    assert_eq!(
        invoke("async_fleet.close", json!({"handle": handle}))["ok"],
        true
    );
    assert!(eventually(|| log
        .lock()
        .seen
        .iter()
        .any(|(_, name)| name == "__ish_fleet_closed")));
    let _ = unsafe { ish_ffi_callback_complete(held, c"\"late\"".as_ptr()) };
    std::thread::sleep(Duration::from_millis(200));
    let seen = log.lock().seen.clone();
    let names: Vec<&str> = seen.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(names.last(), Some(&"__ish_fleet_closed"), "{names:?}");
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "__ish_fleet_closed")
            .count(),
        1
    );
}

/// The model request of a run is held back (its handler never answers); every call is recorded.
unsafe extern "C" fn held_model_notify(
    id: u64,
    name: *const c_char,
    _args: *const c_char,
    user: *mut c_void,
) {
    let log = &*(user as *const Mutex<FailingLog>);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let mut log = log.lock();
    log.seen.push((id, name));
    if id != 0 {
        log.held = Some(id);
    }
}

/// An entry point that builds its own envelope refuses a number no 64-bit float can hold, as
/// `ish_invoke_json` does.
#[test]
fn a_step_output_no_float_can_hold_is_decode_failed() {
    unsafe extern "C" fn huge(id: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
        if id != 0 {
            assert_eq!(
                unsafe { ish_ffi_callback_complete(id, c"{\"n\":1e400}".as_ptr()) },
                COMPLETION_OK
            );
        }
    }
    let created = invoke("persistence.create", json!({"mode": "memory"}));
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let request = CString::new(
        json!({"handle": handle, "workflow_id": "wf_huge", "step_name": "fetch",
               "step_key": "k1", "input": {}})
        .to_string(),
    )
    .unwrap();
    let out = envelope(unsafe {
        ish_ffi_workflow_callback_step_run_completion(
            request.as_ptr(),
            Some(huge),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        )
    });
    assert_eq!(out["code"], "decode_failed", "{out}");
}

/// What one connector's host was asked: (id, name) of its close request and closed notice, and of
/// the storage requests while `hold` is set.
struct StoreHost {
    seen: std::sync::mpsc::Sender<(u64, String)>,
    hold: std::sync::atomic::AtomicBool,
}

/// Answers each storage request from a fresh thread unless `hold` is set; reports the rest.
unsafe extern "C" fn store_host(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user: *mut c_void,
) {
    let host = &*(user as *const StoreHost);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    if name == "__ish_storage" && !host.hold.load(std::sync::atomic::Ordering::SeqCst) {
        let args: Value = serde_json::from_str(&CStr::from_ptr(args).to_string_lossy()).unwrap();
        std::thread::spawn(move || {
            let answer = match args["op"].as_str() {
                Some("get") => c"null",
                Some("query" | "scan") => c"[]",
                _ => c"true",
            };
            unsafe { ish_ffi_callback_complete(id, answer.as_ptr()) };
        });
    } else {
        let _ = host.seen.send((id, name));
    }
}

fn open_store(
    options: &std::ffi::CStr,
) -> (
    String,
    &'static StoreHost,
    std::sync::mpsc::Receiver<(u64, String)>,
) {
    let (seen, requests) = std::sync::mpsc::channel();
    let host: &'static StoreHost = Box::leak(Box::new(StoreHost {
        seen,
        hold: Default::default(),
    }));
    let out = envelope(unsafe {
        ish_ffi_persistence_open_connector_completion(
            options.as_ptr(),
            Some(store_host),
            host as *const StoreHost as *mut c_void,
            0,
        )
    });
    assert_eq!(out["ok"], true, "{out}");
    let handle = out["data"]["handle"].as_str().unwrap().to_string();
    (handle, host, requests)
}

fn asked(requests: &std::sync::mpsc::Receiver<(u64, String)>, name: &str) -> u64 {
    let (id, asked) = requests
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("{name} never came"));
    assert_eq!(asked, name);
    id
}

/// A blocking call of a thread that runs the event loop `event_loop`.
fn call_on_loop(
    event_loop: u64,
    operation: &str,
    request: Value,
) -> std::sync::mpsc::Receiver<Value> {
    let operation = CString::new(operation).unwrap();
    let request = CString::new(request.to_string()).unwrap();
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        ish_ffi_thread_loop(event_loop);
        let out = envelope(unsafe { ish_ffi_call(operation.as_ptr(), request.as_ptr()) });
        let _ = done.send(out);
    });
    answer
}

fn within(answer: &std::sync::mpsc::Receiver<Value>) -> Value {
    answer
        .recv_timeout(Duration::from_secs(20))
        .expect("the call waited for the host")
}

/// Releases `handles` in order; the connector is dropped by the last, which must return while the
/// host has not answered the close request. A failure of it is one no call names.
fn released_without_the_host(
    handles: &[&str],
    requests: &std::sync::mpsc::Receiver<(u64, String)>,
) {
    for handle in handles {
        let out = within(&blocking_call("handle.release", json!({"handle": handle})));
        assert_eq!(out["data"]["closed"], true, "{out}");
    }
    let id = asked(requests, "__ish_storage_close");
    assert_eq!(
        unsafe { ish_ffi_callback_fail(id, c"no".as_ptr()) },
        COMPLETION_FAILURE_ANSWERED
    );
    assert_eq!(asked(requests, "__ish_storage_closed"), 0);
}

#[test]
fn a_release_that_drops_a_connector_does_not_wait_for_its_host() {
    let (store, _, requests) = open_store(c"{\"workflow_adapter\": true}");
    released_without_the_host(&[&store], &requests);

    for kind in ["context", "memory"] {
        let (store, _, requests) = open_store(c"{}");
        let bound = within(&blocking_call(
            &format!("{kind}.create"),
            json!({"persistence_handle": store, "namespace": "n"}),
        ));
        let bound = bound["data"]["handle"].as_str().unwrap();
        released_without_the_host(&[&store, bound], &requests);
    }
}

/// A host with nothing to do at the close says so when it opens the store: it is asked nothing, the close is done at
/// once and the closed notice follows, for `handle.close` and for a release that drops the store.
#[test]
fn a_connector_with_no_close_function_is_asked_nothing_at_its_close() {
    for close in ["handle.close", "handle.release"] {
        let (store, _, requests) = open_store(c"{\"close_function\": false}");
        let out = within(&blocking_call(close, json!({"handle": store})));
        assert_eq!(out["data"]["closed"], true, "{out}");
        assert_eq!(asked(&requests, "__ish_storage_closed"), 0);
    }
}

#[test]
fn a_failed_storage_close_is_the_error_of_handle_close() {
    let (store, _, requests) = open_store(c"{}");
    let closing = blocking_call("handle.close", json!({"handle": store}));
    let id = asked(&requests, "__ish_storage_close");
    assert_eq!(
        unsafe { ish_ffi_callback_fail(id, c"the disk is gone".as_ptr()) },
        COMPLETION_OK
    );
    let failed = within(&closing);
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["details"]["callback_id"], id, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("the disk is gone"),
        "{failed}"
    );
    assert_eq!(asked(&requests, "__ish_storage_closed"), 0);
    let again = within(&blocking_call("handle.close", json!({"handle": store})));
    assert_eq!(again["data"]["closed"], false, "{again}");
}

#[test]
fn a_storage_request_served_on_the_loop_its_call_blocks_is_refused() {
    // the close request of `handle.close`
    let (store, _, requests) = open_store(c"{}");
    let closing = call_on_loop(71, "handle.close", json!({"handle": store}));
    let id = asked(&requests, "__ish_storage_close");
    assert_eq!(
        ish_ffi_callback_on_loop(id, 71),
        COMPLETION_ALREADY_COMPLETED
    );
    let refused = within(&closing);
    assert_eq!(refused["code"], "async_handler_in_sync_call", "{refused}");
    assert_eq!(asked(&requests, "__ish_cancel"), 0);
    assert_eq!(asked(&requests, "__ish_storage_closed"), 0);

    // a request the connector makes for the call, and one served on another loop
    let (store, host, requests) = open_store(c"{}");
    host.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let binding = json!({"persistence_handle": store, "namespace": "n"});
    let creating = call_on_loop(72, "context.create", binding);
    let id = asked(&requests, "__ish_storage");
    assert_eq!(ish_ffi_callback_on_loop(id, 73), COMPLETION_OK);
    assert_eq!(
        ish_ffi_callback_on_loop(id, 72),
        COMPLETION_ALREADY_COMPLETED
    );
    let refused = within(&creating);
    assert_eq!(refused["ok"], false, "{refused}");
}
