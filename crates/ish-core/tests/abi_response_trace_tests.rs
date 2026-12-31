//! The response trace (`ISH_ABI_RESPONSE_TRACE_FILE`) holds the answer of a call that runs with host callbacks too: a run
//! and the operations a host serves handlers for answer outside `ish_invoke_json`.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::ffi::{c_char, c_void, CStr, CString};

unsafe extern "C" fn model(
    _request: *const c_char,
    result: *mut *const c_char,
    _user_data: *mut c_void,
) -> i32 {
    let reply = CString::new(r#"{"content":"done","finish_reason":"stop"}"#).unwrap();
    unsafe { *result = reply.into_raw() };
    0
}

unsafe extern "C" fn handler(
    _name: *const c_char,
    _arguments: *const c_char,
    result: *mut *const c_char,
    _user_data: *mut c_void,
) -> i32 {
    unsafe { *result = CString::new("null").unwrap().into_raw() };
    0
}

unsafe extern "C" fn release(text: *const c_char, _user_data: *mut c_void) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text.cast_mut()) });
    }
}

unsafe extern "C" fn closed(_user_data: *mut c_void) {}

fn answer(response: *mut c_char) -> serde_json::Value {
    // SAFETY: an entry point answers an owned NUL-terminated string; it is freed once copied.
    unsafe {
        let text = CStr::from_ptr(response).to_string_lossy().into_owned();
        ish_core::ffi::ish_ffi_free(response);
        serde_json::from_str(&text).unwrap()
    }
}

#[test]
fn a_run_and_a_call_with_handlers_record_their_answers() {
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("responses.tsv");
    // the only test of this binary, so the variable is set before any operation runs
    std::env::set_var("ISH_ABI_RESPONSE_TRACE_FILE", &trace);

    let request = CString::new(r#"{"user_prompt":"go"}"#).unwrap();
    // SAFETY: the callbacks and the request outlive the call, and each callback has its release.
    let run = answer(unsafe {
        ish_core::ffi::ish_ffi_agent_run_callbacks_v3(
            request.as_ptr(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(model),
            Some(release),
            std::ptr::null_mut(),
        )
    });
    assert_eq!(run["ok"], true, "{run}");

    let server = ish_core::ffi::ish_invoke_json("mcp.server.create", r#"{"name":"s"}"#);
    let server: serde_json::Value = serde_json::from_str(&server).unwrap();
    let call = serde_json::json!({"operation": "mcp.server.handle", "payload": {
        "handle": server["data"]["handle"],
        "request": {"jsonrpc": "2.0", "id": 1, "method": "ping"},
    }});
    let call = CString::new(call.to_string()).unwrap();
    // SAFETY: as above; no cancellation token is given.
    let handled = answer(unsafe {
        ish_core::ffi::ish_ffi_call_with_handlers(
            call.as_ptr(),
            Some(handler),
            Some(release),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    });
    assert_eq!(handled["ok"], true, "{handled}");

    // An entry point with a request of its own is traced under its name: one that calls the host and one that keeps it.
    let made = |operation: &str| -> serde_json::Value {
        serde_json::from_str(&ish_core::ffi::ish_invoke_json(operation, "{}")).unwrap()
    };
    let step = serde_json::json!({
        "handle": made("persistence.resolve")["data"]["handle"],
        "workflow_id": "w", "step_name": "s", "step_key": "k", "input": {},
    });
    let step = CString::new(step.to_string()).unwrap();
    // SAFETY: as above; no cancellation token is given.
    let stepped = answer(unsafe {
        ish_core::ffi::ish_ffi_workflow_callback_step_run(
            step.as_ptr(),
            Some(handler),
            Some(release),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    });
    assert_eq!(stepped["ok"], true, "{stepped}");
    let policy = made("data_policy.create")["data"]["handle"].clone();
    let options = serde_json::json!({"owner": policy, "handler": "policy_engine"});
    let options = CString::new(options.to_string()).unwrap();
    // SAFETY: the callbacks are functions of this program and there is no user data.
    let opened = answer(unsafe {
        ish_core::ffi::ish_ffi_host_callback_open(
            options.as_ptr(),
            Some(handler),
            Some(release),
            Some(closed),
            std::ptr::null_mut(),
        )
    });
    assert_eq!(opened["ok"], true, "{opened}");

    let text = std::fs::read_to_string(&trace).unwrap();
    let recorded = |operation: &str| -> serde_json::Value {
        let lines: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix(&format!("{operation}\t")))
            .collect();
        assert_eq!(lines.len(), 1, "{operation}: {text}");
        serde_json::from_str(lines[0]).unwrap()
    };
    assert_eq!(recorded("agent.run"), run);
    assert_eq!(recorded("mcp.server.handle"), handled);
    assert_eq!(recorded("ish_ffi_workflow_callback_step_run"), stepped);
    assert_eq!(recorded("ish_ffi_host_callback_open"), opened);
}
