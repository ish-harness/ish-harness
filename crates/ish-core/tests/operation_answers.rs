//! A successful answer of each operation that no SDK's conformance case gets one from through `ish_invoke_json`: the case
//! `rust_operations_answer_successfully` runs these tests, and `sdks/conformance/check_response_schemas.py` holds the answers to
//! their closed schemas.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::{
    ish_ffi_async_jobs_open_fleet_completion, ish_ffi_callback_fail, ish_ffi_free, ish_invoke_json,
};
use ish_testkit::stub_server::{sse_frame, Reply, StubServer};
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The data of the operation's answer, which must be a success.
fn data(operation: &str, payload: Value) -> Value {
    let answer: Value =
        serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
    assert_eq!(answer["ok"], true, "{operation}: {answer}");
    answer["data"].clone()
}

fn created(operation: &str, payload: Value) -> String {
    data(operation, payload)["handle"]
        .as_str()
        .unwrap()
        .to_string()
}

fn close(handle: &str) {
    data("handle.close", json!({"handle": handle}));
}

#[test]
fn the_checks_of_host_values_answer_what_they_checked() {
    assert_eq!(
        data(
            "host.options.validate",
            json!({"kind": "host_subagent", "options": ["return_direct"]})
        ),
        json!({"kind": "host_subagent"})
    );
    assert_eq!(
        data(
            "model.argument.check",
            json!({"field": "model", "host_provider": false, "config": true})
        ),
        json!({"field": "model"})
    );
}

#[test]
fn a_new_catalog_cursor_goes_on_and_none_ends_it() {
    let next = |cursor: Value| {
        data(
            "mcp.client.catalog_continue",
            json!({"next_cursor": cursor, "seen_cursors": ["a"], "pages_returned": 1}),
        )
    };
    assert_eq!(next(json!("b")), json!({"continue": true}));
    assert_eq!(next(Value::Null), json!({"continue": false}));
}

