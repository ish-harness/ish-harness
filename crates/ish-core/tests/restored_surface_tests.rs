//! The operations that restore the SDK features lost when the hand-written Python and TypeScript classes became
//! generated facades: each behaviour is a Rust operation (or a field of one) every SDK reaches the same way.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_core::ffi::ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let envelope = call(op, payload);
    assert_eq!(envelope["ok"], true, "{op}: {envelope}");
    envelope["data"].clone()
}

fn handle(op: &str, payload: Value) -> String {
    data(op, payload)["handle"].as_str().unwrap().to_owned()
}

#[test]
fn failed_persistence_write_is_recorded_as_a_diagnostic() {
    let store = handle("persistence.create", json!({}));
    let failed = call(
        "persistence.span.log",
        json!({"handle": store, "span_id": "s1", "trace_id": "t1", "name": "n", "output": {"a": 1}, "output_text": "x"}),
    );
    assert_eq!(failed["code"], "invalid_argument", "{failed}");
    data(
        "persistence.trace.start",
        json!({"handle": store, "trace_id": "t1"}),
    );
    let rows = data(
        "persistence.telemetry",
        json!({"handle": store, "action": "diagnostics"}),
    )["diagnostics"]
        .clone();
    let rows = rows.as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a successful write records nothing: {rows:?}"
    );
    assert_eq!(rows[0]["operation"], "persistence.span.log");
    assert_eq!(rows[0]["error_type"], "invalid_argument");
    assert_eq!(
        rows[0]["message"],
        "output and output_text are mutually exclusive"
    );
    data("handle.close", json!({"handle": store}));
}

#[test]
fn snapshot_payload_must_be_an_object_and_db_path_is_reported() {
    let store = handle("persistence.create", json!({}));
    for payload in [json!("text"), json!([1]), json!(3)] {
        let refused = call(
            "persistence.snapshot.save",
            json!({"handle": store, "snapshot_id": "s", "payload": payload}),
        );
        assert_eq!(refused["code"], "invalid_type", "{refused}");
    }
    data(
        "persistence.snapshot.save",
        json!({"handle": store, "snapshot_id": "s", "payload": {"status": "running"}}),
    );
    data("handle.close", json!({"handle": store}));
    assert_eq!(
        data("persistence.create", json!({}))["db_path"],
        Value::Null
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db").to_string_lossy().into_owned();
    let opened = data("persistence.create", json!({"path": path}));
    assert_eq!(opened["db_path"], json!(path));
    data("handle.close", json!({"handle": opened["handle"]}));
}

#[test]
fn openai_tool_is_built_in_rust() {
    let tool = data(
        "tool.openai_tool",
        json!({"name": "lookup", "description": "Find", "parameters_schema": {"type": "object", "properties": {"q": {"type": "string"}}}}),
    )["tool"]
        .clone();
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["function"]["name"], "lookup");
    assert_eq!(tool["function"]["description"], "Find");
    assert_eq!(
        tool["function"]["parameters"]["properties"]["q"]["type"],
        "string"
    );
    assert_eq!(
        data("tool.openai_tool", json!({"name": "ping"}))["tool"],
        json!({"type": "function", "function": {"name": "ping"}})
    );
    assert_eq!(
        call("tool.openai_tool", json!({"name": ""}))["code"],
        "invalid_argument"
    );
    assert_eq!(
        call(
            "tool.openai_tool",
            json!({"name": "x", "parameters_schema": "no"})
        )["code"],
        "invalid_type"
    );
}

#[test]
fn mailbox_stats_carry_length_quota_and_policy() {
    let mailbox = handle(
        "events.mailbox.create",
        json!({"max_queue_messages": 2, "overflow_policy": "drop_oldest"}),
    );
    let empty = data("events.mailbox.stats", json!({"handle": mailbox}));
    assert_eq!(
        (empty["len"].clone(), empty["is_empty"].clone()),
        (json!(0), json!(true))
    );
    for n in 0..3 {
        data(
            "events.mailbox.send",
            json!({"handle": mailbox, "topic": "t", "payload": {"n": n}}),
        );
    }
    let stats = data("events.mailbox.stats", json!({"handle": mailbox}));
    assert_eq!(stats["len"], 2);
    assert_eq!(stats["is_empty"], false);
    assert_eq!(stats["current_bytes"], 14);
    assert_eq!(stats["quota"]["max_queue_messages"], 2);
    assert_eq!(stats["overflow_policy"], "drop_oldest");
    data("handle.close", json!({"handle": mailbox}));
}

#[test]
fn skill_bind_tool_marks_the_tool() {
    let catalog = handle("skills.create", json!({}));
    let bound = data(
        "skills.bind_tool",
        json!({"handle": catalog, "tool": {"name": "lookup"}, "skill_name": "demo"}),
    )["tool"]
        .clone();
    assert_eq!(
        bound,
        json!({"name": "lookup", "requires_skill": "demo", "skill_catalog_handle": catalog})
    );
    assert_eq!(
        call(
            "skills.bind_tool",
            json!({"handle": catalog, "tool": {"name": "lookup"}, "skill_name": ""})
        )["code"],
        "invalid_argument"
    );
    assert_eq!(
        call(
            "skills.bind_tool",
            json!({"handle": catalog, "tool": "lookup", "skill_name": "demo"})
        )["code"],
        "invalid_type"
    );
    data("handle.close", json!({"handle": catalog}));
    assert_eq!(
        call(
            "skills.bind_tool",
            json!({"handle": catalog, "tool": {}, "skill_name": "demo"})
        )["ok"],
        false
    );
}

#[test]
fn rule_sets_describe_as_json_the_constructors_accept() {
    let permissions = handle(
        "permissions.create",
        json!({"default_mode": "deny", "rules": [{"paths": ["/vault/**"], "operations": ["read"], "mode": "allow"}]}),
    );
    let described = data("permissions.describe", json!({"handle": permissions}));
    let again = handle("permissions.create", described.clone());
    assert_eq!(
        data("permissions.describe", json!({"handle": again})),
        described
    );
    let policy = handle(
        "data_policy.create",
        json!({"rules": [{"agent_pattern": "*", "source_tool_pattern": "db", "mode": "allow"}],
            "default_mode": "deny", "mask_secrets": true, "custom_patterns": [["SECRET-[0-9]+", "[secret]"]]}),
    );
    let policy_described = data("data_policy.describe", json!({"handle": policy}));
    assert_eq!(policy_described["rules"][0]["target_tool_pattern"], "*");
    assert_eq!(
        policy_described["custom_patterns"],
        json!([["SECRET-[0-9]+", "[secret]"]])
    );
    let policy_again = handle("data_policy.create", policy_described.clone());
    assert_eq!(
        data("data_policy.describe", json!({"handle": policy_again})),
        policy_described
    );
    for h in [permissions, again, policy, policy_again] {
        data("handle.close", json!({"handle": h}));
    }
}

#[test]
fn approval_session_inspects_and_settles_its_claim_once() {
    let store = handle("persistence.create", json!({}));
    data(
        "persistence.snapshot.save",
        json!({"handle": store, "snapshot_id": "snap", "payload": {"snapshot_id": "snap", "trace_id": "tr",
            "status": "pending_approval", "step_index": 0, "history_json": "[]",
            "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{}}]"#}}),
    );
    let session = handle(
        "approval.resume.session.begin",
        json!({"persistence_handle": store, "snapshot_id": "snap", "approved": true}),
    );
    let inspected = data(
        "approval.resume.session.inspect",
        json!({"handle": session, "verify_environment": false}),
    );
    assert_eq!(inspected["blocked"], false);
    assert_eq!(inspected["snapshot"]["status"], "pending_approval");
    let settled = data(
        "approval.resume.session.settle",
        json!({"handle": session, "outcome": "completed", "history": []}),
    );
    assert_eq!(settled, json!({"settled": true, "status": "completed"}));
    let again = call(
        "approval.resume.session.settle",
        json!({"handle": session, "outcome": "completed"}),
    );
    assert!(again["error"]
        .as_str()
        .unwrap()
        .contains("already finished"));
    assert_eq!(
        data("approval.resume.session.state", json!({"handle": session}))["finished"],
        true
    );
    for h in [session, store] {
        data("handle.close", json!({"handle": h}));
    }
}

/// Host policy engine: answers `{"allowed": true, "sanitized_payload": "engine:<payload>"}` and records the request.
unsafe extern "C" fn policy_engine(
    name: *const c_char,
    args: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let seen = unsafe { &*(user_data as *const std::sync::Mutex<Vec<(String, Value)>>) };
    let name = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    let args: Value =
        serde_json::from_str(&unsafe { CStr::from_ptr(args) }.to_string_lossy()).unwrap();
    let answer = json!({"allowed": true, "sanitized_payload": format!("engine:{}", args["payload"].as_str().unwrap_or(""))});
    seen.lock().unwrap().push((name, args));
    unsafe { *result = CString::new(answer.to_string()).unwrap().into_raw() };
    0
}

unsafe extern "C" fn free_result(value: *const c_char, _: *mut c_void) {
    if !value.is_null() {
        drop(unsafe { CString::from_raw(value.cast_mut()) });
    }
}

fn with_handlers(op: &str, payload: Value, seen: &std::sync::Mutex<Vec<(String, Value)>>) -> Value {
    let request = CString::new(json!({"operation": op, "payload": payload}).to_string()).unwrap();
    let raw = unsafe {
        ish_core::ffi::ish_ffi_call_with_handlers(
            request.as_ptr(),
            Some(policy_engine),
            Some(free_result),
            (seen as *const std::sync::Mutex<Vec<(String, Value)>>)
                .cast_mut()
                .cast(),
            std::ptr::null(),
        )
    };
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { ish_core::ffi::ish_ffi_free(raw) };
    serde_json::from_str(&text).unwrap()
}

#[test]
fn policy_engine_serves_check_and_sanitize_only_when_registered() {
    let policy = handle(
        "data_policy.create",
        json!({"rules": [{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"}],
            "default_mode": "allow", "mask_secrets": true}),
    );
    let seen = std::sync::Mutex::new(Vec::new());
    let check = json!({"handle": policy, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize", "payload": "hello"});
    let mut unregistered = check.clone();
    unregistered["registered_handlers"] = json!([]);
    let rust_only = with_handlers("data_policy.engine.check", unregistered, &seen);
    assert_eq!(rust_only["data"]["allowed"], false, "{rust_only}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "an unregistered engine is never called"
    );
    let mut registered = check;
    registered["registered_handlers"] = json!(["policy_engine"]);
    let engine = with_handlers("data_policy.engine.check", registered, &seen);
    assert_eq!(engine["data"]["allowed"], true, "{engine}");
    let (name, args) = seen.lock().unwrap()[0].clone();
    assert_eq!(name, "policy_engine");
    assert_eq!(
        args,
        json!({"action": "authorize", "calling_agent": "worker", "source_tool": "fetch", "target_tool": "summarize", "payload_length": 5})
    );
    let sanitized = with_handlers(
        "data_policy.engine.sanitize",
        json!({"handle": policy, "payload": "hello", "registered_handlers": ["policy_engine"]}),
        &seen,
    );
    assert_eq!(
        sanitized["data"]["sanitized"], "engine:hello",
        "{sanitized}"
    );
    data("handle.close", json!({"handle": policy}));
}