#[test]
fn host_context_entries_are_added_to_the_prompt() {
    let answer = data(
        "context.format_host_entries",
        json!({"prompt": "Be brief.", "entries": [{"key": "plan", "text": "ship it"}]}),
    );
    let prompt = answer["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("Be brief."), "{answer}");
    assert!(
        prompt.contains("plan") && prompt.contains("ship it"),
        "{answer}"
    );
    assert_eq!(
        answer["entries"],
        json!([{"key": "plan", "preview": "ship it"}])
    );
}

#[test]
fn a_data_policy_without_a_host_engine_answers_by_its_own_rules() {
    let policy = created("data_policy.create", json!({}));
    let masker = created("security.masker.create", json!({}));
    let checked = data(
        "data_policy.engine.check",
        json!({"handle": policy, "source_tool": "a", "target_tool": "b"}),
    );
    assert!(checked["allowed"].is_boolean(), "{checked}");
    for (mode, allowed) in [("deny", false), ("allow", true)] {
        let ruled = created("data_policy.create", json!({"default_mode": mode}));
        let checked = data(
            "data_policy.engine.check",
            json!({"handle": ruled, "source_tool": "a", "target_tool": "b"}),
        );
        assert_eq!(checked["allowed"], allowed, "{mode}: {checked}");
    }
    assert_eq!(
        data(
            "data_policy.engine.sanitize",
            json!({"handle": policy, "payload": "plain text"})
        ),
        json!({"sanitized": "plain text"})
    );
    assert_eq!(
        data(
            "data_policy.engine.unmask",
            json!({"handle": policy, "masker_handle": masker, "value": {"n": [1, "plain"]}})
        ),
        json!({"value": {"n": [1, "plain"]}})
    );
    close(&policy);
    close(&masker);
}

static REQUESTED: AtomicU64 = AtomicU64::new(0);

/// Holds the job's request until Rust gives it up.
unsafe extern "C" fn hold(id: u64, name: *const c_char, args: *const c_char, _: *mut c_void) {
    if id != 0 {
        REQUESTED.store(id, Ordering::SeqCst);
    } else if CStr::from_ptr(name).to_bytes() == b"__ish_cancel" {
        let args: Value = serde_json::from_slice(CStr::from_ptr(args).to_bytes()).unwrap();
        let request = args["id"].as_u64().unwrap();
        std::thread::spawn(move || unsafe {
            ish_ffi_callback_fail(request, c"cancelled".as_ptr());
        });
    }
}

#[test]
fn a_running_fleet_job_is_cancelled() {
    let options = CString::new(json!({"subagents": ["slow"]}).to_string()).unwrap();
    let opened: Value = unsafe {
        let text = ish_ffi_async_jobs_open_fleet_completion(
            options.as_ptr(),
            Some(hold),
            std::ptr::null_mut(),
            0,
        );
        let opened = serde_json::from_slice(CStr::from_ptr(text).to_bytes()).unwrap();
        ish_ffi_free(text);
        opened
    };
    let fleet = opened["data"]["handle"].as_str().unwrap();
    let launched = data(
        "async_fleet.launch",
        json!({"handle": fleet, "subagent_name": "slow", "prompt": "p"}),
    );
    let job = launched["job"]["job_id"].as_str().unwrap();
    let launched_at = std::time::Instant::now();
    while REQUESTED.load(Ordering::SeqCst) == 0 {
        assert!(
            launched_at.elapsed() < Duration::from_secs(60),
            "the fleet did not ask the host to run job {job} within 60 seconds of its launch"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let cancelled = data(
        "async_fleet.cancel",
        json!({"handle": fleet, "job_id": job}),
    );
    assert_eq!(cancelled["action"], "cancel", "{cancelled}");
    data("async_fleet.close", json!({"handle": fleet}));
}

#[test]
fn a_run_answers_and_its_stream_gives_the_event_it_is_at() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let chunk = |delta: Value, finish: Value| {
        let choice = json!({"index": 0, "delta": delta, "finish_reason": finish});
        sse_frame(None, &json!({"choices": [choice]}).to_string())
    };
    let reply = || {
        Reply::sse(vec![
            chunk(
                json!({"role": "assistant", "content": "hello"}),
                Value::Null,
            ),
            chunk(json!({}), json!("stop")),
            sse_frame(None, "[DONE]"),
        ])
    };
    let server = runtime.block_on(StubServer::start(vec![reply(), reply()]));
    let model = json!({"provider": "openai_chat", "model": "m",
                       "base_url": server.url(), "api_key": "k"});
    let answer = data(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": model}),
    );
    assert_eq!(answer["content"], "hello", "{answer}");

    let stream = data("agent.stream.open", json!({}))["stream"]
        .as_str()
        .unwrap()
        .to_string();
    let request = json!({"user_prompt": "hi", "model_config": model, "stream_handle": stream});
    let run = std::thread::spawn(move || data("agent.run", request));
    let taken = data("agent.stream.advance", json!({"stream": stream}));
    let event = data("agent.stream.event", json!({"stream": stream}));
    assert_eq!(event["event"]["data"], "hello", "{event}");
    assert_eq!(event["event"], taken["event"]);
    assert_eq!(taken["sequence"], taken["event"]["sequence"]);
    // A pull that does not name the last event is answered with it again.
    let mut after = taken["sequence"].clone();
    loop {
        let page = data(
            "agent.stream.advance",
            json!({"stream": stream, "after": after}),
        );
        if !page["event"].is_object() {
            break;
        }
        after = page["sequence"].clone();
    }
    data("agent.stream.close", json!({"stream": stream}));
    run.join().unwrap();
}

/// The ACP server reads this process's own standard input: it runs in a process whose input is empty.
#[test]
fn the_acp_server_ends_with_its_input() {
    const CHILD: &str = "ISH_TEST_SERVE_ACP";
    if std::env::var_os(CHILD).is_some() {
        assert_eq!(
            data("session.serve_acp", json!({"agent": {"name": "a"}})),
            json!({})
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_acp_server_ends_with_its_input"])
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
}
